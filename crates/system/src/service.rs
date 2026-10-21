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
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::action::{NoPluginCalls, PluginCalls};
use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::Clock;
use afkd_engine::context::{RunContext, RunToken, ENV_SCRATCH_DIR};
use afkd_engine::eval::Interpreter;
use afkd_engine::filesystem::FileSystem;
use afkd_engine::log::{JsonlTraceSink, RunFileTee};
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

/// The per-run transcript afkd writes inside each run's scratch directory
/// (ADR-0050 §3, as amended): a fixed name, since the dir already carries the
/// timestamp, kind/id, and attempt. Reserved — no agent artifact may claim it.
const RUN_LOG_FILE: &str = "run.log";

/// The per-run trace projection afkd writes beside [`RUN_LOG_FILE`] inside each run's
/// scratch dir (ADR-0068 / ADR-0050 §3): the run's node tree, one `TraceEvent` per
/// line as JSON. A fixed, reserved name under the same gate as `run.log` — one
/// supervised run, one run dir, both files. Opened lazily on the first node, so a run
/// that opens none leaves no empty file.
const TRACE_FILE: &str = "trace.jsonl";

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
    /// Build a runner for one service on the keyless [`ScratchPolicy::PerRunSubdir`]
    /// path (interval/daily/hourly/fswatch/monthly; manual is set via the explicit
    /// [`Self::with_scratch_policy`] at wiring).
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
        prefix: LinePrefix,
    ) -> Self {
        Self::with_scratch_policy(
            worker,
            process_groups,
            repo,
            def,
            ScratchPolicy::PerRunSubdir { manual: false },
            prefix,
        )
    }

    /// Build a runner with an explicit [`ScratchPolicy`] (the card-board trigger
    /// uses [`ScratchPolicy::CallerPrepared`]). `prefix` is the human-readable
    /// `[name]` label stamped on the service's command output; this path needs no
    /// slug source because the caller supplies the scratch policy directly.
    pub fn with_scratch_policy(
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
        // Resolve the service `env` baseline once into its literal values (ADR-0023).
        let service_env = resolve_env(&env);
        Self {
            worker,
            commands: ShellCommandRunner::new(Arc::clone(&process_groups), prefix),
            fs: RealFileSystem::new(),
            worktrees: GitWorktrees::new(repo, Arc::clone(&process_groups)),
            process_groups,
            clock: SystemClock::new(),
            unix_clock: SystemWallClock::new(),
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
        self.commands.set_sink(sink);
        self
    }

    /// Divert this service's **verbatim** `run_cmd` child output through `sink`, leaving
    /// the runner's `[RUN]`/`[OK]` narration on the `with_sink` sink (ADR-0059 firehose
    /// split). The daemon wiring passes a file-only sink onto this run's `run.log`, so the
    /// child firehose stays out of the journal while narration keeps riding stdout. Left
    /// unset elsewhere, so child output follows the `with_sink` sink unchanged.
    pub fn with_output_sink(mut self, sink: Arc<dyn afkd_engine::log::LogSink>) -> Self {
        self.commands.set_output_sink(sink);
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
    /// worktree adapter via `set_narration`, so the interpreter's tagged step lines and
    /// the adapter's real git-command lines ride the one shared channel.
    pub fn with_narration(mut self, narration: Option<afkd_engine::log::CapturedOutput>) -> Self {
        self.worktrees.set_narration(narration.clone());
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

    /// Open this run's [`RUN_LOG_FILE`] inside its scratch dir and install it into
    /// the per-service tee for the run's extent (ADR-0050 §3/§4), returning a guard
    /// that clears the tee on drop. Only the keyless `PerRunSubdir` path opens here (the
    /// vendor `CallerPrepared` triggers own the open/close at their own dir-mint seam);
    /// `None` when no tee is wired (the `validate`/`doctor` build) or the log cannot be
    /// created (best-effort — a run is never faulted by a missing transcript). The log
    /// lives *inside* the run dir (`<base scratch>/<name>/run.log`), which
    /// [`Self::context_for`] has already minted: one run, one directory.
    fn install_run_log(&self, ctx: &RunContext) -> Option<TeeGuard<'_>> {
        if !matches!(self.scratch, ScratchPolicy::PerRunSubdir { .. }) {
            return None;
        }
        let tee = self.run_log.as_ref()?;
        let file = std::fs::File::create(ctx.scratch_dir.join(RUN_LOG_FILE)).ok()?;
        tee.install(Box::new(file));
        Some(TeeGuard(tee))
    }

    /// Arm this run's [`TRACE_FILE`] on the per-service JSONL trace sink for the run's
    /// extent (ADR-0068), returning a guard that clears the sink on drop — the trace
    /// sibling of [`Self::install_run_log`], under the identical gate. Only the keyless
    /// `PerRunSubdir` path arms here (the vendor `CallerPrepared` triggers own their own
    /// dir-mint seam); `None` when no sink is wired (the `validate`/`doctor` build). The
    /// file is opened **lazily** by the sink on the first emitted node — the passed
    /// factory does the `std::fs::File::create` (the engine owns no `std::fs`) — so a
    /// run that opens no node leaves no empty `trace.jsonl`, and a create failure drops
    /// the trace best-effort without faulting the run.
    fn install_trace(&self, ctx: &RunContext) -> Option<TraceGuard<'_>> {
        if !matches!(self.scratch, ScratchPolicy::PerRunSubdir { .. }) {
            return None;
        }
        let sink = self.trace_sink.as_ref()?;
        let path = ctx.scratch_dir.join(TRACE_FILE);
        sink.install(Box::new(move || {
            std::fs::File::create(&path)
                .ok()
                .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
        }));
        Some(TraceGuard(sink))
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
    /// `active_runs` sibling of [`Self::install_run_log`]/[`Self::install_trace`], and the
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
/// (ADR-0026) — the `active_runs` sibling of [`TeeGuard`]/[`TraceGuard`]. A *wedged* run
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

/// Clears the per-service [`RunFileTee`] when dropped, so a run's `run.log` is
/// detached at run end even on an early return or panic (ADR-0050 §4).
struct TeeGuard<'a>(&'a RunFileTee);

impl Drop for TeeGuard<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// Clears the per-service [`JsonlTraceSink`] when dropped, so a run's `trace.jsonl` is
/// detached at run end even on an early return or panic (ADR-0068) — the trace sibling
/// of [`TeeGuard`].
struct TraceGuard<'a>(&'a JsonlTraceSink);

impl Drop for TraceGuard<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// Resolve a binding list into its literal values (ADR-0023): each binding's value
/// is taken verbatim. A later binding wins a name clash (intra-block duplicates are
/// already a load-time fault).
fn resolve_env(bindings: &[EnvBinding]) -> BTreeMap<String, String> {
    let mut resolved = BTreeMap::new();
    for binding in bindings {
        resolved.insert(binding.name.clone(), binding.value.clone());
    }
    resolved
}

impl StepsRunner for ServiceRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        // The per-run entry is the fact-collecting entry with the aggregate
        // dropped: one interpreter, one context construction, the same
        // `on_trigger` body — behaviour-identical to running `run_body` over it.
        self.run_once_facts(base).outcome
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        // Build the per-run context exactly as `run_body` does (same scratch
        // policy, run-token minting, sandbox registry, and `run.log` tee),
        // then run the service's `on_trigger` body through the interpreter
        // so the run's already-computed cost/turns/tokens ride out beside the
        // terminal signal. `duration` stays ZERO here — the ReportingRunner
        // wrapping this runner stamps the authoritative run span (ADR-0024).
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
            let _run_log = self.install_run_log(&ctx);
            let _trace = self.install_trace(&ctx);
            // Register this run's run token so a Force on a wedged stop can resolve and
            // SIGKILL its child group (ADR-0026); the guard deregisters on the way out, but a
            // wedge never drops it — leaving the token for Force, by design.
            let _active_run = self.install_active_run(&ctx);
            self.interpret(&self.on_trigger, &ctx)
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
        // Derive the per-run context exactly as a run does — same scratch policy
        // and run-token minting — and hand the interpreter the same sandbox
        // registry, so an `init`/`cleanup` spawn is confined identically to an
        // `on_trigger` spawn: a policy is applied only by a sandbox scope around or
        // inside the body (ADR-0015 §2/§3), never by a per-service seed.
        let ctx = match self.context_for(base) {
            Ok(ctx) => ctx,
            Err(msg) => return Signal::Fault(msg),
        };
        // The dir this run minted, captured before the guard block so `reap_run_dir` can
        // dispose of it once the body ends — `persist_runs false` covers an `init`/
        // `cleanup` exactly as it covers a run.
        let run_dir = ctx.scratch_dir.clone();
        // Interpret inside an inner scope so the `run.log`/`trace.jsonl`/active-run guards
        // drop — closing those files — BEFORE any `persist_runs false` reap removes the
        // dir out from under them.
        let outcome = {
            // Open this run's `run.log` inside its scratch dir and point the per-service tee
            // at it for the body's extent (ADR-0050 §3/§4); the RAII guard clears the tee on
            // the way out so an early return / panic still closes the handle. Only the keyless
            // `PerRunSubdir` path opens here — the `CallerPrepared` vendor triggers own the
            // open/close at their own dir-mint seam.
            let _run_log = self.install_run_log(&ctx);
            let _trace = self.install_trace(&ctx);
            // Register this run's run token so a Force during an `init`/`cleanup` wedge can
            // resolve and SIGKILL its child group (ADR-0026), the same as an `on_trigger` run;
            // the guard deregisters on the way out, but a wedge never drops it.
            let _active_run = self.install_active_run(&ctx);
            self.interpret(body, &ctx).outcome
        };
        self.reap_run_dir(&outcome, &run_dir, &base.scratch_dir);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn run_once_drives_a_real_command_and_creates_scratch() {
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
            LinePrefix::plain("watcher"),
        )
        .with_naming_clock(fixed_clock());
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
        // The per-run scratch dir was created under the base scratch root, named by the
        // §5 grammar (keyless: `<yymmdd>-<hhmmss>`, no counter).
        assert!(dir.path().join(format!("scratch/{FIXED_NAME}")).exists());
    }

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
    /// the directory, and the run reads that dir verbatim. Two attempts on one claim
    /// differ, because the §5 attempt component is in the dir name the vendor prepared.
    #[test]
    fn a_caller_prepared_run_stamps_the_dir_the_vendor_prepared() {
        let dir = TempDir::new().unwrap();
        let runner = ServiceRunner::with_scratch_policy(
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

        let attempt1 = stamped("260722-141802-card-IZBI0GeQ-1");
        let attempt2 = stamped("260722-141802-card-IZBI0GeQ-2");
        assert_eq!(attempt1.as_deref(), Some("260722-141802-card-IZBI0GeQ-1"));
        assert_eq!(attempt2.as_deref(), Some("260722-141802-card-IZBI0GeQ-2"));
        assert_ne!(
            attempt1, attempt2,
            "two retry attempts within one claim name two runs",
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
            LinePrefix::plain("probe"),
        )
        .with_naming_clock(fixed_clock())
    }

    /// The default (unset ⇒ `persist_runs true`) keeps a successful run's run
    /// dir — byte-for-byte today's behaviour. Explicit `with_persist_runs(true)` is the
    /// same. This pins the omitting-it half at the teardown seam, not just at parse.
    #[test]
    fn persist_runs_default_and_explicit_true_keep_a_successful_run_dir() {
        for explicit in [None, Some(true)] {
            let dir = TempDir::new().unwrap();
            let mut runner = reaping_runner(&dir, shell_body("true"));
            if let Some(p) = explicit {
                runner = runner.with_persist_runs(p);
            }
            assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
            assert!(
                dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
                "persist_runs {explicit:?}: a successful run dir is kept",
            );
        }
    }

    /// `persist_runs false` + a **successful** run deletes that run's run dir at
    /// teardown — and, the root now being empty, the `runs/<service>/` root above it too.
    #[test]
    fn persist_runs_false_reaps_a_successful_run_dir() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(&dir, shell_body("true")).with_persist_runs(false);
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
        assert!(
            !dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
            "a successful opted-out run's run dir is deleted",
        );
        assert!(
            !dir.path().join("scratch").exists(),
            "the now-empty service root goes with the last run dir",
        );
    }

    /// `persist_runs false` + a **faulted** run (a nonzero `run_cmd`) keeps the run
    /// dir, so a failure stays debuggable even for an opted-out service.
    #[test]
    fn persist_runs_false_keeps_a_faulted_run_dir() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(&dir, shell_body("false")).with_persist_runs(false);
        assert!(
            matches!(runner.run_once(&base_in(&dir)), Signal::Fault(_)),
            "a nonzero run_cmd faults the run",
        );
        assert!(
            dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
            "a faulted opted-out run's run dir is kept for debugging",
        );
    }

    /// During a `persist_runs false` run, `$AFKD_SCRATCH_DIR` is a real writable
    /// path — a step that writes into it succeeds. The body writes a proof file, then
    /// faults (so the kept dir can be inspected); the proof lands inside the run dir.
    #[test]
    fn persist_runs_false_scratch_is_writable_during_the_run() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(
            &dir,
            code_body(vec![
                shell_stmt(r#"printf x > "$AFKD_SCRATCH_DIR/proof""#),
                shell_stmt("false"),
            ]),
        )
        .with_persist_runs(false);
        assert!(
            matches!(runner.run_once(&base_in(&dir)), Signal::Fault(_)),
            "the trailing false faults the run, keeping the dir",
        );
        let run_dir = dir.path().join(format!("scratch/{FIXED_NAME}"));
        assert!(run_dir.exists(), "a faulted run keeps its dir");
        assert_eq!(
            std::fs::read_to_string(run_dir.join("proof")).unwrap(),
            "x",
            "$AFKD_SCRATCH_DIR was a real writable path during the opted-out run",
        );
    }

    /// Wrapping a `persist_runs false` runner in the supervisor's `ReportingRunner`,
    /// a successful run still emits the Busy→Idle run-boundary events (`run_started`
    /// then `run_ok`) the live TUI stream rides — and the run dir is reaped after them.
    /// The delete lands *after* `run_once_facts` returns, so it never disturbs those
    /// events.
    #[test]
    fn persist_runs_false_still_runs_busy_to_idle_under_the_reporting_runner() {
        use afkd_engine::log::stdio_sink;
        use afkd_engine::supervisor::ReportingRunner;
        use afkd_engine::testutil::RecordingReporter;
        use afkd_engine::trace::TraceHandle;

        let dir = TempDir::new().unwrap();
        let inner = reaping_runner(&dir, shell_body("true")).with_persist_runs(false);
        let rec = RecordingReporter::shared();
        let runner = ReportingRunner::new(
            Arc::new(inner),
            rec.handle("probe"),
            stdio_sink(),
            afkd_engine::control::ControlHandle::noop(),
            "probe".into(),
            TraceHandle::noop(),
            false,
        );

        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
        assert_eq!(
            rec.snapshot(),
            vec!["run_started:probe".to_string(), "run_ok:probe".to_string()],
            "the opted-out run still rides Busy→Idle through the reporting runner",
        );
        assert!(
            !dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
            "the run dir is reaped after the run-boundary events, not before",
        );
    }

    // ---- the same seam on the lifecycle path (`init`/`cleanup` via `run_body`) ----

    /// An `init`-shaped body: narrate the boot into the run's own scratch, then start the
    /// supervisor — the shape that leaks a start dir.
    fn init_body() -> Body {
        code_body(vec![
            shell_stmt(
                r#"printf '[BG] supervise.sh >> data/supervise.log\n' >> "$AFKD_SCRATCH_DIR/boot.log""#,
            ),
            shell_stmt("true"),
        ])
    }

    /// A `cleanup`-shaped body: the `pkill -TERM -f …` a daemon stop runs, over a pattern
    /// nothing matches (so the `|| true` carries it, as a real stop's does). The leading
    /// character class is the usual self-match dodge — without it the pattern matches the
    /// shell running `pkill` and the body signals itself.
    fn cleanup_body() -> Body {
        shell_body("pkill -TERM -f '[a]fkd-test-no-such-supervise.sh' || true")
    }

    /// `persist_runs false` reaps a **successful lifecycle** body's run dir —
    /// `init` and `cleanup` alike, since the seam is body-agnostic — and the now-empty
    /// service root goes with it.
    #[test]
    fn persist_runs_false_reaps_a_successful_lifecycle_run_dir() {
        for (label, body) in [("init", init_body()), ("cleanup", cleanup_body())] {
            let dir = TempDir::new().unwrap();
            let runner = reaping_runner(&dir, Body::default()).with_persist_runs(false);
            assert_eq!(runner.run_body(&base_in(&dir), &body), Signal::Proceed);
            assert!(
                !dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
                "{label}: a successful opted-out lifecycle run dir is deleted",
            );
            assert!(
                !dir.path().join("scratch").exists(),
                "{label}: the emptied service root goes with it",
            );
        }
    }

    /// The default (unset ⇒ `persist_runs true`) and the explicit opt-in both keep a
    /// lifecycle run dir, exactly as they keep a run's.
    #[test]
    fn persist_runs_default_and_explicit_true_keep_a_lifecycle_run_dir() {
        for explicit in [None, Some(true)] {
            let dir = TempDir::new().unwrap();
            let mut runner = reaping_runner(&dir, Body::default());
            if let Some(p) = explicit {
                runner = runner.with_persist_runs(p);
            }
            assert_eq!(
                runner.run_body(&base_in(&dir), &init_body()),
                Signal::Proceed
            );
            assert!(
                dir.path().join(format!("scratch/{FIXED_NAME}")).exists(),
                "persist_runs {explicit:?}: a successful lifecycle run dir is kept",
            );
        }
    }

    /// An **empty** lifecycle body mints no run at all: no run id, no dir, no
    /// `run.log`. A service declaring no `init`/`cleanup` is armed and stopped on every
    /// daemon start, cold reload and operator `Start`/`Stop`, and each of those calls
    /// left a dir behind holding a 0-byte `run.log` and nothing else. Asserting the
    /// service root itself is absent is what pins the guard *ahead* of `context_for`:
    /// a create-then-reap would leave the same end state for the run dir but would
    /// still have statted the same-second collision rule and opened the file.
    ///
    /// `persist_runs` is left at its default (keep), so nothing but the guard can
    /// explain the missing dir — the opted-out sibling above would reap it either way.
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

    /// A **faulted** lifecycle body keeps its run dir under `persist_runs false` —
    /// with `run.log` and `trace.jsonl` complete and readable, which is what proves the
    /// guards closed on the way out (a half-written transcript would show here). A
    /// service that will not start is diagnosed from exactly these two files.
    #[test]
    fn persist_runs_false_keeps_a_faulted_lifecycle_run_dir_with_its_transcripts() {
        use afkd_engine::log::{stdio_sink, RunFileTee};

        let dir = TempDir::new().unwrap();
        let tee = Arc::new(RunFileTee::new(fixed_clock(), stdio_sink()));
        let sink = Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>;
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = reaping_runner(&dir, Body::default())
            .with_persist_runs(false)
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
        // An `init` that narrates, then fails to start — the case worth keeping.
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
            "a faulted opted-out lifecycle run dir is kept for debugging",
        );
        let log = std::fs::read_to_string(run_dir.join(RUN_LOG_FILE)).unwrap();
        assert!(
            log.contains("starting supervise.sh"),
            "`run.log` holds the body's narration in full: {log:?}",
        );
        let trace = std::fs::read_to_string(run_dir.join(TRACE_FILE)).unwrap();
        for line in trace.lines() {
            assert!(
                line.starts_with('{') && line.ends_with('}'),
                "every trace.jsonl line is a complete JSON object: {line:?}",
            );
        }
        assert!(
            trace.contains("\"kind\":\"cmd\""),
            "the faulted body's nodes reached trace.jsonl: {trace}",
        );
    }

    /// The service root survives while it still holds a **retained faulted** dir. One
    /// runner, one root, two runs: a faulted `init` (kept), then a successful `cleanup`
    /// (reaped). The root removal therefore runs against a NON-empty root — the only test
    /// that does — so it pins `remove_dir`'s refusal as the actual guard: widen it to
    /// `remove_dir_all` and the retained faulted dir disappears here.
    #[test]
    fn a_retained_faulted_dir_keeps_the_service_root_alive_through_a_later_reap() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(&dir, Body::default()).with_persist_runs(false);
        let base = base_in(&dir);

        assert!(
            matches!(
                runner.run_body(&base, &shell_body("false")),
                Signal::Fault(_)
            ),
            "the first lifecycle body faults and keeps its dir",
        );
        assert_eq!(runner.run_body(&base, &cleanup_body()), Signal::Proceed);

        // The second mint hit the first's name and fell back to `-<ms>` (§5's same-second
        // conflict rule), so the two runs land on known, distinct paths. Reading the root
        // whole — rather than probing one path — pins that the faulted dir is ALL that is
        // left: the root survives, and the successful run's `-<ms>` dir does not.
        let root = dir.path().join("scratch");
        let mut left: Vec<String> = std::fs::read_dir(&root)
            .expect("a non-empty service root refuses removal, keeping the faulted dir reachable")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![FIXED_NAME.to_string()],
            "only the retained faulted dir is left; the later reap took its own dir and \
             left the non-empty root alone",
        );
        assert!(
            !root.join(FIXED_NAME_MS).exists(),
            "the successful run's dir is still reaped",
        );
    }

    /// The reported leak — a `persist_runs false` service bounced through
    /// `cleanup` → run → `init` — leaves `runs/` with no entry for the service at all,
    /// while `runs/` itself stays. This is the order `run_service_lifecycle` drives.
    #[test]
    fn a_persist_runs_false_start_stop_cycle_leaves_no_service_dir() {
        let dir = TempDir::new().unwrap();
        let runner = reaping_runner(&dir, shell_body("true")).with_persist_runs(false);
        let base = base_in(&dir);

        assert_eq!(runner.run_body(&base, &init_body()), Signal::Proceed);
        assert_eq!(runner.run_once(&base), Signal::Proceed);
        assert_eq!(runner.run_body(&base, &cleanup_body()), Signal::Proceed);

        assert!(
            !dir.path().join("scratch").exists(),
            "the bounce leaves no service dir behind",
        );
        assert!(
            dir.path().is_dir(),
            "only `runs/<service>/` is removed — the `runs/` root above it stays",
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "and it holds no entry for the service",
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

    /// An opted-out run's `$AFKD_SCRATCH_DIR` is the **ephemeral** base's
    /// `<run-id>/`, and the persistent per-service root is never so much as created — the
    /// whole point of the opt-out ("i shouldn't even see the central `runs/<service>`"). The
    /// path is read back out of the running body rather than inferred from what the
    /// teardown left, so it pins where the run actually ran.
    #[test]
    fn an_ephemeral_run_mints_its_scratch_off_the_persistent_tree() {
        let dir = TempDir::new().unwrap();
        let runner = ephemeral_runner(
            &dir,
            shell_body(r#"printf '%s' "$AFKD_SCRATCH_DIR" > where.txt"#),
        );
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("where.txt")).unwrap(),
            dir.path()
                .join(format!("tmp/{FIXED_NAME}"))
                .display()
                .to_string(),
            "the run ran out of the ephemeral base, not the persistent tree",
        );
        assert!(
            !dir.path().join("scratch").exists(),
            "the persistent per-service root was never created",
        );
    }

    /// The success reap is unchanged in ephemeral mode — the `<run-id>/` goes, then
    /// the now-empty ephemeral per-service root above it — and nothing was ever written to
    /// the persistent tree.
    #[test]
    fn a_successful_ephemeral_run_reaps_its_temp_run_dir_and_root() {
        let dir = TempDir::new().unwrap();
        let runner = ephemeral_runner(&dir, shell_body("true"));
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
        assert!(
            !dir.path().join(format!("tmp/{FIXED_NAME}")).exists(),
            "a successful ephemeral run's run dir is deleted",
        );
        assert!(
            !dir.path().join("tmp").exists(),
            "the now-empty ephemeral service root goes with the last run dir",
        );
        assert!(
            !dir.path().join("scratch").exists(),
            "and a successful run never touches the persistent tree",
        );
    }

    /// The strict-`rmdir` guard, in ephemeral mode. A retained faulted sibling can no
    /// longer hold the ephemeral root open (a fault is *moved away* now), so the other half
    /// of the guard is what applies here: a **concurrent run**'s already-minted `<run-id>/`
    /// leaves the root non-empty, and the reap must take only its own dir. Widen the
    /// `remove_dir` to `remove_dir_all` and the concurrent run's scratch vanishes from
    /// under it.
    #[test]
    fn a_concurrent_sibling_keeps_the_ephemeral_root_alive() {
        let dir = TempDir::new().unwrap();
        let sibling = dir.path().join("tmp").join("260626-174209-999");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("run.log"), "a concurrent run is mid-flight\n").unwrap();

        let runner = ephemeral_runner(&dir, shell_body("true"));
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);

        assert!(
            !dir.path().join(format!("tmp/{FIXED_NAME}")).exists(),
            "the reaping run still took its own run dir",
        );
        assert_eq!(
            run_dirs_in(&dir.path().join("tmp")),
            vec!["260626-174209-999".to_string()],
            "the non-empty ephemeral root survives, holding the concurrent run's dir",
        );
        assert!(
            sibling.join("run.log").is_file(),
            "and the concurrent run's transcript is untouched",
        );
    }

    /// A **faulted** ephemeral run ends with its run dir on the **persistent** tree —
    /// relocated, not merely kept — with its contents intact, and nothing left in temp.
    /// Left in temp a failure dies on the next reboot and is not where anyone looks for it.
    #[test]
    fn a_faulted_ephemeral_run_relocates_its_run_dir_onto_the_persistent_tree() {
        let dir = TempDir::new().unwrap();
        let runner = ephemeral_runner(
            &dir,
            code_body(vec![
                shell_stmt(r#"printf 'exit 1 from supervise.sh\n' > "$AFKD_SCRATCH_DIR/proof""#),
                shell_stmt("false"),
            ]),
        );
        assert!(
            matches!(runner.run_once(&base_in(&dir)), Signal::Fault(_)),
            "the nonzero run_cmd faults the run",
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(format!("scratch/{FIXED_NAME}/proof")))
                .expect("the faulted run dir was relocated onto the persistent tree"),
            "exit 1 from supervise.sh\n",
        );
        assert!(
            !dir.path().join(format!("tmp/{FIXED_NAME}")).exists(),
            "the temp copy is gone",
        );
        assert!(
            !dir.path().join("tmp").exists(),
            "and so is the emptied ephemeral service root",
        );
    }

    /// The ephemeral twin of
    /// `persist_runs_false_keeps_a_faulted_lifecycle_run_dir_with_its_transcripts`. A
    /// faulted `init` run is relocated whole — `run.log` and `trace.jsonl` complete (which
    /// is what proves the guards closed *before* the copy), plus a nested file of
    /// multi-line UTF-8 that must survive the recursive copy byte-for-byte. A relocation
    /// that flattened the tree, truncated at a newline, or ran before the tee closed fails
    /// here.
    #[test]
    fn a_faulted_ephemeral_lifecycle_run_relocates_its_transcripts() {
        use afkd_engine::log::{stdio_sink, RunFileTee};

        // A file a real agent scratch could plausibly hold, nested a level down: accented
        // Latin, wide CJK, an empty line, and one long line.
        let nested = format!(
            "café — naïve, résumé\n日本語のノート — 全角\n\n{}\n",
            "a diagnostic line that runs well past any plausible buffer boundary ".repeat(8),
        );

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
        // An `init` that narrates and writes a nested artifact, then fails to start.
        let body = code_body(vec![
            shell_stmt(r#"printf 'starting supervise.sh\n'"#),
            shell_stmt(r#"mkdir -p "$AFKD_SCRATCH_DIR/sub""#),
            shell_stmt(&format!(
                r#"printf '%s' '{nested}' > "$AFKD_SCRATCH_DIR/sub/deep.txt""#
            )),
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
        assert_eq!(
            std::fs::read_to_string(run_dir.join("sub/deep.txt")).unwrap(),
            nested,
            "the nested multi-line UTF-8 artifact survived the recursive copy byte-for-byte",
        );
        assert!(
            !dir.path().join("tmp").exists(),
            "nothing is left behind in temp",
        );
    }

    /// A faulted ephemeral run whose scratch holds the links an agent's scratch
    /// ordinarily does — a venv-style `lib64 -> lib` directory link, a link to a file, and
    /// a dangling one — relocates **fully**, each arriving as a link with the same target.
    /// Following them, as the skill-staging copy does, fails on the directory link, aborts
    /// the relocation and strands the fault in temp.
    #[test]
    fn a_faulted_ephemeral_run_relocates_its_symlinks_as_symlinks() {
        let dir = TempDir::new().unwrap();
        let runner = ephemeral_runner(
            &dir,
            code_body(vec![
                shell_stmt(
                    r#"cd "$AFKD_SCRATCH_DIR" && mkdir -p lib/python3.12 && printf 'site\n' > lib/python3.12/site.py && ln -s lib lib64 && printf '# タスク\nbody\n' > task.md && ln -s task.md brief && ln -s node_modules/.bin/gone dangling"#,
                ),
                shell_stmt("false"),
            ]),
        );
        assert!(
            matches!(runner.run_once(&base_in(&dir)), Signal::Fault(_)),
            "the nonzero run_cmd faults the run",
        );

        let kept = dir.path().join(format!("scratch/{FIXED_NAME}"));
        for (link, target) in [
            ("lib64", "lib"),
            ("brief", "task.md"),
            ("dangling", "node_modules/.bin/gone"),
        ] {
            let path = kept.join(link);
            assert!(
                path.symlink_metadata()
                    .unwrap_or_else(|e| panic!("{link} was relocated: {e}"))
                    .file_type()
                    .is_symlink(),
                "{link} arrives as a symlink, not a copy of what it points at",
            );
            assert_eq!(
                std::fs::read_link(&path).unwrap(),
                Path::new(target),
                "{link} keeps its target",
            );
        }
        assert_eq!(
            std::fs::read_to_string(kept.join("lib64/python3.12/site.py")).unwrap(),
            "site\n",
            "the directory link still resolves inside the kept dir",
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
        let runner = ServiceRunner::with_scratch_policy(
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
        .with_ephemeral_scratch_root(Some(dir.path().join("tmp")));

        // The dir the vendor trigger minted and owns.
        let vendor = dir.path().join("260722-141802-card-IZBI0GeQ-1");
        std::fs::create_dir_all(&vendor).unwrap();
        let ctx = RunContext::new(dir.path(), &vendor, RunToken::new("card-IZBI0GeQ-1"));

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
    }

    /// ADR-0068: the keyless `PerRunSubdir` path writes a `trace.jsonl` beside `run.log`
    /// inside the run's scratch dir. A runner wired with a [`JsonlTraceSink`] and a base
    /// context carrying a real [`afkd_engine::trace::TraceHandle`] over the SAME sink
    /// (mirroring what [`ReportingRunner::stamp`] does) runs a `run_cmd` body; the run's
    /// node tree lands in `trace.jsonl`. This is ALSO the guard for the `context_for`
    /// trace carry-forward: the interpreter runs on `context_for(base)` — a FRESH
    /// `RunContext` on this arm — so the file is written only if `ctx.trace` is carried
    /// from `base.trace`. Drop that line and the noop handle swallows every node and
    /// nothing is written.
    #[test]
    fn keyless_run_writes_a_trace_jsonl_beside_the_run() {
        let dir = TempDir::new().unwrap();
        let sink = Arc::new(JsonlTraceSink::new());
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
            LinePrefix::plain("watcher"),
        )
        .with_naming_clock(fixed_clock())
        .with_trace_sink(Some(Arc::clone(&sink)));

        // The base ctx carries a real handle over the SAME sink, exactly as the
        // supervisor's `ReportingRunner` stamps it — the handle `context_for` must
        // carry forward for the interpreter's node events to reach the file.
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "watcher",
            fixed_clock(),
        );
        let base = base_in(&dir).with_trace(handle);
        let body = shell_body("true");
        assert_eq!(runner.run_body(&base, &body), Signal::Proceed);

        let trace = dir.path().join(format!("scratch/{FIXED_NAME}/trace.jsonl"));
        let written = std::fs::read_to_string(&trace)
            .unwrap_or_else(|e| panic!("no trace.jsonl at {trace:?}: {e}"));
        assert!(written.contains("\"ev\":\"opened\""), "{written}");
        assert!(written.contains("\"ev\":\"closed\""), "{written}");
        assert!(written.contains("\"kind\":\"cmd\""), "{written}");
        for line in written.lines() {
            assert!(
                line.starts_with('{') && line.ends_with('}'),
                "each line is a JSON object: {line:?}"
            );
        }
        // The run's own records bracket its nodes: the beginning ahead of the first node,
        // the end — its outcome and wall time — after the last.
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines[0], "{\"ev\":\"began\"}", "{written}");
        let ended = lines[lines.len() - 1];
        assert!(
            ended.starts_with("{\"ev\":\"ended\",\"outcome\":\"ok\",\"elapsed_ms\":"),
            "{written}"
        );
    }

    /// The trace installer honours the `run.log` gate exactly: no sink wired (the
    /// `validate`/`doctor` build) arms nothing, and the `CallerPrepared` vendor path — which
    /// owns its own dir-mint seam — arms nothing even with a sink wired.
    #[test]
    fn install_trace_is_gated_like_the_run_log() {
        let dir = TempDir::new().unwrap();
        let def = || ServiceDef {
            on_trigger: Body::default(),
            workflows: Vec::new(),
            agents: Vec::new(),
            env: Vec::new(),
        };
        let ctx = base_in(&dir);

        // No sink wired: nothing to arm even on the keyless path.
        let keyless_no_sink = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            def(),
            LinePrefix::plain("svc"),
        );
        assert!(keyless_no_sink.install_trace(&ctx).is_none());

        // CallerPrepared: the vendor path owns its open/close, so nothing is armed here
        // even with a sink wired.
        let caller_prepared = ServiceRunner::with_scratch_policy(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            def(),
            ScratchPolicy::CallerPrepared,
            LinePrefix::plain("svc"),
        )
        .with_trace_sink(Some(Arc::new(JsonlTraceSink::new())));
        assert!(caller_prepared.install_trace(&ctx).is_none());
    }

    /// ADR-0026: a run registers its run token in the shared [`ActiveRuns`] registry for
    /// exactly the run's extent — present while a child could be live (so a Force can find
    /// and kill it), cleared once the run ends. Drive a `run_cmd` that blocks on a marker
    /// file on its own thread: while it blocks, the service's token is registered under the
    /// keyless run id; once the marker releases it and the run returns, the guard's drop
    /// has deregistered it. With **no** registry wired (the `validate`/`doctor` build) the
    /// registration is inert — the second half asserts that too.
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

        // No registry wired: `install_active_run` is a no-op (the token minted here is
        // irrelevant — nothing records it), so the `validate`/`doctor`/test builds are inert.
        let unwired = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: Body::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock());
        let ctx = unwired
            .context_for(&base_in(&dir).with_service("svc"))
            .unwrap();
        assert!(unwired.install_active_run(&ctx).is_none());
    }

    #[test]
    fn run_once_drives_an_agent_via_the_injected_worker() {
        let dir = TempDir::new().unwrap();
        let mock = RecordingWorker::new();
        mock.push(RunOutcome::finished());
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![send_stmt("planner", "hi")]),
                workflows: Vec::new(),
                agents: vec![agent("planner")],
                env: Vec::new(),
            },
            LinePrefix::plain("svc"),
        );
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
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
    fn service_env_baseline_reaches_every_lifecycle_body() {
        // The resolved `service_env` baseline merges in `context_for`, visible to
        // the per-run context every lifecycle body (`init`/`on_trigger`/`cleanup`)
        // runs under, and WINNING over a clashing wiring-injected base var. Checked
        // over BOTH scratch policies (B1): the bug was the baseline being dropped on
        // the `CallerPrepared` arm, so without a `CallerPrepared` assertion
        // the gap is invisible.
        let dir = TempDir::new().unwrap();
        let env = vec![
            EnvBinding {
                name: "SVC".into(),
                value: "base-val".into(),
                line: 0,
            },
            EnvBinding {
                name: "CLASH".into(),
                value: "svc-wins".into(),
                line: 0,
            },
        ];
        // A base context carrying a clashing wiring-injected var plus a base-only one.
        let mut base = base_in(&dir);
        base.extra_env.insert("CLASH".into(), "base-loses".into());
        base.extra_env.insert("BASE_ONLY".into(), "kept".into());

        for scratch in [
            ScratchPolicy::PerRunSubdir { manual: false },
            ScratchPolicy::CallerPrepared,
        ] {
            let runner = ServiceRunner::with_scratch_policy(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: Body::default(),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: env.clone(),
                },
                scratch,
                LinePrefix::plain("svc"),
            );
            let ctx = runner.context_for(&base).unwrap();
            assert_eq!(
                ctx.extra_env.get("SVC").map(String::as_str),
                Some("base-val")
            );
            // The service baseline wins the clash with the wiring-injected base var.
            assert_eq!(
                ctx.extra_env.get("CLASH").map(String::as_str),
                Some("svc-wins")
            );
            // A base-only var (no baseline binding) survives untouched.
            assert_eq!(
                ctx.extra_env.get("BASE_ONLY").map(String::as_str),
                Some("kept")
            );
        }
    }

    #[test]
    fn scratch_dir_exported_for_every_scratch_policy() {
        // `AFKD_SCRATCH_DIR` reaches the child for EVERY trigger kind (ADR-0050 §5),
        // set to the run's own `scratch_dir`. Checked over all three policies: the
        // `PerRunSubdir` arms (interval/daily/hourly/monthly/fswatch and the manual `t`
        // trigger, `RunKind::Manual`) rebuild a FRESH `RunContext`, so a pre-match
        // insert would be dropped; the `CallerPrepared` arm is the vendor path that no
        // longer sets it itself.
        let dir = TempDir::new().unwrap();
        let base = base_in(&dir);
        for scratch in [
            ScratchPolicy::PerRunSubdir { manual: false },
            ScratchPolicy::PerRunSubdir { manual: true },
            ScratchPolicy::CallerPrepared,
        ] {
            let runner = ServiceRunner::with_scratch_policy(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: Body::default(),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: Vec::new(),
                },
                scratch,
                LinePrefix::plain("svc"),
            );
            let ctx = runner.context_for(&base).unwrap();
            assert_eq!(
                ctx.extra_env.get("AFKD_SCRATCH_DIR").map(String::as_str),
                Some(ctx.scratch_dir.to_string_lossy().as_ref()),
                "AFKD_SCRATCH_DIR must equal the run's own scratch dir",
            );
        }
    }

    #[test]
    fn scratch_dir_export_is_authoritative_over_service_env() {
        // Precedence is deliberate: afkd's real scratch path wins a clash with a
        // user's `env { AFKD_SCRATCH_DIR "…" }` — the insert runs AFTER the
        // service-`env` merge — so a config can never repoint the agent at a
        // directory afkd never created.
        let dir = TempDir::new().unwrap();
        let base = base_in(&dir);
        let runner = ServiceRunner::with_scratch_policy(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: Body::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: vec![EnvBinding {
                    name: "AFKD_SCRATCH_DIR".into(),
                    value: "/user/override".into(),
                    line: 0,
                }],
            },
            ScratchPolicy::CallerPrepared,
            LinePrefix::plain("svc"),
        );
        let ctx = runner.context_for(&base).unwrap();
        assert_eq!(
            ctx.extra_env.get("AFKD_SCRATCH_DIR").map(String::as_str),
            Some(ctx.scratch_dir.to_string_lossy().as_ref()),
        );
        assert_ne!(
            ctx.extra_env.get("AFKD_SCRATCH_DIR").map(String::as_str),
            Some("/user/override"),
        );
    }

    #[test]
    fn context_for_late_binds_work_dir_and_the_service_env_baseline() {
        let dir = TempDir::new().unwrap();
        let mut base = base_in(&dir);
        base.working_dir = PathBuf::from("@{run:scratch_dir}/work-@{run:name}");
        let runner = ServiceRunner::with_scratch_policy(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: Body::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: vec![
                    EnvBinding {
                        name: "OUT".into(),
                        value: "@{run:scratch_dir}/out".into(),
                        line: 0,
                    },
                    EnvBinding {
                        name: "RUN_ID".into(),
                        value: "@{run:name}".into(),
                        line: 0,
                    },
                ],
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        );
        let ctx = runner.context_for(&base).unwrap();
        let scratch = ctx.scratch_dir.to_string_lossy().into_owned();
        let name = ctx
            .scratch_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap()
            .to_string();
        assert_eq!(
            ctx.working_dir,
            PathBuf::from(format!("{scratch}/work-{name}"))
        );
        assert_eq!(
            ctx.extra_env.get("OUT").map(String::as_str),
            Some(format!("{scratch}/out").as_str())
        );
        assert_eq!(
            ctx.extra_env.get("RUN_ID").map(String::as_str),
            Some(&*name)
        );
        // Nothing anywhere in the run's environment still wears the literal.
        for value in ctx.extra_env.values() {
            assert!(!value.contains("@{run:"), "literal survived: {value}");
        }
    }

    #[test]
    fn an_env_binding_cannot_move_the_run_scratch_dir() {
        // A user's `env { AFKD_SCRATCH_DIR "/tmp/bogus" }` cannot repoint
        // `@{run:scratch_dir}`. The context map is built from `ctx.scratch_dir`, not the
        // child env, so `work_dir "@{run:scratch_dir}/checkout"` resolves under the dir
        // afkd actually minted — never the bogus override, which afkd's own authoritative
        // `AFKD_SCRATCH_DIR` insert also overwrites in the child env.
        let dir = TempDir::new().unwrap();
        let mut base = base_in(&dir);
        base.working_dir = PathBuf::from("@{run:scratch_dir}/checkout");
        let runner = ServiceRunner::with_scratch_policy(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: Body::default(),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: vec![EnvBinding {
                    name: ENV_SCRATCH_DIR.into(),
                    value: "/tmp/bogus".into(),
                    line: 0,
                }],
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("svc"),
        );
        let ctx = runner.context_for(&base).unwrap();
        let scratch = ctx.scratch_dir.to_string_lossy().into_owned();
        assert!(
            scratch.starts_with(&*dir.path().to_string_lossy()),
            "scratch is afkd's minted dir, not the override: {scratch}"
        );
        assert_eq!(
            ctx.working_dir,
            PathBuf::from(format!("{scratch}/checkout")),
            "work_dir resolves under the real scratch, not /tmp/bogus"
        );
        // afkd's own scratch insert is authoritative in the child env, too.
        assert_eq!(
            ctx.extra_env.get(ENV_SCRATCH_DIR).map(String::as_str),
            Some(&*scratch)
        );
    }

    #[test]
    fn perrunsubdir_run_carries_the_report_handle_through_context_for() {
        // §2f (B1): a real PerRunSubdir run (the interval/daily/hourly/fswatch path)
        // must carry the supervisor-stamped report handle THROUGH the rebuilt
        // per-run context, or every breadcrumb is a silent no-op for those
        // triggers. Stamp a recording reporter onto the base via `with_report`,
        // drive `run_once`, and assert a `run_agent` breadcrumb reaches the
        // recorder. This FAILS without the one-line `ctx.report = base.report` fix.
        use afkd_engine::testutil::RecordingReporter;

        let dir = TempDir::new().unwrap();
        let mock = RecordingWorker::new();
        mock.push(RunOutcome::finished());
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![send_stmt("coder", "go")]),
                workflows: Vec::new(),
                agents: vec![agent("coder")],
                env: Vec::new(),
            },
            LinePrefix::plain("svc"),
        );
        let rec = RecordingReporter::shared();
        let base = base_in(&dir).with_report(rec.handle("svc"));
        assert_eq!(runner.run_once(&base), Signal::Proceed);
        assert_eq!(
            rec.snapshot(),
            vec!["step:svc:▶ coder".to_string()],
            "the run_agent breadcrumb reached the recorder through the rebuilt context",
        );
    }

    #[test]
    fn perrunsubdir_run_carries_the_control_handle_and_identity_through_context_for() {
        // ADR-0052 §5/§6, the exact sibling of the report-handle carry above: a real
        // PerRunSubdir run (the interval/daily/hourly/fswatch path) rebuilds its
        // context, so the supervisor-stamped control handle and service name must be
        // carried through it — otherwise every per-service lifecycle verb under those
        // triggers holds a detached handle and an unresolvable `self`, and reaches
        // nothing. `daemon.stop(self)` in the body must arrive on the channel as
        // `Stop("svc")`, sent when the code ends.
        use afkd_engine::control::{control_channel, ControlHandle, ServiceControl};

        let dir = TempDir::new().unwrap();
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![call_stmt(
                    "daemon",
                    "stop",
                    vec![afkd_lang::ir::Arg {
                        name: None,
                        value: afkd_lang::ir::Expr::SelfRef,
                    }],
                )]),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            LinePrefix::plain("svc"),
        );

        let (tx, rx) = control_channel();
        let base = base_in(&dir)
            .with_control(ControlHandle::new(tx))
            .with_service("svc");
        assert_eq!(runner.run_once(&base), Signal::Proceed);

        let sent: Vec<ServiceControl> = rx.try_iter().map(|req| req.command).collect();
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Stop(name)] if name == "svc"),
            "expected one Stop(\"svc\") through the rebuilt context, got {sent:?}"
        );
    }

    #[test]
    fn perrunsubdir_run_carries_the_payload_through_context_for() {
        // The sibling of the carries above for what the trigger passes its run slots
        // (lang-v2 §12.6): an fswatch run's `changes` and a webhook run's `request` reach
        // a rebuilt context, or the slot naming them could never read them.
        use afkd_engine::payload::{Payload, WebhookRequest};

        let dir = TempDir::new().unwrap();
        let runner = ServiceRunner::with_scratch_policy(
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
        );
        let request = WebhookRequest {
            method: "POST".into(),
            path: "/hook/***?source=forge".into(),
            body: "{\"msg\": \"ünï 日本\"}\r\n".into(),
            headers: [("x-forge-event".to_string(), "push".to_string())].into(),
        };
        for payload in [
            Payload::Changes(vec!["docs/日本.md".into(), "src/a b.rs".into()]),
            Payload::Request(request),
        ] {
            let base = base_in(&dir).with_payload(payload.clone());
            let ctx = runner.context_for(&base).unwrap();
            assert_ne!(ctx.scratch_dir, base.scratch_dir, "a fresh per-run context");
            assert_eq!(ctx.payload, Some(payload));
        }
        assert_eq!(runner.context_for(&base_in(&dir)).unwrap().payload, None);
    }

    #[test]
    fn run_cmd_narration_reaches_the_sink_on_every_trigger() {
        // The start + exit narration rides the command runner's
        // per-service sink — the SAME field that streams child output — so it covers
        // EVERY trigger, not just the caller-prepared one. Drive a real `RunCmd`
        // through a `ServiceRunner` with a capturing sink over BOTH scratch policies
        // (the `PerRunSubdir` arm IS the interval/daily/hourly/fswatch path, the one
        // the `ctx.log` route drops on) and assert both lines land. This is the
        // all-trigger proof the narration is off the `ctx.log` path entirely.
        use afkd_engine::log::LogSink;
        use afkd_engine::testutil::RecordingSink;

        for scratch in [
            ScratchPolicy::PerRunSubdir { manual: false },
            ScratchPolicy::CallerPrepared,
        ] {
            let dir = TempDir::new().unwrap();
            let captured = RecordingSink::shared();
            let runner = ServiceRunner::with_scratch_policy(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: shell_body("true"),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: Vec::new(),
                },
                scratch,
                LinePrefix::plain("svc"),
            )
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
            assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
            let lines = captured.texts();
            assert!(
                lines.iter().any(|l| l.contains("run_cmd: true")),
                "start narration reached the sink: {lines:?}",
            );
            assert!(
                lines.iter().any(|l| l.contains("exit 0")),
                "exit narration reached the sink: {lines:?}",
            );
        }
    }

    #[test]
    fn interpreter_narration_reaches_the_sink_on_every_trigger() {
        // The interpreter's tagged step narration rides the per-service channel
        // stamped by `with_narration`, so it covers EVERY trigger — driven here over
        // BOTH scratch policies (the `PerRunSubdir` arm IS the interval/daily/hourly/
        // fswatch path that rebuilds a fresh context). A real `fs.remove_file` lands
        // its `[RUN]`/`[OK]` lines on the sink; headless uses the same `Arc` sink,
        // so the same lines flow to the console — the parity proof.
        for scratch in [
            ScratchPolicy::PerRunSubdir { manual: false },
            ScratchPolicy::CallerPrepared,
        ] {
            let dir = TempDir::new().unwrap();
            std::fs::write(dir.path().join("marker"), "x").unwrap();
            let captured = afkd_engine::testutil::RecordingSink::shared();
            let sink: Arc<dyn afkd_engine::log::LogSink> = captured.clone();
            let runner = ServiceRunner::with_scratch_policy(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: code_body(vec![call_stmt(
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
                    )]),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: Vec::new(),
                },
                scratch,
                LinePrefix::plain("svc"),
            )
            .with_narration(Some(afkd_engine::log::CapturedOutput {
                sink: Arc::clone(&sink),
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            }));
            assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
            let lines = captured.texts();
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("[RUN] delete_file absent — 不在.lock")),
                "interpreter start line reached the sink: {lines:?}",
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("[OK] delete_file absent — 不在.lock (absent)")),
                "interpreter result line reached the sink: {lines:?}",
            );
        }
    }

    #[test]
    fn same_second_runs_disambiguate_by_the_ms_conflict_rule() {
        // §5 conflict rule: two runs in the same second (a fixed naming clock) mint
        // the natural name first, then — its dir now existing — the `-<ms>` fallback,
        // so each run still gets a fresh, distinct scratch dir without a counter.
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
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock());
        runner.run_once(&base_in(&dir));
        runner.run_once(&base_in(&dir));
        assert!(dir.path().join(format!("scratch/{FIXED_NAME}")).exists());
        assert!(dir.path().join(format!("scratch/{FIXED_NAME_MS}")).exists());
    }

    #[test]
    fn a_manual_run_puts_m_in_the_attempt_slot_and_interval_does_not() {
        // §6a: the manual `t` trigger's `PerRunSubdir { manual: true }` mints a `…-m`
        // leaf; the keyless interval trigger mints the bare `<yymmdd>-<hhmmss>` with no
        // suffix — the proof the manual-vs-scheduled signal reaches the naming layer.
        let dir = TempDir::new().unwrap();
        let def = || ServiceDef {
            on_trigger: shell_body("true"),
            workflows: Vec::new(),
            agents: Vec::new(),
            env: Vec::new(),
        };
        let manual = ServiceRunner::with_scratch_policy(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            def(),
            ScratchPolicy::PerRunSubdir { manual: true },
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock());
        manual.run_once(&base_in(&dir));
        assert!(dir.path().join(format!("scratch/{FIXED_NAME}-m")).exists());
        // The interval trigger, same instant, mints the suffix-less name.
        let interval = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            def(),
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock());
        interval.run_once(&base_in(&dir));
        assert!(dir.path().join(format!("scratch/{FIXED_NAME}")).exists());
    }

    #[test]
    fn a_run_log_is_written_inside_the_run_dir() {
        // §3/§4: with a `RunFileTee` wired, a keyless run opens `run.log` INSIDE the
        // run's scratch dir (never a sibling of it) and tees the run's narration +
        // `run_cmd` output into it, stamped by the tee's own file branch. The tee IS the
        // service sink, exactly as the run wiring mints it.
        use afkd_engine::log::{stdio_sink, RunFileTee};
        let dir = TempDir::new().unwrap();
        let tee = Arc::new(RunFileTee::new(fixed_clock(), stdio_sink()));
        let sink = Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>;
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
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock())
        .with_sink(Arc::clone(&sink))
        .with_narration(Some(afkd_engine::log::CapturedOutput {
            sink: Arc::clone(&sink),
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        }))
        .with_run_log(Some(Arc::clone(&tee)));
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);

        let scratch = dir.path().join(format!("scratch/{FIXED_NAME}"));
        let log = scratch.join(RUN_LOG_FILE);
        assert!(scratch.is_dir(), "the run scratch dir exists");
        assert!(log.is_file(), "`run.log` sits inside the run dir");
        // The log is NOT a sibling of the run dir, and the name is not repeated.
        assert!(!dir
            .path()
            .join(format!("scratch/{FIXED_NAME}.log"))
            .exists());
        assert!(!scratch.join(format!("{FIXED_NAME}.log")).exists());
        let body = std::fs::read_to_string(&log).unwrap();
        assert!(
            body.contains("run_cmd: true"),
            "the run's `run_cmd` narration was teed to the file: {body:?}"
        );
        // The file rides the tee's own stamping half.
        assert!(
            body.contains("260626 17:42:09"),
            "file lines carry the stamp"
        );
        // The tee is cleared at run end: a later line does not reach the closed file.
        let before = body.len();
        sink.write_line(afkd_engine::log::LogStream::Stdout, b"[svc] after\n");
        assert_eq!(std::fs::read_to_string(&log).unwrap().len(), before);
    }

    #[test]
    fn with_worktree_namespace_qualifies_the_branch() {
        // The threading proof: the builder passes the service name into the worktree
        // adapter, so a real `in_worktree` run mints a branch qualified by it —
        // `afkd/run/<service>/<token>` — the segment that keeps two services sharing a
        // `work_dir` from resetting each other's checkout. Driven through the REAL
        // runner + interpreter over a real temp git repo, asserting on the narrated
        // `git worktree add … -B <branch>` line.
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
                on_trigger: code_body(vec![worktree_stmt("main", Vec::new())]),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            LinePrefix::plain("svc"),
        )
        .with_naming_clock(fixed_clock())
        .with_narration(Some(afkd_engine::log::CapturedOutput {
            sink: Arc::clone(&sink),
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        }))
        .with_worktree_namespace("svc");
        assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);

        let lines = captured.texts();
        assert!(
            lines.iter().any(|l| l.contains(&format!(
                "git worktree add --force -B afkd/run/svc/{FIXED_NAME}"
            ))),
            "the worktree add narrates the service-qualified branch: {lines:?}"
        );
    }

    #[test]
    fn a_packaged_service_cuts_a_real_worktree_and_runs_its_body() {
        // A packaged service's branch is `afkd/run/<pkg.name>/<token>`, and git accepts
        // the dotted segment. Driven through the REAL runner + interpreter over a real
        // temp git repo — a mock would accept a ref git refuses — for a packaged name and
        // an instance copy of one. The body is a real `$` line whose stdout is the copy's
        // own HEAD branch, so one assertion proves the body ran, that it ran INSIDE the
        // worktree copy, and that git accepted the ref.
        for (name, segment) in [
            ("noodles.refine", "noodles.refine"),
            ("selfdev.develop.1", "selfdev.develop.1"),
        ] {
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

            let branch = format!("afkd/run/{segment}/{FIXED_NAME}");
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

    /// The names in `dir`, sorted, the run's scratch dir aside.
    fn names_in(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "scratch")
            .collect();
        names.sort();
        names
    }

    /// The path is relative, so this also shows the line running in the service's
    /// working dir (§19.3).
    #[test]
    fn a_dollar_line_removes_exactly_the_named_file() {
        let work = TempDir::new().unwrap();
        for name in ["a b;c", "a", "b", "c", "a b"] {
            std::fs::write(work.path().join(name), "x").unwrap();
        }
        let removal = format!("$ {} -f #{{path}}", "rm");
        let runner = v2_runner(&work, &v2_site(&format!("path := \"a b;c\"\n{removal}")));
        assert_eq!(runner.run_once(&base_in(&work)), Signal::Proceed);
        assert_eq!(names_in(&work), ["a", "a b", "b", "c"]);
    }

    /// What one run of a v2 `site` running `body` left behind: how it ended, its run
    /// dir's `trace.jsonl` (`None` when it wrote none) and `run.log`, and the lines the
    /// console saw. Wired as the daemon wires a service: one tee to the console and the
    /// run's `run.log`, the run's trace through the per-run `trace.jsonl` sink.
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

    /// The card's `plain`: a run that steps, then `fail`s, records the fault on disk
    /// beside the step that went well, and says why on the console and in `run.log`.
    #[test]
    fn a_v2_fail_after_a_step_is_on_the_runs_disk_record() {
        let (signal, trace, log, console) = v2_recorded("$ echo before\nfail(\"boom — 失敗 ✗\")");
        let Signal::Fault(reason) = &signal else {
            panic!("the run did not fault: {signal:?}");
        };
        assert!(reason.ends_with("daemon.afkd:6: boom — 失敗 ✗"), "{reason}");
        let trace = trace.expect("the run wrote its trace");
        let (opened, failed) = failed_lifecycle_roots(&trace);
        assert_eq!(opened.len(), 1, "{trace}");
        assert!(opened[0].contains("boom — 失敗 ✗"), "{trace}");
        assert_eq!(failed.len(), 1, "only the fault closed failed: {trace}");
        assert!(trace.contains("\"label\":\"echo before\""), "{trace}");
        // The run's records say it began and that it ended failed, its verdict.
        let lines: Vec<&str> = trace.lines().collect();
        assert_eq!(lines[0], "{\"ev\":\"began\"}", "{trace}");
        assert!(
            lines[lines.len() - 1]
                .starts_with("{\"ev\":\"ended\",\"outcome\":\"failed\",\"elapsed_ms\":"),
            "{trace}"
        );
        let line = format!("[site] [fail] {reason}");
        assert!(
            log.lines().any(|l| l.trim_end().ends_with(&line)),
            "`run.log` names the reason: {log}"
        );
        assert!(console.contains(&line), "the console names it: {console:?}");
    }

    /// A run that opens no node leaves no `trace.jsonl`, though the runner brackets it
    /// with its beginning and end: the records ride the sink's lazy open, never force it.
    #[test]
    fn a_v2_run_that_opens_no_node_leaves_no_trace() {
        let (signal, trace, _, _) = v2_recorded("x := \"部署\"\nif x == \"\" {\n  $ echo never\n}");
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(trace, None, "the bracket minted a file");
    }

    /// The card's `nested`: a run that faults before its first step still leaves the
    /// trace that makes it a run, and names its reason.
    #[test]
    fn a_v2_fail_before_any_step_leaves_a_trace() {
        let (signal, trace, log, console) = v2_recorded(
            "x := \"a\"\nif x != \"\" {\n  fail(\"boom in if\")\n}\n$ echo not reached",
        );
        let Signal::Fault(reason) = &signal else {
            panic!("the run did not fault: {signal:?}");
        };
        assert!(reason.ends_with(": boom in if"), "{reason}");
        let trace = trace.expect("a run that faulted before any step leaves a trace");
        let (opened, failed) = failed_lifecycle_roots(&trace);
        assert_eq!((opened.len(), failed.len()), (1, 1), "{trace}");
        assert!(!trace.contains("not reached"), "{trace}");
        let line = format!("[site] [fail] {reason}");
        assert!(
            log.lines().any(|l| l.trim_end().ends_with(&line)),
            "`run.log` names the reason: {log}"
        );
        assert!(console.contains(&line), "the console names it: {console:?}");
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

    /// Strings a shell would split, expand or run, for the `$` command forms to pass
    /// through whole.
    const ADVERSARIAL: [&str; 13] = [
        "",
        "two words",
        "semi;colon && touch pwned",
        "it's",
        "\"double\"",
        "$HOME ${PATH}",
        "`id` $(id)",
        "back\\slash",
        "line one\nline two",
        "-n",
        "*",
        "日本語 ✓ wide",
        "#{not interpolated}",
    ];

    /// Runs `body` once for each of [`ADVERSARIAL`], as `s`, its index `i`, and asserts
    /// each `out-<i>` it wrote is byte for byte the string.
    fn assert_each_written_whole(body: &str) {
        let items: Vec<String> = ADVERSARIAL
            .iter()
            .map(|s| afkd_lang::Value::Str(s.to_string()).to_string())
            .collect();
        let body = format!("for i, s in [ {} ] {{\n{body}\n}}", items.join(", "));
        let work = TempDir::new().unwrap();
        let runner = v2_runner(&work, &v2_site(&body));
        assert_eq!(runner.run_once(&base_in(&work)), Signal::Proceed);
        for (i, expected) in ADVERSARIAL.iter().enumerate() {
            let written = std::fs::read_to_string(work.path().join(format!("out-{i}"))).unwrap();
            assert_eq!(&written, expected, "item {i} of {body}");
        }
        assert!(!work.path().join("pwned").exists());
    }

    /// Every adversarial string reaches the shell as exactly the one argument it is:
    /// what `printf %s` writes back is byte-for-byte the string.
    #[test]
    fn a_dollar_line_passes_every_interpolation_through_whole() {
        assert_each_written_whole("  $ printf %s #{s} > out-#{i}");
    }

    #[test]
    fn a_dollar_value_quotes_its_interpolation_as_one_word() {
        let work = TempDir::new().unwrap();
        let body = "r := $ echo #{\"a; touch x\"}\n$ printf %s #{r.stdout} > out";
        let runner = v2_runner(&work, &v2_site(body));
        assert_eq!(runner.run_once(&base_in(&work)), Signal::Proceed);
        assert_eq!(
            std::fs::read_to_string(work.path().join("out")).unwrap(),
            "a; touch x\n"
        );
        assert!(!work.path().join("x").exists());

        assert_each_written_whole("  v := $ printf %s #{s}\n  $ printf %s #{v.stdout} > out-#{i}");
    }

    /// `sh(...)` over a real shell: its result carries the exit, both streams apart and
    /// the error; a relative `cwd` resolves against the working dir; a timeout stops
    /// the call and is a result too; and a failure nothing uses is dropped (§7.9).
    #[test]
    fn sh_returns_what_a_real_shell_did() {
        let work = TempDir::new().unwrap();
        std::fs::create_dir(work.path().join("sub dir ✓")).unwrap();
        let body = r#"r := sh("printf 'out 日本\nsecond'; printf 'warn\n' >&2; exit 3")
$ printf '%s|%s|%s|%s' #{r.code} #{r.stdout} #{r.stderr} #{r.error} > result
w := sh("pwd; echo $#", cwd="sub dir ✓")
$ printf %s #{w.stdout} > where
t := sh("sleep 30", timeout=200ms)
$ printf '%s|%s|%s' #{t.ok} #{t.code} #{t.error} > timeout
sh("exit 4")
$ touch after"#;
        let runner = v2_runner(&work, &v2_site(body));
        let signal = runner.run_once(&base_in(&work));
        let read = |name: &str| std::fs::read_to_string(work.path().join(name)).unwrap();
        assert_eq!(read("result"), "3|out 日本\nsecond|warn\n|exit status 3");
        assert_eq!(
            read("where"),
            format!("{}\n0\n", work.path().join("sub dir ✓").display())
        );
        assert_eq!(read("timeout"), "false|-1|timed out after 200ms");
        assert_eq!(signal, Signal::Proceed, "an unused failed sh is dropped");
        assert!(work.path().join("after").exists());
    }

    #[test]
    fn a_dollar_value_holds_what_a_real_shell_did() {
        let work = TempDir::new().unwrap();
        let body = r#"status := $ printf 'out 日本\nsecond'; printf 'warn\n' >&2; exit 3
$ printf '%s|%s|%s|%s|%s' #{status.ok} #{status.code} #{status.stdout} #{status.stderr} #{status.error} > status
_ = $ false
r := last()
$ printf '%s|%s|%s' #{r.ok} #{r.code} #{r.stdout} > ret
$ false
$ touch never"#;
        let last =
            "last :: proc() -> core.Process_Result {\n  return $ printf 'ünï 日本\\nzwei'\n}\n";
        let runner = v2_runner(&work, &(v2_site(body) + last));
        let signal = runner.run_once(&base_in(&work));
        let read = |name: &str| std::fs::read_to_string(work.path().join(name)).unwrap();
        assert_eq!(
            read("status"),
            "false|3|out 日本\nsecond|warn\n|exit status 3"
        );
        assert_eq!(read("ret"), "true|0|ünï 日本\nzwei");
        let Signal::Fault(reason) = signal else {
            panic!("a failed statement `$` line must fail the run: {signal:?}");
        };
        assert!(
            reason.ends_with(": command failed: false (exit status 1)"),
            "{reason}"
        );
        assert!(!work.path().join("never").exists());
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
