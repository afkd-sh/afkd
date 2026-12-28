//! The [`StepsRunner`] adapter bridging a trigger to the engine interpreter: a
//! [`ServiceRunner`] owns one service's effectful seams and its code, and each run derives
//! a per-run context and runs the code once. A keyless trigger's run mints its own scratch
//! dir and `run.log` here ([`ScratchPolicy::PerRunSubdir`]); a plugin trigger prepares
//! its own ([`ScratchPolicy::CallerPrepared`]). Only per-run setup lives here, no control
//! flow.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::action::{NoPluginCalls, PluginCalls};
use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::Clock;
use afkd_engine::context::{RunContext, RunToken, ENV_SCRATCH_DIR};
use afkd_engine::eval::{InProcessJail, Interpreter, JailHost};
use afkd_engine::filesystem::FileSystem;
use afkd_engine::log::{JsonlTraceSink, MaskedSink, RunFileLog, RunFileTee};
use afkd_engine::logclock::LogClock;
use afkd_engine::narrate::Narration;
use afkd_engine::queue::{HeldPlace, Lane, QueueRegistry};
use afkd_engine::run_id::{run_id, RunKind};
use afkd_engine::sandbox::SandboxPolicy;
use afkd_engine::signal::Signal;
use afkd_engine::skills::SkillPrep;
use afkd_engine::step::{Body, RunFacts, StepsRunner};
use afkd_engine::worker::Worker;
use afkd_lang::{Agent, EnvBinding, Secrets, Workflow};

use crate::clock::SystemClock;
use crate::command::ShellCommandRunner;
use crate::fs::{dispose_run_dir, RealFileSystem};
use crate::host::SystemHost;
use crate::http::UreqHttp;
use crate::jail::ProcessJails;
use crate::logclock::SystemLogClock;
use crate::prefix::LinePrefix;
use crate::random::SystemRandom;
use crate::subprocess::ChildProcessGroups;
use crate::tools::SocketToolHost;
use crate::wallclock::SystemWallClock;
use crate::worktree::GitWorktrees;

/// How [`ServiceRunner`] obtains each run's per-run scratch directory.
#[derive(Debug)]
pub enum ScratchPolicy {
    /// Mints a fresh per-run subdirectory under the base scratch root, named by the
    /// [`run_id`] grammar: the keyless triggers and the manual `t`.
    PerRunSubdir {
        /// Whether this is the manual `t` trigger, whose name carries `-m`.
        manual: bool,
    },
    /// Uses the base context verbatim: the caller already prepared the run's scratch dir.
    /// One that is missing, as on a machine where the service has never run, is made for
    /// the body, and with `persist_runs false` disposed of when the body ends clean, with
    /// each ancestor made; a dir that already existed is never made or removed.
    CallerPrepared,
}

/// The service's program handed to a [`ServiceRunner`]: the run body plus the registries
/// its code resolves names against, grouped because they always travel together.
#[derive(Debug)]
pub struct ServiceDef {
    /// The run body, run once per trigger run.
    pub on_trigger: Body,
    /// The procs a call resolves by identity.
    pub workflows: Vec<Workflow>,
    /// The agents a send resolves by name.
    pub agents: Vec<Agent>,
    /// The service-level `env` baseline, beneath any `with env.vars` scope.
    pub env: Vec<EnvBinding>,
}

/// Drives one service's code on each trigger run.
pub struct ServiceRunner {
    worker: Arc<dyn Worker + Send + Sync>,
    commands: ShellCommandRunner,
    fs: RealFileSystem,
    worktrees: GitWorktrees,
    /// The shared child process-group adapter, also the interpreter's
    /// [`afkd_engine::process::ProcessGroups`] seam for cutting a send short on its deadline.
    process_groups: Arc<ChildProcessGroups>,
    /// The clock seam handed to the interpreter; stateless, so one serves every run.
    clock: SystemClock,
    /// The wall reading `time.now` takes, in the daemon's own zone.
    unix_clock: SystemWallClock,
    /// The machine `os.hostname` and `os.which` read.
    host: SystemHost,
    /// The source the `rnd` calls draw from.
    random: SystemRandom,
    /// Sends the `net` calls' requests, through the daemon's environment's proxy.
    http: UreqHttp,
    /// Opens the server of the procs a send hands its agent as tools, one per send.
    tools: SocketToolHost,
    workflows: Vec<Workflow>,
    agents: Vec<Agent>,
    /// The run body; `init`/`cleanup` reach [`StepsRunner::run_body`] directly.
    on_trigger: Body,
    scratch: ScratchPolicy,
    /// Whether a successful keyless run keeps the run dir it minted (`persist_runs`); a
    /// faulted run is always kept. A `CallerPrepared` dir is its trigger's to reap, except
    /// one that was missing: this runner makes it for the body and, when `false` and the
    /// body ended clean, removes it again with the ancestors it made.
    persist_runs: bool,
    /// The ephemeral base a `persist_runs false` keyless service mints its run dirs under,
    /// the OS temp dir's `afkd/runs/<service>`, so its live scratch never lands on the
    /// persistent tree; `None` mints under `base.scratch_dir`. Being `Some` also makes
    /// [`Self::reap_run_dir`] relocate a faulted run onto the persistent tree.
    ephemeral_scratch_root: Option<PathBuf>,
    /// The named confinement policies a sandbox scope resolves against; the base context is
    /// unsandboxed.
    sandboxes: Vec<(String, SandboxPolicy)>,
    /// The resolved service-level `env` baseline, merged onto every run's context and winning
    /// a clash with a wiring-injected base var.
    service_env: BTreeMap<String, String>,
    /// The skill-preparation config every run's interpreter stages agents' skills with.
    skill_prep: SkillPrep,
    /// The process-wide lane registry `afkd.get_capacity` and `afkd.reset_capacity`
    /// read. Read per run, not snapshotted, since a reload that only edits a capacity keeps
    /// this runner.
    queues: Arc<QueueRegistry>,
    /// The service's own lane, whose place every run holds, so a `with queue(…)` on it inside
    /// `on_run` goes straight through; its level is the one every `with queue(…)` block of the
    /// service waits at. `None` for a service on no lane.
    lane: Option<Lane>,
    /// The seam a plugin action no trigger child serves runs through; the default faults
    /// every call.
    plugin_calls: Arc<dyn PluginCalls + Send + Sync>,
    /// The captured-output payload stamped onto every run's context, so a send's child output
    /// reaches the service's scrollback; `None` headless. Held here because the
    /// `PerRunSubdir` arm rebuilds the context and would drop a base-stamped value.
    worker_capture: Option<afkd_engine::log::CapturedOutput>,
    /// The channel every run's trace is narrated on, in both modes: each step prints as the
    /// tree's lines as it happens. `None` narrates nothing.
    narration: Option<Narration>,
    /// The civil-time clock keyless run ids are minted against, shared with the log stamps
    /// so a run's dir name and its stamps read one instant.
    naming_clock: Arc<dyn LogClock>,
    /// The per-service file-log tee each keyless run installs its `run.log` into; `None` on
    /// the `validate`/`doctor` build.
    run_log: Option<Arc<RunFileTee>>,
    /// The per-service JSONL trace sink each keyless run arms with its `trace.jsonl`, and the
    /// runner writes the run's own beginning and end records on; `None` like `run_log`.
    trace_sink: Option<Arc<JsonlTraceSink>>,
    /// The shared service → active-run-token registry `Force` reads, the same `Arc` the
    /// supervisor holds; a run registers its token here for its extent. `None` makes
    /// registration a no-op.
    active_runs: Option<Arc<ActiveRuns>>,
    /// The text of each plugin struct's `secret` field the config's values known at load
    /// hold, which every run masks from its start (reference §13.3).
    secrets: Secrets,
    /// Runs every jail's body in a child `afkd jail-eval` process, once
    /// [`with_process_jails`](Self::with_process_jails) has been called; `None` runs them on a
    /// thread of this process, as a unit test of this crate does, whose executable is no afkd.
    process_jails: Option<ProcessJails>,
}

// Prints `service_env`'s names without their values, which may carry a credential.
impl std::fmt::Debug for ServiceRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceRunner")
            .field("commands", &self.commands)
            .field("fs", &self.fs)
            .field("worktrees", &self.worktrees)
            .field("process_groups", &self.process_groups)
            .field("clock", &self.clock)
            .field("unix_clock", &self.unix_clock)
            .field("host", &self.host)
            .field("random", &self.random)
            .field("http", &self.http)
            .field("tools", &self.tools)
            .field("workflows", &self.workflows)
            .field("agents", &self.agents)
            .field("on_trigger", &self.on_trigger)
            .field("scratch", &self.scratch)
            .field("persist_runs", &self.persist_runs)
            .field("ephemeral_scratch_root", &self.ephemeral_scratch_root)
            .field("sandboxes", &self.sandboxes)
            .field("service_env", &self.service_env.keys())
            .field("skill_prep", &self.skill_prep)
            .field("queues", &self.queues)
            .field("lane", &self.lane)
            .field("worker_capture", &self.worker_capture)
            .field("narration", &self.narration)
            .field("run_log", &self.run_log)
            .field("trace_sink", &self.trace_sink)
            .field("active_runs", &self.active_runs)
            .field("secrets", &self.secrets)
            .field("process_jails", &self.process_jails)
            .finish_non_exhaustive()
    }
}

impl ServiceRunner {
    /// Builds a runner for one service, obtaining each run's scratch dir per `scratch`.
    /// `repo` is the worktree base, `worker` the shared worker router, and `prefix` the
    /// `[name]` label stamped on the service's command output; the adapters are built over
    /// the shared `process_groups`.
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
        // A later binding would win a clash, but duplicates are a load-time fault anyway.
        let service_env = env.into_iter().map(|b| (b.name, b.value)).collect();
        Self {
            worker,
            commands: ShellCommandRunner::new(Arc::clone(&process_groups), prefix),
            fs: RealFileSystem,
            worktrees: GitWorktrees::new(repo, Arc::clone(&process_groups)),
            process_groups,
            clock: SystemClock,
            unix_clock: SystemWallClock,
            host: SystemHost,
            random: SystemRandom,
            http: UreqHttp::from_env(),
            tools: SocketToolHost::default(),
            workflows,
            agents,
            on_trigger,
            scratch,
            persist_runs: true,
            ephemeral_scratch_root: None,
            sandboxes: Vec::new(),
            service_env,
            skill_prep: SkillPrep::default(),
            queues: QueueRegistry::new(),
            lane: None,
            plugin_calls: Arc::new(NoPluginCalls),
            worker_capture: None,
            narration: None,
            naming_clock: Arc::new(SystemLogClock::new()),
            run_log: None,
            trace_sink: None,
            active_runs: None,
            secrets: Secrets::default(),
            process_jails: None,
        }
    }

    /// Runs the body of every jail of this runner in a child `afkd jail-eval` process under the
    /// scope's confinement, in place of a thread of this process; the child's own spawns are
    /// confined with `bwrap`, the daemon's, if it has one. The daemon and a script turn it on,
    /// since their executable is afkd.
    #[must_use]
    pub fn with_process_jails(mut self, bwrap: Option<PathBuf>) -> Self {
        self.process_jails = Some(ProcessJails::new(bwrap));
        self
    }

    /// Sets the secrets the config's values known at load hold, which every run masks.
    #[must_use]
    pub fn with_secrets(mut self, secrets: Secrets) -> Self {
        self.secrets = secrets;
        self
    }

    /// Sets the named confinement policies a sandbox scope resolves against.
    #[must_use]
    pub fn with_sandboxes(mut self, sandboxes: Vec<(String, SandboxPolicy)>) -> Self {
        self.sandboxes = sandboxes;
        self
    }

    /// Sets the skill-preparation config the interpreter stages agents' skills with.
    #[must_use]
    pub fn with_skill_prep(mut self, skill_prep: SkillPrep) -> Self {
        self.skill_prep = skill_prep;
        self
    }

    /// Sets the lane registry `afkd.get_capacity` reads a lane's capacity off and
    /// `afkd.reset_capacity` restores a declared capacity from.
    #[must_use]
    pub fn with_queues(mut self, queues: Arc<QueueRegistry>) -> Self {
        self.queues = queues;
        self
    }

    /// Sets the service's own lane, the one its runs hold a place on.
    #[must_use]
    pub fn with_lane(mut self, lane: Option<Lane>) -> Self {
        self.lane = lane;
        self
    }

    /// Sets the seam a plugin action outside its service's own trigger child runs through.
    #[must_use]
    pub fn with_plugin_calls(mut self, plugin_calls: Arc<dyn PluginCalls + Send + Sync>) -> Self {
        self.plugin_calls = plugin_calls;
        self
    }

    /// Sets whether a successful keyless run keeps its run dir (`persist_runs`).
    #[must_use]
    pub fn with_persist_runs(mut self, persist_runs: bool) -> Self {
        self.persist_runs = persist_runs;
        self
    }

    /// Points a `persist_runs false` keyless service's run dirs at the ephemeral base `root`;
    /// a faulted run is later relocated onto the persistent tree by [`Self::reap_run_dir`].
    #[must_use]
    pub fn with_ephemeral_scratch_root(mut self, root: Option<PathBuf>) -> Self {
        self.ephemeral_scratch_root = root;
        self
    }

    /// Routes this service's command output through `sink` instead of the console, so an
    /// interactive front-end can keep it off its alternate screen.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn afkd_engine::log::LogSink>) -> Self {
        self.commands = self.commands.with_sink(sink);
        self
    }

    /// Diverts this service's verbatim child output through `sink`, leaving the narration on
    /// the [`Self::with_sink`] sink: the daemon keeps the child firehose out of the journal.
    #[must_use]
    pub fn with_output_sink(mut self, sink: Arc<dyn afkd_engine::log::LogSink>) -> Self {
        self.commands = self.commands.with_output_sink(sink);
        self
    }

    /// Writes the commands' output lines bare, untagged, as a script's terminal shows them.
    #[must_use]
    pub fn with_untagged_output(mut self) -> Self {
        self.commands = self.commands.with_untagged_output();
        self
    }

    /// Sets the captured-output payload a send's worker streams its child output through; the
    /// same sink as [`Self::with_sink`], so both share one ring.
    #[must_use]
    pub fn with_worker_capture(
        mut self,
        capture: Option<afkd_engine::log::CapturedOutput>,
    ) -> Self {
        self.worker_capture = capture;
        self
    }

    /// Sets the channel each run's trace is narrated on, as the tree of its steps.
    #[must_use]
    pub fn with_narration(mut self, narration: Option<Narration>) -> Self {
        self.narration = narration;
        self
    }

    /// Qualifies this service's worktree branch and dir with its own name: two keyless services
    /// on one `work_dir` running in the same second mint the same run token, and would
    /// otherwise reset or remove each other's checkout.
    #[must_use]
    pub fn with_worktree_namespace(mut self, name: impl Into<String>) -> Self {
        self.worktrees.set_namespace(Some(name.into()));
        self
    }

    /// Sets the civil-time clock keyless run ids are minted against.
    #[must_use]
    pub fn with_naming_clock(mut self, clock: Arc<dyn LogClock>) -> Self {
        self.naming_clock = clock;
        self
    }

    /// Sets the per-service file-log tee each keyless run installs its `run.log` into.
    #[must_use]
    pub fn with_run_log(mut self, run_log: Option<Arc<RunFileTee>>) -> Self {
        self.run_log = run_log;
        self
    }

    /// Sets the per-service JSONL trace sink each keyless run arms with its `trace.jsonl`.
    #[must_use]
    pub fn with_trace_sink(mut self, trace_sink: Option<Arc<JsonlTraceSink>>) -> Self {
        self.trace_sink = trace_sink;
        self
    }

    /// Sets the shared active-run registry a run registers its token into for its extent.
    #[must_use]
    pub fn with_active_runs(mut self, active_runs: Arc<ActiveRuns>) -> Self {
        self.active_runs = Some(active_runs);
        self
    }

    /// Derives the per-run context for one run from `base`, per the policy.
    ///
    /// # Errors
    ///
    /// A message naming the variable when `work_dir` or an `env` value references a
    /// run-injected var with no value in this run's environment: a reference never falls
    /// through to its literal text.
    fn context_for(
        &self,
        base: &RunContext,
        scratch: &ScratchPolicy,
    ) -> Result<RunContext, String> {
        let mut ctx = match scratch {
            ScratchPolicy::PerRunSubdir { manual } => {
                // The same-second conflict rule inserts `-<ms>` only on a real collision: the
                // natural name is statted in the live base, then in the root a failed run is kept
                // under. Both, since a failed run's live dir is gone by the next mint and its
                // kept copy must not be written into; in that order, since the copy lands before
                // the live dir is deleted, so a run moving between the two probes is still seen.
                let kind = if *manual {
                    RunKind::Manual
                } else {
                    RunKind::Interval
                };
                // Resolved once, so the collision probe and the join agree about the base.
                let scratch_base = self
                    .ephemeral_scratch_root
                    .as_deref()
                    .unwrap_or(&base.scratch_dir);
                let keep_root = self.keep_root(base);
                let name = run_id(self.naming_clock.now_local(), &kind, |candidate| {
                    scratch_base.join(candidate).exists()
                        || keep_root.is_some_and(|root| root.join(candidate).exists())
                });
                let token = RunToken::new(name);
                let scratch = scratch_base.join(token.as_str());
                // Best-effort: a failure surfaces later as a missing-file fault in a step.
                let _ = self.fs.create_dir_all(&scratch);
                let mut ctx = RunContext::new(base.working_dir.clone(), scratch, token);
                ctx.extra_env = base.extra_env.clone();
                // This arm builds a fresh context, so every seam the trigger and the
                // `ReportingRunner` stamped on the base is carried forward; a dropped one would
                // silently lose breadcrumbs, trace nodes, lifecycle commands or slot payloads.
                ctx.stop = base.stop.clone();
                ctx.report = base.report.clone();
                ctx.trace.clone_from(&base.trace);
                ctx.control = base.control.clone();
                ctx.service.clone_from(&base.service);
                ctx.configuration.clone_from(&base.configuration);
                ctx.payload.clone_from(&base.payload);
                ctx.slot_values.clone_from(&base.slot_values);
                ctx
            }
            // The trigger already prepared and populated the scratch directory.
            ScratchPolicy::CallerPrepared => base.clone(),
        };
        // A run masks with a copy of what its trigger's mask holds, on both policies: the base
        // lives as long as the arming, so a secret a run registers goes with the run instead of
        // piling up there for every later run to scan (reference §13.3).
        ctx.mask = base.mask.detached();
        // After the match, so it reaches both scratch policies; it wins a clash with a
        // wiring-injected base var, and an enclosing `env.vars` scope later wins over it.
        for (name, value) in &self.service_env {
            ctx.extra_env.insert(name.clone(), value.clone());
        }
        // Advertised to every child on both policies, and after the service `env`, so a
        // user's `AFKD_SCRATCH_DIR` cannot repoint the agent at a directory afkd never
        // created.
        ctx.extra_env.insert(
            ENV_SCRATCH_DIR.to_owned(),
            ctx.scratch_dir.to_string_lossy().into_owned(),
        );
        // Stamped after the match so it survives the `PerRunSubdir` rebuild.
        ctx.captured_output.clone_from(&self.worker_capture);
        // Late-bind the `@{run:KEY}` references the const pass left in the `env` baseline,
        // against a map built from `ctx.scratch_dir` alone, so a user's binding cannot
        // repoint them.
        let context = ctx.run_context_map();
        for value in ctx.extra_env.values_mut() {
            if afkd_lang::has_context_ref(value) {
                *value = afkd_lang::bind_run_context(value, &context)?;
            }
        }
        // `work_dir` too: it anchors every relative path, so a literal would misdirect the
        // whole run.
        let raw_working_dir = ctx.working_dir.to_string_lossy().into_owned();
        if afkd_lang::has_context_ref(&raw_working_dir) {
            ctx.working_dir =
                PathBuf::from(afkd_lang::bind_run_context(&raw_working_dir, &context)?);
        }
        Ok(ctx)
    }

    /// Opens this run's `run.log` and arms its `trace.jsonl` inside its run dir for the run's
    /// extent, returning the guard that clears both on drop. Only the keyless path opens here;
    /// a `CallerPrepared` trigger opens its own. Either leg is a no-op when unwired.
    fn run_files(&self, ctx: &RunContext, scratch: &ScratchPolicy) -> Option<RunFileLog<'_>> {
        if !matches!(scratch, ScratchPolicy::PerRunSubdir { .. }) {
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

    /// Interprets `body` under `ctx`, bracketed by the run's `began` and `ended` records on
    /// the trace sink, so `afk runs` can tell a run between two top-level steps from one that
    /// has ended; `began` also names the run's root line, [`Body::root`]. Written here because
    /// this is inside the armed window for both scratch
    /// policies; the outcome maps as the `ReportingRunner`'s does, so the two agree. The run's
    /// trace is narrated on the service's channel, the tree of its steps as they happen,
    /// under that same root line, masked. A panic inside the interpretation is the run's
    /// fault, `panicked: <message>`, recorded like any other on the same narrated trace, so the
    /// run closes its trace, says why and is kept. `parks` is the trigger's verdict on the
    /// finished run, taken once before the `ended` record: a run it parks is recorded
    /// `parked` and its facts come back parked; `None` for a body no trigger classifies.
    fn interpret(
        &self,
        body: &Body,
        base: &RunContext,
        on_lane: bool,
        parks: Option<&dyn Fn(&RunFacts) -> bool>,
    ) -> RunFacts {
        let sink = self.trace_sink.as_deref();
        let root = base
            .mask
            .mask(&body.root(base.claim.as_deref()))
            .into_owned();
        if let Some(sink) = sink {
            sink.run_began(&root);
        }
        let mut narrated = base.clone();
        if let Some(narration) = &self.narration {
            let narration = Narration {
                sink: MaskedSink::over(&narration.sink, &base.mask),
                ..narration.clone()
            };
            narrated.trace = base.trace.narrated(narration, root);
        }
        let ctx = &narrated;
        let started = self.clock.now();
        let declared = self.queues.declared();
        let process_jail = self
            .process_jails
            .as_ref()
            .map(|jails| jails.host(&self.process_groups, &self.commands, &self.worktrees));
        let jails: &dyn JailHost = match &process_jail {
            Some(process_jail) => process_jail,
            None => &InProcessJail,
        };
        let mut facts = afkd_engine::recover::recovered(|| {
            panic_on_request(ctx, on_lane);
            Interpreter::new(
                &*self.worker,
                &self.commands,
                &self.fs,
                &self.worktrees,
                &self.workflows,
                &self.agents,
                self.process_groups.as_ref(),
                &self.clock,
                &self.unix_clock,
                &self.host,
                &self.random,
                &self.http,
                &self.sandboxes,
                &self.skill_prep,
            )
            .with_queues(&declared)
            .with_lanes(&self.queues)
            .with_plugin_calls(&*self.plugin_calls)
            .with_tools(&self.tools)
            .with_secrets(&self.secrets)
            .with_jails(jails)
            .run(body, ctx)
        })
        .unwrap_or_else(|reason| {
            // An afkd bug, not the config's: the run's record names it as it would a `fail()`.
            afkd_engine::eval::record_fault(ctx, &reason);
            RunFacts::of(Signal::Fault(reason))
        });
        // Measured before the trigger's verdict, so its call is not the run's wall time.
        let elapsed = sink.map(|_| self.clock.now().saturating_duration_since(started));
        // The verdict is taken here, ahead of the end record, so the record and the report
        // read the same facts.
        facts.parked = parks.is_some_and(|parks| parks(&facts));
        if let (Some(sink), Some(elapsed)) = (sink, elapsed) {
            sink.run_ended(
                facts.verdict(),
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            );
        }
        facts
    }

    /// Registers this run's `(service, run_token)` in the shared [`ActiveRuns`] registry for
    /// the run's extent, the token its child's process group is tracked under. `None` when no
    /// registry is wired or there is no service. A wedged run never drops the guard, so
    /// `Force` can still reach the live group.
    fn install_active_run(&self, ctx: &RunContext) -> Option<ActiveRunGuard<'_>> {
        let active_runs = self.active_runs.as_ref()?;
        let service = ctx.service.as_ref()?;
        active_runs.register(service, ctx.run_token.as_str());
        Some(ActiveRunGuard {
            active_runs,
            service: service.clone(),
            token: ctx.run_token.as_str().to_owned(),
        })
    }

    /// The persistent root a failed keyless run is moved onto, when it mints under an
    /// ephemeral base; `None` when the live base is the persistent root itself.
    fn keep_root<'a>(&self, base: &'a RunContext) -> Option<&'a Path> {
        self.ephemeral_scratch_root
            .as_ref()
            .map(|_| base.scratch_dir.as_path())
    }

    /// Disposes of a `persist_runs false` service's run dir at run end, through
    /// [`dispose_run_dir`]: a clean run's dir is deleted, a faulted one kept, and moved from
    /// an ephemeral base onto `keep_under`. Only on the keyless path, where `run_dir` is
    /// the dir this runner minted; a plugin trigger's `init`/`cleanup` run in its base context,
    /// and reaping that would delete the service's whole runs root. Called after the guards
    /// closed the transcripts, so both are complete.
    fn reap_run_dir(
        &self,
        outcome: &Signal,
        run_dir: &Path,
        keep_under: Option<&Path>,
        scratch: &ScratchPolicy,
    ) {
        if self.persist_runs || !matches!(scratch, ScratchPolicy::PerRunSubdir { .. }) {
            return;
        }
        dispose_run_dir(
            run_dir,
            keep_under,
            matches!(outcome, Signal::Proceed | Signal::Break),
        );
    }

    /// Makes the scratch dir `dir` of a body run under [`ScratchPolicy::CallerPrepared`] when
    /// it is missing, and returns every directory it made, deepest first. Every jail binds
    /// the scratch dir, so it must exist before the body spawns one, and a plugin trigger
    /// makes it only for its own first attempt: an `on_start` on a machine where the service
    /// has never run, or a restart after its runs were disposed of, would find nothing to
    /// bind. A dir that already exists, a hook's attempt dir or a kept run's, is never made,
    /// so the result is empty. Best-effort, as the minting arm is: a failure surfaces later
    /// as a missing-file fault in a step.
    fn ready_scratch(&self, dir: &Path) -> Vec<PathBuf> {
        let made: Vec<PathBuf> = dir
            .ancestors()
            .take_while(|ancestor| !ancestor.as_os_str().is_empty() && !ancestor.exists())
            .map(Path::to_path_buf)
            .collect();
        if !made.is_empty() {
            let _ = self.fs.create_dir_all(dir);
        }
        made
    }

    /// Disposes of what [`Self::ready_scratch`] made, as a `persist_runs false` run's own dir
    /// is disposed of: a machine that keeps no runs keeps none of it. The scratch dir goes
    /// whole, then each ancestor made with a strict `remove_dir`, which refuses a non-empty
    /// directory, so a sibling service's dir made meanwhile survives. Nothing is removed
    /// when nothing was made, when runs are kept, or when the body faulted, which is kept
    /// as a run is. Best-effort: errors are swallowed.
    fn unready_scratch(&self, made: &[PathBuf], clean: bool) {
        if self.persist_runs || !clean {
            return;
        }
        let Some((scratch, ancestors)) = made.split_first() else {
            return;
        };
        let _ = self.fs.remove_dir_all(scratch);
        for ancestor in ancestors {
            let _ = self.fs.remove_dir(ancestor);
        }
    }
}

/// Deregisters this run's `(service, token)` when dropped, even on an early return or
/// panic. A wedged run never drops it, leaving the token for `Force`.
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
        self.run_once_facts(base).outcome
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        // `duration` stays zero: the `ReportingRunner` stamps the authoritative span.
        self.run_in(base, &self.on_trigger, true, None, &self.scratch)
    }

    fn run_once_settled(&self, base: &RunContext, parks: &dyn Fn(&RunFacts) -> bool) -> RunFacts {
        self.run_in(base, &self.on_trigger, true, Some(parks), &self.scratch)
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // Nothing to run, so no run: a run dir for an empty body is a record of nothing,
        // and every arm and stop of a service with no `init`/`cleanup` would leave one.
        if body.is_empty() {
            return Signal::Proceed;
        }
        self.run_in(base, body, false, None, &self.scratch).outcome
    }

    fn run_hook(&self, base: &RunContext, body: &Body) -> Signal {
        // The failed run's own kept directory, already prepared: the hook runs in it as
        // a caller-prepared body does, minting no dir, opening no `run.log` or trace over
        // the run's own and reaping nothing, whatever this runner's policy is.
        if body.is_empty() {
            return Signal::Proceed;
        }
        self.run_in(base, body, false, None, &ScratchPolicy::CallerPrepared)
            .outcome
    }
}

impl ServiceRunner {
    /// Runs `body` once from `base`, the path a run and an `init`/`cleanup` body share, so a
    /// lifecycle spawn is confined exactly as a run's: derives the context, opens the run's
    /// files and registers its token for the body's extent, interprets, disposes of the run dir.
    /// `on_lane` is whether `body` holds the service's lane: a run does, and `init`/`cleanup`
    /// never take it. `parks` is the trigger's verdict on the run, `None` for a body none
    /// classifies. `scratch` is the policy this one body applies: the runner's own for a
    /// run and an `init`/`cleanup`, [`ScratchPolicy::CallerPrepared`] for an `on_fail` that
    /// runs in the failed run's directory.
    fn run_in(
        &self,
        base: &RunContext,
        body: &Body,
        on_lane: bool,
        parks: Option<&dyn Fn(&RunFacts) -> bool>,
        scratch: &ScratchPolicy,
    ) -> RunFacts {
        let ctx = match self.context_for(base, scratch) {
            Ok(ctx) => ctx,
            // An unresolvable run-injected reference faults the run before any step.
            Err(msg) => return RunFacts::of(Signal::Fault(msg)),
        };
        // Stamped on the derived context: the `PerRunSubdir` arm rebuilds it from scratch.
        // The place is the run's own thread's: the `QueuedRunner` above took it here, and an
        // `unqueue` block gives it back and takes it again for that thread.
        // A retake that is cut cancels the place's stop, so it is a child of the run's: the
        // cancel ends this run and never the token the trigger loop and `cleanup` share, which
        // a drain only winds down.
        let ctx = match (&self.lane, on_lane) {
            (Some(lane), true) => {
                let run_stop = ctx.stop.child();
                ctx.with_lane_held(HeldPlace::new(
                    Arc::clone(lane.slot()),
                    lane.member(),
                    lane.place(),
                    run_stop.clone(),
                ))
                .with_stop(run_stop)
            }
            _ => ctx,
        };
        // Captured before the guards so the reap can find it after they drop.
        let run_dir = ctx.scratch_dir.clone();
        // A plugin trigger makes the dir for its first attempt only, and every jail binds it.
        let made = match scratch {
            ScratchPolicy::CallerPrepared => self.ready_scratch(&run_dir),
            ScratchPolicy::PerRunSubdir { .. } => Vec::new(),
        };
        // An inner scope, so the guards close the files before a reap removes the dir.
        let facts = {
            let _run_files = self.run_files(&ctx, scratch);
            // A wedge never drops this guard, leaving the token for `Force`.
            let _active_run = self.install_active_run(&ctx);
            self.interpret(body, &ctx, on_lane, parks)
        };
        // The dir's last component is the run id on both policies; read back rather than
        // recomputed, so `@{run:name}` cannot disagree with the directory on disk.
        let facts = match run_dir.file_name().and_then(|name| name.to_str()) {
            Some(name) => facts.with_run_id(name),
            // No final component (`/`, `..`): leave it unstamped rather than invent a name.
            None => facts,
        };
        self.reap_run_dir(&facts.outcome, &run_dir, self.keep_root(base), scratch);
        self.unready_scratch(
            &made,
            matches!(facts.outcome, Signal::Proceed | Signal::Break),
        );
        facts
    }
}

/// The test affordance naming the service whose runs panic, read only in debug builds so a
/// release build has no seam.
#[cfg(debug_assertions)]
const TEST_PANIC_RUN_ENV: &str = "AFKD_TEST_PANIC_RUN";

/// Panics a run of the service [`TEST_PANIC_RUN_ENV`] names, never its `init`/`cleanup`
/// (`on_lane` is true exactly for a run): no config can make a run panic, and the e2e that
/// pins how a panicking run is recorded drives the real daemon. Called before
/// `Interpreter::run`, since a panic inside a node the interpreter opened would leave that
/// node unclosed, and the e2e pins a trace with none open.
#[cfg(debug_assertions)]
fn panic_on_request(ctx: &RunContext, on_lane: bool) {
    let Some(service) = ctx.service.as_ref().filter(|_| on_lane) else {
        return;
    };
    let requested = std::env::var_os(TEST_PANIC_RUN_ENV).is_some_and(|v| v == service.as_str());
    assert!(!requested, "a test panic in a run of {service}");
}

/// A release build has no test seam, so a run never panics on request.
#[cfg(not(debug_assertions))]
#[inline]
fn panic_on_request(_ctx: &RunContext, _on_lane: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jail::NESTING_REFUSED;
    use afkd_engine::log::{RUN_LOG_FILE, TRACE_FILE};
    use afkd_engine::queue::Place;
    use afkd_engine::testutil::{
        call_stmt, code_body, send_stmt, shell_body, shell_stmt, worktree_stmt, RecordingWorker,
    };
    use afkd_engine::worker::RunOutcome;
    use afkd_lang::QueuePriority;
    use afkd_lang::SettingsTree;
    use std::fmt::Write as _;
    use std::num::NonZeroU32;
    use std::time::Duration;
    use tempfile::TempDir;

    /// A narration channel over `sink` writing `prefix` before each line and showing `level`,
    /// cut at 120 columns.
    fn narration(
        sink: &Arc<dyn afkd_engine::log::LogSink>,
        prefix: &str,
        level: afkd_engine::narrate::Level,
    ) -> Narration {
        Narration {
            sink: Arc::clone(sink),
            prefix: Arc::from(prefix.as_bytes()),
            level,
            width: 120,
        }
    }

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
            configuration: None,
            namespace: String::new(),
            line: 1,
            file: PathBuf::new(),
            worker_kind: "test-worker".into(),
            timeout: Duration::from_secs(3600),
            skills: Vec::new(),
            settings: SettingsTree::default(),
            plugin_settings: Vec::new(),
            reply: None,
            tools: Vec::new(),
            declared: None,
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
    fn run_dirs_in(root: &Path) -> Vec<String> {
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

    // ---- a caller-prepared scratch dir that is missing (the first run of a service) ----

    /// A service name wide and non-ASCII, as a joined machine's can be.
    const WIDE_SERVICE: &str = "ünï-サービス-wide";

    /// Runs `steps` once as a `CallerPrepared` body over the base scratch dir
    /// `<tmp>/state/runs/<WIDE_SERVICE>`, with `persist_runs` as given. Each step list starts
    /// with a write of `$AFKD_SCRATCH_DIR` into `<tmp>/proof`, which fails unless that dir
    /// existed while the body ran. Returns the temp root, the scratch dir and the signal.
    fn run_in_missing_scratch(
        persist: bool,
        steps: &[&str],
        prepare: impl FnOnce(&Path),
    ) -> (TempDir, PathBuf, Signal) {
        let dir = TempDir::new().unwrap();
        let scratch = dir.path().join("state/runs").join(WIDE_SERVICE);
        prepare(&scratch);
        let proof = dir.path().join("proof");
        let mut body = vec![shell_stmt(&format!(
            r#"test -d "$AFKD_SCRATCH_DIR" && printf '%s' "$AFKD_SCRATCH_DIR" > '{}'"#,
            proof.display()
        ))];
        body.extend(steps.iter().map(|step| shell_stmt(step)));
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(body),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::CallerPrepared,
            LinePrefix::plain(WIDE_SERVICE),
        )
        .with_persist_runs(persist);
        let ctx = RunContext::new(dir.path(), &scratch, RunToken::new("base"));
        let signal = runner.run_once(&ctx);
        (dir, scratch, signal)
    }

    #[test]
    fn a_caller_prepared_run_makes_a_missing_scratch_dir_and_disposes_of_it() {
        // (label, persist_runs, extra steps, whether the scratch dir is left, whether the
        // `state/runs` ancestors it made are left, whether the body ended clean).
        let cases = [
            ("persist_runs true keeps it", true, vec![], true, true, true),
            (
                "persist_runs false and clean removes what it made",
                false,
                vec![],
                false,
                false,
                true,
            ),
            (
                "persist_runs false with a fault keeps it",
                false,
                vec!["false"],
                true,
                true,
                false,
            ),
        ];
        for (label, persist, steps, scratch_left, ancestors_left, clean) in cases {
            let (dir, scratch, signal) = run_in_missing_scratch(persist, &steps, |_| {});
            assert_eq!(
                matches!(signal, Signal::Proceed | Signal::Break),
                clean,
                "{label}: {signal:?}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("proof")).unwrap(),
                scratch.to_string_lossy(),
                "{label}: the dir existed while the body ran",
            );
            assert_eq!(scratch.exists(), scratch_left, "{label}: the scratch dir");
            assert_eq!(
                dir.path().join("state/runs").exists(),
                ancestors_left,
                "{label}: the `runs` ancestor"
            );
            assert_eq!(
                dir.path().join("state").exists(),
                ancestors_left,
                "{label}: the `state` ancestor"
            );
            assert!(dir.path().exists(), "{label}: the tmp root was never ours");
        }
    }

    #[test]
    fn a_sibling_made_in_an_ancestor_during_the_body_survives_its_disposal() {
        let (dir, scratch, signal) = run_in_missing_scratch(
            false,
            &[r#"mkdir -p "$AFKD_SCRATCH_DIR/../sibling""#],
            |_| {},
        );
        assert_eq!(signal, Signal::Proceed);
        assert!(!scratch.exists(), "the scratch dir is removed");
        assert!(
            dir.path().join("state/runs/sibling").is_dir(),
            "the strict removal refuses the non-empty `runs`, and the sibling lives"
        );
    }

    #[test]
    fn a_scratch_dir_that_already_existed_is_left_exactly_as_it_was() {
        let (dir, scratch, signal) = run_in_missing_scratch(false, &[], |scratch| {
            std::fs::create_dir_all(scratch.join("kept-run")).unwrap();
            std::fs::write(scratch.join("kept-run/run.log"), "kept").unwrap();
        });
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            std::fs::read_to_string(scratch.join("kept-run/run.log")).unwrap(),
            "kept",
            "a kept run in an existing service root stays"
        );
        assert!(dir.path().join("proof").is_file());
    }

    // ---- `persist_runs` run-dir reaping (the create-then-delete-on-success seam) ----

    /// Builds a keyless `PerRunSubdir` runner over `body` with the fixed naming clock, so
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
            let signal = if lifecycle {
                runner.run_body(&base, &body)
            } else {
                runner.run_once(&base)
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

    // ---- `on_fail`: a hook runs in the failed run's own dir ----

    /// A hook on a `PerRunSubdir` runner runs in the dir it is handed, as a caller-prepared
    /// body does: no new dir, the run's `run.log` untouched, nothing reaped even under
    /// `persist_runs false`, and `AFKD_SCRATCH_DIR` the run's own.
    #[test]
    fn a_hook_runs_in_the_dir_it_is_handed_and_touches_nothing_else() {
        use afkd_engine::log::{stdio_sink, RunFileTee};

        let dir = TempDir::new().unwrap();
        let tee = Arc::new(RunFileTee::new(fixed_clock(), stdio_sink()));
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = ephemeral_runner(&dir, Body::default())
            .with_run_log(Some(Arc::clone(&tee)))
            .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let kept = dir.path().join("scratch/260626-174209-failed");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join(RUN_LOG_FILE), "the run's own log — 日本\n").unwrap();
        let base = RunContext::new(
            dir.path(),
            kept.clone(),
            RunToken::new("260626-174209-on_fail"),
        );
        let body = shell_body(r#"printf '%s' "$AFKD_SCRATCH_DIR" > "$AFKD_SCRATCH_DIR/hook.seen""#);

        assert_eq!(runner.run_hook(&base, &body), Signal::Proceed);

        assert_eq!(
            std::fs::read_to_string(kept.join("hook.seen")).unwrap(),
            kept.display().to_string(),
            "AFKD_SCRATCH_DIR is the failed run's dir"
        );
        assert_eq!(
            run_dirs_in(&dir.path().join("scratch")),
            ["260626-174209-failed"],
            "no dir minted, and the kept one not reaped"
        );
        assert_eq!(
            std::fs::read_to_string(kept.join(RUN_LOG_FILE)).unwrap(),
            "the run's own log — 日本\n",
            "the run's run.log is left as it was"
        );
        assert!(!kept.join(TRACE_FILE).exists(), "no trace opened over it");
        assert!(!dir.path().join("tmp").exists(), "nothing minted in temp");
        // An empty body is nothing to run.
        assert_eq!(runner.run_hook(&base, &Body::default()), Signal::Proceed);
    }

    /// Through the bracket: an ephemeral run that faults is relocated onto the persistent
    /// tree, and its `on_fail` still writes into that kept `scratch/<run id>/`.
    #[test]
    fn an_on_fail_of_an_ephemeral_run_writes_into_its_kept_dir() {
        use afkd_engine::control::ControlHandle;
        use afkd_engine::supervisor::ReportingRunner;
        use afkd_engine::testutil::RecordingReporter;

        let dir = TempDir::new().unwrap();
        let runner = ephemeral_runner(&dir, shell_body("false"));
        let reporting = ReportingRunner::new(
            Arc::new(runner),
            RecordingReporter::shared().handle("probe"),
            afkd_engine::log::stdio_sink(),
            ControlHandle::noop(),
            "probe".into(),
            None,
            afkd_engine::trace::TraceHandle::noop(),
            false,
        )
        .with_on_fail(shell_body(r#"touch "$AFKD_SCRATCH_DIR/on_fail.seen""#));

        let facts = reporting.run_once_facts(&base_in(&dir));

        assert!(matches!(facts.outcome, Signal::Fault(_)), "{facts:?}");
        assert_eq!(facts.run_id.as_deref(), Some(FIXED_NAME));
        assert!(
            dir.path()
                .join(format!("scratch/{FIXED_NAME}/on_fail.seen"))
                .is_file(),
            "the hook wrote into the kept run dir"
        );
        assert_eq!(
            run_dirs_in(&dir.path().join("scratch")),
            [FIXED_NAME],
            "one dir for the run"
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

    /// On the **lifecycle** path and with the real transcripts: a faulted `init` run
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
            .with_narration(Some(narration(
                &sink,
                "[probe] ",
                afkd_engine::narrate::Level::Every,
            )))
            .with_run_log(Some(Arc::clone(&tee)))
            .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "probe",
            fixed_clock(),
        );
        let base = base_in(&dir).with_trace(handle);
        // An `init` that prints, then fails to start.
        let body = code_body(vec![
            shell_stmt(r"printf 'starting supervise.sh\n'"),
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

    /// Two faulted ephemeral runs in the same second each keep a run dir of their own. The
    /// first one's live dir is gone from temp by the second mint, so only its kept copy says
    /// the name is taken; a probe of the live base alone hands the second run the same name
    /// and its copy lands file by file in the first run's kept dir.
    #[test]
    fn two_same_second_faulted_ephemeral_runs_keep_a_dir_each() {
        use afkd_engine::log::{stdio_sink, RunFileTee};

        let dir = TempDir::new().unwrap();
        let tee = Arc::new(RunFileTee::new(fixed_clock(), stdio_sink()));
        let sink = Arc::clone(&tee) as Arc<dyn afkd_engine::log::LogSink>;
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let body = code_body(vec![
            shell_stmt(r#"printf 'ran in %s\n' "$AFKD_SCRATCH_DIR""#),
            shell_stmt("false"),
        ]);
        let runner = ephemeral_runner(&dir, body)
            .with_sink(Arc::clone(&sink))
            .with_narration(Some(narration(
                &sink,
                "[probe] ",
                afkd_engine::narrate::Level::Every,
            )))
            .with_run_log(Some(Arc::clone(&tee)))
            .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "probe",
            fixed_clock(),
        );
        let base = base_in(&dir).with_trace(handle);

        let first = runner.run_once_facts(&base);
        let second = runner.run_once_facts(&base);

        for facts in [&first, &second] {
            assert!(
                matches!(facts.outcome, Signal::Fault(_)),
                "the nonzero run_cmd faults the run: {:?}",
                facts.outcome,
            );
        }
        let scratch = dir.path().join("scratch");
        assert_eq!(
            run_dirs_in(&scratch),
            [FIXED_NAME, FIXED_NAME_MS],
            "each faulted run keeps a dir of its own",
        );
        assert_eq!(first.run_id.as_deref(), Some(FIXED_NAME));
        assert_eq!(second.run_id.as_deref(), Some(FIXED_NAME_MS));
        let tmp = dir.path().join("tmp");
        for (own, other) in [(FIXED_NAME, FIXED_NAME_MS), (FIXED_NAME_MS, FIXED_NAME)] {
            let kept = scratch.join(own);
            let log = std::fs::read_to_string(kept.join(RUN_LOG_FILE)).unwrap();
            let ran_in = |name: &str| format!("ran in {}\n", tmp.join(name).display());
            assert!(
                log.contains(&ran_in(own)) && !log.contains(&ran_in(other)),
                "`{own}/run.log` holds its own run and only that: {log:?}",
            );
            let trace = std::fs::read_to_string(kept.join(TRACE_FILE)).unwrap();
            assert_eq!(
                trace.matches(r#"{"ev":"began""#).count(),
                1,
                "`{own}/trace.jsonl` holds one run's records: {trace}",
            );
        }
        assert!(!tmp.exists(), "nothing is left behind in temp");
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
                vec![FIXED_NAME.to_owned()],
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
                on_trigger: code_body(vec![agent_step("first"), agent_step("second")])
                    .confined(Some(afkd_lang::UNCONFINED)),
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
        assert_eq!(facts.duration, Duration::ZERO);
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
        subdirs.insert("test-worker".to_owned(), PathBuf::from("plugin"));
        let skill_prep = SkillPrep::new(vec![root.clone()], subdirs);

        let mut planner = agent("planner");
        planner.skills = vec!["code/review".into()];
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![send_stmt("planner", "go")])
                    .confined(Some(afkd_lang::UNCONFINED)),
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
                Some(FIXED_NAME.to_owned()),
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
            let ctx = runner.context_for(&base, &runner.scratch).unwrap();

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
            // What the trigger passes its run slots (reference §10.3) reaches the run too.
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
        // breadcrumb reaches the recorder, and `afkd.stop(self)` arrives on the channel
        // as `Stop("svc")`, sent when the code ends.
        use afkd_engine::control::{control_channel, ControlHandle, Roster, ServiceControl};
        use afkd_engine::testutil::RecordingReporter;

        let dir = TempDir::new().unwrap();
        let mock = RecordingWorker::new();
        mock.push(RunOutcome::finished());
        let stop_self = call_stmt(
            "afkd",
            "stop",
            vec![afkd_lang::ir::Arg {
                name: None,
                mutable: false,
                value: afkd_lang::ir::Expr::SelfRef,
            }],
        );
        let runner = ServiceRunner::new(
            Arc::new(mock),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: code_body(vec![send_stmt("coder", "go"), stop_self])
                    .confined(Some(afkd_lang::UNCONFINED)),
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
            .with_control(ControlHandle::new(tx, Roster::default()))
            .with_service("svc");
        assert_eq!(runner.run_once(&base), Signal::Proceed);
        assert_eq!(
            rec.snapshot(),
            vec![
                "step:svc:jail unconfined".to_owned(),
                "step:svc:▶ coder".to_owned()
            ]
        );
        let sent: Vec<ServiceControl> = rx.try_iter().map(|req| req.command).collect();
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Stop(name)] if name == "svc"),
            "expected one Stop(\"svc\") through the rebuilt context, got {sent:?}"
        );
    }

    /// `fs.remove_file("absent — 不在.lock", force: true)`, a file call that goes well on a
    /// file that is not there.
    fn remove_absent_file() -> afkd_lang::ir::Stmt {
        call_stmt(
            "fs",
            "remove_file",
            vec![
                afkd_lang::ir::Arg {
                    name: None,
                    mutable: false,
                    value: afkd_lang::ir::Expr::Value(afkd_lang::Value::Str(
                        "absent — 不在.lock".into(),
                    )),
                },
                afkd_lang::ir::Arg {
                    name: Some("force".into()),
                    mutable: false,
                    value: afkd_lang::ir::Expr::Value(afkd_lang::Value::Bool(true)),
                },
            ],
        )
    }

    #[test]
    fn narration_reaches_the_sink_on_every_trigger() {
        // The tree of a run's steps rides the channel `with_narration` sets, whichever
        // trigger runs it, not just the caller-prepared one: the `PerRunSubdir` arm IS the
        // interval/daily/hourly/fswatch path that rebuilds a fresh context, the one a
        // `ctx.log` route would drop on. Headless wires the same `Arc` sink to the console,
        // so the same lines flow there, and the command runner adds none of its own.
        use afkd_engine::log::LogSink;
        use afkd_engine::narrate::Level;
        use afkd_engine::testutil::RecordingSink;

        let remove = remove_absent_file();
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
            .with_narration(Some(narration(&sink, "[svc] ", Level::Every)));
            assert_eq!(runner.run_once(&base_in(&dir)), Signal::Proceed);
            assert_eq!(
                captured.trimmed(),
                [
                    "[svc] main",
                    "[svc]   $ true",
                    "[svc]   fs.remove_file(\"absent — 不在.lock\", force=true)",
                ],
                "{label}"
            );
        }
    }

    #[test]
    fn a_failures_channel_prints_only_the_failed_step_and_the_lines_above_it() {
        // A script without `-v`: a command and a file call that went well print nothing,
        // the command that fails prints itself under the run's line with why, and the run's
        // own reason is left to the script's last line.
        use afkd_engine::log::LogSink;
        use afkd_engine::narrate::Level;
        use afkd_engine::testutil::RecordingSink;

        let remove = remove_absent_file();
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
                    on_trigger: code_body(vec![
                        shell_stmt("true"),
                        remove.clone(),
                        shell_stmt("exit 4"),
                    ]),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: Vec::new(),
                },
                scratch,
                LinePrefix::plain("svc"),
            )
            .with_sink(Arc::clone(&sink))
            .with_narration(Some(narration(&sink, "[svc] ", Level::Failures)));
            assert!(
                matches!(runner.run_once(&base_in(&dir)), Signal::Fault(_)),
                "{label}"
            );
            assert_eq!(
                captured.trimmed(),
                [
                    "[svc] main",
                    "[svc]   $ exit 4",
                    "[svc]     ✗ exit 4 failed: exit status 4",
                ],
                "{label}"
            );
        }
    }

    #[test]
    fn each_run_masks_with_a_copy_of_the_secrets_its_trigger_holds() {
        // A trigger hands every run of its arming one base context, for as long as it stays
        // armed. Each run's mask starts as a copy of the base's, so what one run registers
        // goes when it ends: the base and the next run never hold it, while the clones within
        // the run, its procs and `parallel` branches, share it (reference §13.3). The secrets a
        // config held at load are registered by each run anew.
        let mut load = Secrets::new();
        load.add("tok-load");
        for (label, scratch) in [
            ("per-run", ScratchPolicy::PerRunSubdir { manual: false }),
            ("caller-prepared", ScratchPolicy::CallerPrepared),
        ] {
            let dir = TempDir::new().unwrap();
            let runner = ServiceRunner::new(
                Arc::new(RecordingWorker::new()),
                ChildProcessGroups::new(),
                dir.path(),
                ServiceDef {
                    on_trigger: code_body(vec![shell_stmt("true")]),
                    workflows: Vec::new(),
                    agents: Vec::new(),
                    env: Vec::new(),
                },
                scratch,
                LinePrefix::plain("svc"),
            )
            .with_naming_clock(fixed_clock())
            .with_secrets(load.clone());
            let base = base_in(&dir);
            base.mask.add("tok-armed — 秘密");
            let first = runner.context_for(&base, &runner.scratch).unwrap();
            let branch = first.clone();
            branch.mask.add("tok-first-run");
            let line = "tok-first-run, tok-armed — 秘密";
            assert_eq!(first.mask.mask(line), "***, ***", "{label}");
            let second = runner.context_for(&base, &runner.scratch).unwrap();
            assert_eq!(second.mask.mask(line), "tok-first-run, ***", "{label}");
            assert_eq!(base.mask.mask(line), "tok-first-run, ***", "{label}");
            // Two whole runs leave the base holding what it held before them.
            assert_eq!(runner.run_once(&base), Signal::Proceed, "{label}");
            assert_eq!(runner.run_once(&base), Signal::Proceed, "{label}");
            assert_eq!(base.mask.held().len(), 1, "{label}: {:?}", base.mask);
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
        let sink: Arc<dyn afkd_engine::log::LogSink> =
            Arc::<afkd_engine::testutil::RecordingSink>::clone(&captured);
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
        .with_narration(Some(narration(
            &sink,
            "[svc] ",
            afkd_engine::narrate::Level::Every,
        )))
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
                .any(|l| l == "[svc]   git.worktree(\"main\")\n"),
            "{name}: the scope is a step of the run's tree: {lines:?}"
        );
        // The body ran, inside the copy, on that very branch.
        assert!(
            lines.iter().any(|l| l.trim_end().ends_with(&branch)),
            "{name}: the body's `rev-parse HEAD` printed {branch}: {lines:?}"
        );
    }

    // ---- code, from source to a real `/bin/sh` (reference §4.10, §14.2) ----

    /// No plugin is installed, so none has a schema; the agent kinds are claude's and codex's.
    struct NoPlugins;
    impl afkd_lang::Schemas for NoPlugins {
        fn plugin(&self, _: &str) -> Option<&afkd_lang::PluginSchema> {
            None
        }
        fn has_skill(&self, _: &str) -> bool {
            false
        }
        fn agents(&self) -> &'static [afkd_lang::AgentDecl] {
            afkd_engine::testutil::agents()
        }
    }

    /// A runner over service `site` of the `daemon.afk` `src`, run in `work`.
    fn code_runner(work: &TempDir, src: &str) -> ServiceRunner {
        site_runner(work, &code_config(src))
    }

    /// The `daemon.afk` `src`: loaded, checked, built and lowered for real.
    fn code_config(src: &str) -> afkd_lang::Config {
        let conf = TempDir::new().unwrap();
        std::fs::write(conf.path().join("daemon.afk"), src).unwrap();
        let env = |_: &str| None;
        let load = afkd_lang::LoadOptions {
            installed: &[],
            by_hand: false,
            agents: afkd_engine::testutil::agents(),
            tests: afkd_lang::Tests::Skip,
        };
        let entry = conf.path().join("daemon.afk");
        let program = afkd_lang::load_from(afkd_lang::Tree::Disk, &entry, &load);
        let resolve = afkd_lang::ResolveOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            evaluation: afkd_lang::Evaluation::Load,
            tests: afkd_lang::Tests::Skip,
        };
        let resolved = afkd_lang::resolve(&program, &resolve);
        let opts = afkd_lang::CheckOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            evaluation: afkd_lang::Evaluation::Load,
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

    /// `daemon.afk` whose service `site` runs `body` on each run, with the std imports
    /// `body` uses on its first line.
    fn code_site(body: &str) -> String {
        let mut imports = vec!["afkd", "svc:manual"];
        for (path, uses) in [
            ("std:env", ["env."].as_slice()),
            ("std:fs", &["fs."]),
            ("std:git", &["git."]),
        ] {
            if uses.iter().any(|u| body.contains(u)) {
                imports.push(path);
            }
        }
        let imports: Vec<String> = imports.iter().map(|p| format!("import \"{p}\"")).collect();
        let imports = imports.join("; ");
        let body: String = body.lines().fold(String::new(), |mut out, l| {
            let _ = writeln!(out, "    {l}");
            out
        });
        format!(
            "{imports}\n\nsite :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n{body}  }}\n}}\n"
        )
    }

    /// What one run of a `site` running `body` left behind: how it ended, its run
    /// dir's `trace.jsonl` (`None` when it wrote none) and `run.log`, and the lines the
    /// console saw. Wired as the daemon wires a service: one tee to the console and the
    /// run's `run.log` INSIDE its run dir, the run's trace through the per-run
    /// `trace.jsonl` sink beside it.
    fn code_recorded(body: &str) -> (Signal, Option<String>, String, Vec<String>) {
        use afkd_engine::log::{LogSink, RunFileTee};

        let work = TempDir::new().unwrap();
        let console = afkd_engine::testutil::RecordingSink::shared();
        let tee = Arc::new(RunFileTee::new(
            fixed_clock(),
            Arc::clone(&console) as Arc<dyn LogSink>,
        ));
        let sink = Arc::clone(&tee) as Arc<dyn LogSink>;
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = code_runner(&work, &code_site(body))
            .with_naming_clock(fixed_clock())
            .with_sink(Arc::clone(&sink))
            .with_narration(Some(narration(
                &sink,
                "[site] ",
                afkd_engine::narrate::Level::Every,
            )))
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

    /// The `trace.jsonl` lines that say why a step failed, and those that open a `lifecycle`
    /// node: a fault is the first, on the node it arose in or the run's own (`"id":null`),
    /// and never the second.
    fn failed_events(trace: &str) -> (Vec<&str>, Vec<&str>) {
        let failed = trace
            .lines()
            .filter(|l| l.starts_with("{\"ev\":\"failed\""))
            .collect();
        let lifecycle = trace
            .lines()
            .filter(|l| l.contains("\"kind\":\"lifecycle\""))
            .collect();
        (failed, lifecycle)
    }

    #[test]
    fn a_run_its_trigger_parks_is_recorded_and_returned_parked() {
        // A body that `fail`s, run with a trigger that parks it: the `ended` record says
        // `parked` and the facts come back parked, the verdict taken once and given the run's
        // own facts. Run with no verdict to take (`run_once_facts`, or the `init`/`cleanup`
        // entry `run_body`), the same body ends `failed` and nothing is asked.
        let body = code_site("$ echo before\nfail(\"parked: waiting for an answer\")");
        let ended_line = |work: &TempDir| {
            let trace = std::fs::read_to_string(
                work.path()
                    .join(format!("scratch/{FIXED_NAME}"))
                    .join(TRACE_FILE),
            )
            .expect("the run wrote its trace");
            trace.lines().last().unwrap_or_default().to_owned()
        };
        let rig = |work: &TempDir| {
            let trace_sink = Arc::new(JsonlTraceSink::new());
            let runner = code_runner(work, &body)
                .with_naming_clock(fixed_clock())
                .with_trace_sink(Some(Arc::clone(&trace_sink)));
            let handle = afkd_engine::trace::TraceHandle::new(
                Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
                "site",
                fixed_clock(),
            );
            (runner, handle)
        };

        let work = TempDir::new().unwrap();
        let (runner, handle) = rig(&work);
        let asked = std::cell::RefCell::new(Vec::new());
        let facts = runner.run_once_settled(&base_in(&work).with_trace(handle), &|facts| {
            asked.borrow_mut().push(facts.outcome.clone());
            true
        });
        assert!(facts.parked);
        assert_eq!(facts.verdict(), afkd_engine::step::RunVerdict::Parked);
        assert!(matches!(facts.outcome, Signal::Fault(_)), "the fault stays");
        assert_eq!(
            asked.borrow().as_slice(),
            std::slice::from_ref(&facts.outcome),
            "asked once, of the run's facts"
        );
        assert!(
            ended_line(&work).starts_with("{\"ev\":\"ended\",\"outcome\":\"parked\","),
            "{}",
            ended_line(&work)
        );

        let work = TempDir::new().unwrap();
        let (runner, handle) = rig(&work);
        let facts = runner.run_once_settled(&base_in(&work).with_trace(handle), &|_| false);
        assert!(!facts.parked);
        assert!(ended_line(&work).starts_with("{\"ev\":\"ended\",\"outcome\":\"failed\","));

        let work = TempDir::new().unwrap();
        let (runner, handle) = rig(&work);
        let facts = runner.run_once_facts(&base_in(&work).with_trace(handle));
        assert!(!facts.parked);
        assert!(ended_line(&work).starts_with("{\"ev\":\"ended\",\"outcome\":\"failed\","));

        // `run_body` takes no verdict, so no hook can be called through it.
        let work = TempDir::new().unwrap();
        let (runner, handle) = rig(&work);
        let config = code_config(&body);
        let site = config.services.iter().find(|s| s.name == "site").unwrap();
        let signal = runner.run_body(
            &base_in(&work).with_trace(handle),
            &Body::new(site.on_trigger.clone()),
        );
        assert!(matches!(signal, Signal::Fault(_)));
        assert!(ended_line(&work).starts_with("{\"ev\":\"ended\",\"outcome\":\"failed\","));
    }

    #[test]
    fn a_runs_disk_record_matches_how_it_ended() {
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
        let cases: [Case<'_>; 4] = [
            // Plain: a run that steps, then `fail`s, records the fault beside the step that went
            // well, and says why on the console and in `run.log`.
            (
                "$ echo before\nfail(\"boom — 失敗 ✗\")",
                Some("daemon.afk:6: boom — 失敗 ✗"),
                Some(("failed", "\"label\":\"echo before\"", None)),
                &[],
            ),
            (
                "x := \"部署\"\nif x == \"\" {\n  $ echo never\n}",
                None,
                None,
                &[],
            ),
            // Nested: a run that faults before its first step still leaves the trace that makes it
            // a run, its fault the run's own `failed` record.
            (
                "x := \"a\"\nif x != \"\" {\n  fail(\"boom in if\")\n}\n$ echo not reached",
                Some(": boom in if"),
                Some((
                    "failed",
                    "\"ev\":\"failed\",\"id\":null",
                    Some("not reached"),
                )),
                &[],
            ),
            // A clean run's trace sits beside its `run.log`, which the tee stamps.
            (
                "$ echo ok 日本",
                None,
                Some(("ok", "\"kind\":\"cmd\"", None)),
                &[
                    "[site] on_run",
                    "[site]   $ echo ok 日本",
                    "260626 17:42:09",
                ],
            ),
        ];
        for (body, fault, traced, logged) in cases {
            let (signal, trace, log, console) = code_recorded(body);
            match fault {
                Some(suffix) => {
                    let Signal::Fault(reason) = &signal else {
                        panic!("{body}: the run did not fault: {signal:?}");
                    };
                    assert!(reason.ends_with(suffix), "{reason}");
                    let trace = trace.as_deref().expect("a faulted run leaves a trace");
                    let (failed, lifecycle) = failed_events(trace);
                    assert_eq!((failed.len(), lifecycle.len()), (1, 0), "{trace}");
                    let message = suffix.rsplit(": ").next().unwrap();
                    assert!(failed[0].contains(message), "{trace}");
                    // The run's own line, the run's reason one level under it.
                    let line = format!("[site]   ✗ on_run failed: {reason}");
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
                    // The run's root line is its slot's key.
                    assert_eq!(
                        lines[0], "{\"ev\":\"began\",\"root\":\"on_run\"}",
                        "{trace}"
                    );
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

    /// The first line of a `trace.jsonl`: the run's beginning, with the root line its tree
    /// reads as.
    fn began_line(trace: &Path) -> String {
        let text = std::fs::read_to_string(trace).expect("the run wrote its trace");
        text.lines().next().unwrap_or_default().to_owned()
    }

    #[test]
    fn a_runs_root_line_is_its_codes_name_and_the_claim_it_runs_for() {
        // A script's run is rooted at `main`; a service's slot at its key, with the unit the
        // run claimed in parentheses when it claimed one, as a plugin trigger's run does.
        let script = TempDir::new().unwrap();
        let config = code_config("main :: proc() {\n  $ echo 日本\n}\n");
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            script.path(),
            ServiceDef {
                on_trigger: Body::new(config.main.clone()),
                workflows: config.workflows.clone(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("script"),
        )
        .with_naming_clock(fixed_clock())
        .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "script",
            fixed_clock(),
        );
        assert_eq!(
            runner.run_once(&base_in(&script).with_trace(handle)),
            Signal::Proceed
        );
        let run_dir = script.path().join(format!("scratch/{FIXED_NAME}"));
        assert_eq!(
            began_line(&run_dir.join(TRACE_FILE)),
            "{\"ev\":\"began\",\"root\":\"main\"}"
        );

        // A claimed run: its trigger prepared its dir and armed its trace file.
        let dir = TempDir::new().unwrap();
        let config = code_config(&code_site("$ echo claimed"));
        let site = config.services.iter().find(|s| s.name == "site").unwrap();
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            dir.path(),
            ServiceDef {
                on_trigger: Body::new(site.on_trigger.clone()),
                workflows: config.workflows.clone(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::CallerPrepared,
            LinePrefix::plain("site"),
        )
        .with_trace_sink(Some(Arc::clone(&trace_sink)));
        let vendor = dir.path().join("260722-141802-card-IZBI0GeQ-1");
        std::fs::create_dir_all(&vendor).unwrap();
        let file = vendor.join(TRACE_FILE);
        let target = file.clone();
        trace_sink.install(Box::new(move || {
            std::fs::File::create(&target)
                .ok()
                .map(|f| Box::new(f) as Box<dyn Write + Send>)
        }));
        let handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "site",
            fixed_clock(),
        );
        let mut ctx = RunContext::new(dir.path(), &vendor, RunToken::new("card-IZBI0GeQ-1"))
            .with_trace(handle);
        ctx.claim = Some("ENG-2011 — 日本".to_owned());
        assert_eq!(runner.run_once(&ctx), Signal::Proceed);
        trace_sink.clear();
        assert_eq!(
            began_line(&file),
            "{\"ev\":\"began\",\"root\":\"on_run(ENG-2011 — 日本)\"}"
        );
    }

    /// A [`PluginCalls`] whose every call panics, as a bug in afkd's own code under a run
    /// would, after checking the run is interpreted inside a recovery scope.
    struct PanickingCalls;
    impl PluginCalls for PanickingCalls {
        fn call(
            &self,
            _install: &str,
            _action: &str,
            _args: Vec<(Option<String>, afkd_lang::Value)>,
            _ctx: &RunContext,
        ) -> Result<afkd_engine::action::ActionEnd, String> {
            assert!(
                afkd_engine::recover::recovering(),
                "the run is interpreted inside a RecoveryScope"
            );
            let empty: Vec<u8> = Vec::new();
            let _ = empty[std::hint::black_box(0)];
            unreachable!("indexing an empty Vec panics")
        }

        fn enter(
            &self,
            _install: &str,
            _withable: &str,
            _args: Vec<(Option<String>, afkd_lang::Value)>,
            _ctx: &RunContext,
        ) -> Result<Box<dyn afkd_engine::action::PluginScope>, String> {
            unreachable!("the body enters no plugin scope")
        }
    }

    #[test]
    fn a_panicking_run_is_reported_failed_with_its_trace_and_run_log() {
        // A panic under a run is an afkd bug, but the run is still a run: it is reported
        // `run_failed` with the panic as its reason, its dir is kept, its trace closes failed
        // and its `run.log` says why. Uncaught, the panic unwound past the run's bracket: no
        // `run_failed`, a dir with an empty `run.log` and no trace, a run `afk runs` could
        // not list.
        use afkd_engine::control::ControlHandle;
        use afkd_engine::log::LogSink;
        use afkd_engine::supervisor::ReportingRunner;
        use afkd_engine::testutil::{RecordingReporter, RecordingSink};

        let work = TempDir::new().unwrap();
        let console = RecordingSink::shared();
        let tee = Arc::new(RunFileTee::new(
            fixed_clock(),
            Arc::clone(&console) as Arc<dyn LogSink>,
        ));
        let sink = Arc::clone(&tee) as Arc<dyn LogSink>;
        let trace_sink = Arc::new(JsonlTraceSink::new());
        let plugin_call = afkd_lang::ir::Stmt {
            kind: afkd_lang::ir::StmtKind::Expr(afkd_lang::ir::Expr::Call {
                callee: afkd_lang::ir::Callee::Plugin {
                    install: "kanban".into(),
                    action: "move_to".into(),
                },
                args: Vec::new(),
            }),
            line: 1,
        };
        let runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            ChildProcessGroups::new(),
            work.path(),
            ServiceDef {
                on_trigger: code_body(vec![shell_stmt("echo before 日本"), plugin_call]),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("site"),
        )
        .with_naming_clock(fixed_clock())
        .with_sink(Arc::clone(&sink))
        .with_narration(Some(narration(
            &sink,
            "[site] ",
            afkd_engine::narrate::Level::Every,
        )))
        .with_run_log(Some(Arc::clone(&tee)))
        .with_trace_sink(Some(Arc::clone(&trace_sink)))
        .with_plugin_calls(Arc::new(PanickingCalls));
        let trace_handle = afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace_sink) as Arc<dyn afkd_engine::trace::TraceSink>,
            "site",
            fixed_clock(),
        );
        let reporter = RecordingReporter::shared();
        let reporting = ReportingRunner::new(
            Arc::new(runner),
            reporter.handle("site"),
            Arc::clone(&sink),
            ControlHandle::noop(),
            "site".into(),
            None,
            trace_handle,
            false,
        );

        let facts = reporting.run_once_facts(&base_in(&work));

        let reason = "panicked: index out of bounds: the len is 0 but the index is 0";
        assert_eq!(facts.outcome, Signal::Fault(reason.to_owned()));
        assert_eq!(facts.run_id.as_deref(), Some(FIXED_NAME));
        assert_eq!(
            reporter.snapshot(),
            [
                "run_started:site".to_owned(),
                format!("run_failed:site:{reason}")
            ]
        );
        let run_dir = work.path().join(format!("scratch/{FIXED_NAME}"));
        assert!(run_dir.is_dir(), "a faulted run's dir is kept");
        let trace = std::fs::read_to_string(run_dir.join(TRACE_FILE)).unwrap();
        let lines: Vec<&str> = trace.lines().collect();
        assert_eq!(lines[0], "{\"ev\":\"began\",\"root\":\"main\"}", "{trace}");
        assert!(
            lines[lines.len() - 1].starts_with("{\"ev\":\"ended\",\"outcome\":\"failed\","),
            "{trace}"
        );
        assert!(
            trace.contains("\"label\":\"echo before 日本\""),
            "the step before the panic stays recorded: {trace}"
        );
        // The panic is the run's own failure, once, and opens no node of its own.
        let (failed, lifecycle) = failed_events(&trace);
        assert_eq!(lifecycle.len(), 0, "{trace}");
        assert_eq!(failed.len(), 1, "one failure: {trace}");
        assert_eq!(
            failed[0],
            format!("{{\"ev\":\"failed\",\"id\":null,\"error\":\"{reason}\"}}"),
            "{trace}"
        );
        // The tree the run narrated, ending in the panic under the run's own line, on the
        // console and in `run.log` alike, the log's lines after their stamp.
        let told = [
            "[site] main",
            "[site]   $ echo before 日本",
            &format!("[site]   ✗ main failed: {reason}"),
        ];
        let log = std::fs::read_to_string(run_dir.join(RUN_LOG_FILE)).unwrap();
        let in_log: Vec<&str> = log
            .lines()
            .filter_map(|l| l.find("[site] ").map(|at| &l[at..]))
            .filter(|l| told.contains(l))
            .collect();
        assert_eq!(in_log, told, "run.log tells the run: {log}");
        let on_console: Vec<String> = console
            .trimmed()
            .into_iter()
            .filter(|l| told.contains(&l.as_str()))
            .collect();
        assert_eq!(on_console, told, "{:?}", console.trimmed());
        assert!(
            !afkd_engine::recover::recovering(),
            "the recovery scope ends with the run"
        );
    }

    /// `daemon.afk` declaring the lane `heavy` at `capacity`, whose service `site` widens
    /// it to 5 and resets it, failing on a reset error.
    fn resetting_site(capacity: usize) -> String {
        format!(
            "import \"afkd\"; import \"svc:manual\"\n\n\
             heavy :: queue {{ capacity {capacity} }}\n\n\
             site :: service(manual) {{\n  queue heavy\n\n  on_run proc(run: afkd.Run) {{\n    \
             _ = afkd.set_capacity(\"heavy\", 5)\n    \
             match afkd.reset_capacity(\"heavy\") {{\n      Ok() => {{ }}\n      \
             Err(e) => fail(e.message)\n    }}\n  }}\n}}\n"
        )
    }

    /// On a runner wired as the daemon wires one, a supervisor on its control handle,
    /// `afkd.reset_capacity` finds the declared lane on both entries — a run and an
    /// `init`/`cleanup` body — and restores the capacity the registry last applied, so a
    /// reload's new capacity is the one a long-lived runner restores.
    #[test]
    fn reset_capacity_restores_the_declared_capacity_on_both_entries() {
        use afkd_engine::control::{control_channel, ControlHandle, Roster};
        use afkd_engine::testutil::{RecordingReporter, RecordingSink};

        let config = code_config(&resetting_site(2));
        let queues = QueueRegistry::new();
        let wired = |work: &TempDir, narrated: &Arc<RecordingSink>, trace: &Arc<_>| {
            let sink = Arc::clone(narrated) as Arc<dyn afkd_engine::log::LogSink>;
            site_runner(work, &config)
                .with_queues(Arc::clone(&queues))
                .with_naming_clock(fixed_clock())
                .with_narration(Some(narration(
                    &sink,
                    "[site] ",
                    afkd_engine::narrate::Level::Every,
                )))
                .with_trace_sink(Some(Arc::clone(trace)))
        };
        let based = |work: &TempDir, trace: &Arc<JsonlTraceSink>, rec: &Arc<RecordingReporter>| {
            let handle = afkd_engine::trace::TraceHandle::new(
                Arc::clone(trace) as Arc<dyn afkd_engine::trace::TraceSink>,
                "site",
                fixed_clock(),
            );
            let (sender, _supervisor) = control_channel();
            base_in(work)
                .with_trace(handle)
                .with_report(rec.handle("site"))
                .with_control(ControlHandle::new(sender, Roster::default()))
        };
        let lane_lines = |narrated: &RecordingSink| -> Vec<String> {
            narrated
                .trimmed()
                .into_iter()
                .filter(|l| l.contains("afkd."))
                .collect()
        };
        let requests = |rec: &RecordingReporter| -> Vec<String> {
            rec.snapshot()
                .into_iter()
                .filter(|e| e.starts_with("queue_capacity_requested:"))
                .collect()
        };
        // The tree names each call; what it set the lane to is the node's detail, and the
        // reporter's request.
        let widened_then_reset = || {
            vec![
                "[site]   afkd.set_capacity(\"heavy\", 5)".to_owned(),
                "[site]   afkd.reset_capacity(\"heavy\")".to_owned(),
            ]
        };

        // The run entry. The boot apply lands after the build, as `build_first` orders it.
        let work = TempDir::new().unwrap();
        let narrated = RecordingSink::shared();
        let trace = Arc::new(JsonlTraceSink::new());
        let rec = RecordingReporter::shared();
        let runner = wired(&work, &narrated, &trace);
        queues.apply_capacity(&config.queues);
        assert_eq!(
            runner.run_once(&based(&work, &trace, &rec)),
            Signal::Proceed
        );
        assert_eq!(lane_lines(&narrated), widened_then_reset());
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
            .collect();
        assert_eq!(lanes.len(), 2, "{written}");
        assert!(
            lanes[0].contains("\"label\":\"afkd.set_capacity(\\\"heavy\\\", 5)\""),
            "{written}"
        );
        assert!(
            lanes[1].contains("\"label\":\"afkd.reset_capacity(\\\"heavy\\\")\""),
            "{written}"
        );
        assert!(lanes[1].contains("\"detail\":\"capacity 2\""), "{written}");

        // The `init`/`cleanup` entry runs the same code through its own interpreter.
        let site = config.services.iter().find(|s| s.name == "site").unwrap();
        let body = Body::new(site.on_trigger.clone());
        let work = TempDir::new().unwrap();
        let narrated = RecordingSink::shared();
        let rec = RecordingReporter::shared();
        let runner = wired(&work, &narrated, &trace);
        assert_eq!(
            runner.run_body(&based(&work, &trace, &rec), &body),
            Signal::Proceed
        );
        assert_eq!(lane_lines(&narrated), widened_then_reset());
        assert_eq!(
            requests(&rec).last().map(String::as_str),
            Some("queue_capacity_requested:site:heavy:2")
        );

        // A reload that only edits the capacity keeps this runner; its next run restores the
        // reload's capacity, not the one it was built under.
        queues.apply_capacity(&code_config(&resetting_site(3)).queues);
        let requested_before = requests(&rec).len();
        assert_eq!(
            runner.run_once(&based(&work, &trace, &rec)),
            Signal::Proceed
        );
        assert_eq!(
            requests(&rec)[requested_before..],
            [
                "queue_capacity_requested:site:heavy:5",
                "queue_capacity_requested:site:heavy:3",
            ]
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
        let runner = code_runner(&work, &code_site(body));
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
    /// `daemon.afk` declaring the lane `heavy`, one place wide, and service `site`, on that
    /// lane when `on_lane`, whose run takes it for one block between two marker files.
    fn lane_site(on_lane: bool) -> String {
        let queue = if on_lane { "  queue heavy\n\n" } else { "" };
        format!(
            "import \"afkd\"; import \"svc:manual\"\n\n\
             heavy :: queue\n\n\
             site :: service(manual) {{\n{queue}  on_run proc(run: afkd.Run) {{\n    \
             $ touch before\n    \
             with queue(heavy) {{\n      $ touch 'inside — 重い'\n    }}\n  }}\n}}\n"
        )
    }

    /// Holds `lane` on a thread of its own until `release` flips or a bound runs out, so a
    /// regression reds rather than hangs.
    fn hold_elsewhere<'s>(
        scope: &'s std::thread::Scope<'s, '_>,
        lane: &'s afkd_engine::queue::QueueSlot,
        release: &'s std::sync::atomic::AtomicBool,
    ) {
        scope.spawn(move || {
            let _held = lane.hold();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !release.load(std::sync::atomic::Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        while lane.held() == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits up to five seconds for `cond`, winding `stop` down if it never holds, so a run
    /// parked on a lane ends and the test's assertions say what went wrong.
    fn settle_or_wind_down(stop: &afkd_engine::sync::StopToken, cond: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            if std::time::Instant::now() >= deadline {
                stop.wind_down();
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A run holds its service's own lane, so a `with queue` on it inside `on_run` takes no
    /// second place: on a lane of one held by the run's own guard, here another thread's, the
    /// block runs straight through. The same code as an `init`/`cleanup` body holds no lane,
    /// so there the block waits for its place like any other taker.
    #[test]
    fn a_run_holds_its_own_lane_and_its_lifecycle_bodies_do_not() {
        use afkd_engine::queue::Lane;
        use std::sync::atomic::{AtomicBool, Ordering};

        let config = code_config(&lane_site(true));
        let queues = QueueRegistry::new();
        queues.apply_capacity(&config.queues);
        let slot = queues.slot("heavy");
        let work = TempDir::new().unwrap();
        let runner = site_runner(&work, &config)
            .with_queues(Arc::clone(&queues))
            .with_lane(Some(Lane::new(
                Arc::clone(&slot),
                "site",
                Place::new(QueuePriority::High, NonZeroU32::MIN),
            )))
            .with_naming_clock(fixed_clock());
        let base = base_in(&work);
        let inside = work.path().join("inside — 重い");

        let release = AtomicBool::new(false);
        let ran = std::thread::scope(|scope| {
            hold_elsewhere(scope, &slot, &release);
            let run = scope.spawn(|| runner.run_once(&base));
            settle_or_wind_down(&base.stop, || run.is_finished());
            let signal = run.join().unwrap();
            release.store(true, Ordering::SeqCst);
            signal
        });
        assert_eq!(ran, Signal::Proceed, "the run waited on its own lane");
        assert!(inside.exists());
        std::fs::remove_file(&inside).unwrap();

        let site = config.services.iter().find(|s| s.name == "site").unwrap();
        let body = Body::new(site.on_trigger.clone());
        let release = AtomicBool::new(false);
        let lifecycle = std::thread::scope(|scope| {
            hold_elsewhere(scope, &slot, &release);
            let run = scope.spawn(|| runner.run_body(&base, &body));
            settle_or_wind_down(&base.stop, || slot.waiting() == 1);
            assert!(
                !inside.exists(),
                "the lifecycle body ran its block without a place"
            );
            release.store(true, Ordering::SeqCst);
            run.join().unwrap()
        });
        assert_eq!(lifecycle, Signal::Proceed);
        assert!(inside.exists());
        assert_eq!((slot.held(), slot.waiting()), (0, 0));
    }

    /// The wait for a block's place is part of the run: the run's own end record, which
    /// `afk runs` reads its time from, spans it, and the trace holds the wait as a
    /// `queue_wait` node closed ok beside the block's `queue` node.
    #[test]
    fn the_lane_wait_is_inside_the_runs_span() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let config = code_config(&lane_site(false));
        let queues = QueueRegistry::new();
        queues.apply_capacity(&config.queues);
        let slot = queues.slot("heavy");
        let work = TempDir::new().unwrap();
        let trace = Arc::new(JsonlTraceSink::new());
        let runner = site_runner(&work, &config)
            .with_queues(Arc::clone(&queues))
            .with_naming_clock(fixed_clock())
            .with_trace_sink(Some(Arc::clone(&trace)));
        let base = base_in(&work).with_trace(afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace) as Arc<dyn afkd_engine::trace::TraceSink>,
            "site",
            fixed_clock(),
        ));

        let release = AtomicBool::new(false);
        let signal = std::thread::scope(|scope| {
            hold_elsewhere(scope, &slot, &release);
            let run = scope.spawn(|| runner.run_once(&base));
            settle_or_wind_down(&base.stop, || slot.waiting() == 1);
            std::thread::sleep(Duration::from_millis(200));
            release.store(true, Ordering::SeqCst);
            run.join().unwrap()
        });
        assert_eq!(signal, Signal::Proceed);
        let written = std::fs::read_to_string(
            work.path()
                .join(format!("scratch/{FIXED_NAME}/{TRACE_FILE}")),
        )
        .unwrap();
        let ended = written
            .lines()
            .find_map(|l| l.strip_prefix("{\"ev\":\"ended\",\"outcome\":\"ok\",\"elapsed_ms\":"))
            .unwrap_or_else(|| panic!("no ok end record: {written}"));
        let elapsed_ms: u64 = ended.trim_end_matches('}').parse().unwrap();
        assert!(
            elapsed_ms >= 200,
            "the run's span left the wait out: {written}"
        );
        for kind in ["\"kind\":\"queue_wait\"", "\"kind\":\"queue\""] {
            assert!(
                written
                    .lines()
                    .any(|l| l.contains(kind) && l.contains("\"label\":\"heavy\"")),
                "no {kind} node: {written}"
            );
        }
    }

    // ---- a jail's body in a process of its own -------------------------------------------

    /// A confiner that plans nothing: the jail child runs as the program the test names.
    struct Identity;

    impl afkd_sandbox::Confiner for Identity {
        fn confine(
            &self,
            _policy: &afkd_sandbox::ResolvedPolicy,
        ) -> Result<afkd_engine::sandbox::LaunchPlan, afkd_sandbox::ConfinementError> {
            Ok(afkd_engine::sandbox::LaunchPlan::identity())
        }
    }

    /// A runner of `body` confined in the jail `box`, whose jails run in processes: the program
    /// is `/bin/sh -c script`, since the test binary is no afkd, and an abandoned child has
    /// `grace`.
    fn jailed_runner(
        dir: &TempDir,
        groups: &Arc<ChildProcessGroups>,
        body: Body,
        script: &str,
        grace: Duration,
    ) -> ServiceRunner {
        jailed_runner_under(dir, groups, body, script, grace, SettingsTree::default())
    }

    /// [`jailed_runner`] with the jail `box` set by `settings`.
    fn jailed_runner_under(
        dir: &TempDir,
        groups: &Arc<ChildProcessGroups>,
        body: Body,
        script: &str,
        grace: Duration,
        settings: SettingsTree,
    ) -> ServiceRunner {
        let mut runner = ServiceRunner::new(
            Arc::new(RecordingWorker::new()),
            Arc::clone(groups),
            dir.path(),
            ServiceDef {
                on_trigger: body.confined(Some("box")),
                workflows: Vec::new(),
                agents: Vec::new(),
                env: Vec::new(),
            },
            ScratchPolicy::PerRunSubdir { manual: false },
            LinePrefix::plain("probe"),
        )
        .with_naming_clock(fixed_clock())
        .with_sandboxes(vec![(
            "box".to_owned(),
            SandboxPolicy::new(settings).named("box"),
        )])
        .with_process_jails(None);
        let jails = runner.process_jails.as_mut().expect("process jails are on");
        jails.program = Some((PathBuf::from("/bin/sh"), vec!["-c".into(), script.into()]));
        jails.grace = Some(grace);
        runner
    }

    /// A jail with no backend fails its whole block closed: nothing of the block runs, and the
    /// failure is the chokepoint's, as for any spawn that needs confinement.
    #[test]
    fn a_process_jail_with_no_backend_fails_its_whole_block_closed() {
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::new();
        let runner = jailed_runner(
            &dir,
            &groups,
            shell_body("touch ran"),
            "exit 0",
            Duration::from_secs(5),
        );
        let Signal::Fault(reason) = runner.run_once(&base_in(&dir)) else {
            panic!("a jail that cannot be confined must fail its block");
        };
        assert!(
            reason.contains(
                "the jail cannot be started: jail confinement required but no backend is \
                 installed"
            ),
            "{reason}"
        );
        assert!(!dir.path().join("ran").exists(), "its touch never ran");
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// The jail `box`'s settings with a 64M memory ceiling.
    fn memory_capped() -> SettingsTree {
        SettingsTree::from_entries(vec![afkd_lang::SettingsEntry {
            key: "memory".into(),
            line: 2,
            value: Some(afkd_lang::SettingsValue::Scalar("64M".into())),
            block: None,
        }])
    }

    /// The words the chokepoint refuses a spawn under a ceiling with on a host with no cgroups.
    const CEILING_REFUSAL: &str =
        "a jail here sets a memory ceiling, but afkd cannot make cgroups: \
         only the daemon gives each run a scope of its own; refusing to spawn uncapped";

    /// A jail with a memory ceiling on a chokepoint that cannot make cgroups starts no child,
    /// and its block runs in the daemon: its `$` line is refused by the chokepoint, as any spawn
    /// under the ceiling is, and nothing else of it reaches the machine.
    #[test]
    fn a_capped_process_jail_on_an_uncapped_host_starts_no_child_and_refuses_its_spawn() {
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        // A child would leave this behind, were one started.
        let runner = jailed_runner_under(
            &dir,
            &groups,
            shell_body("touch ran"),
            "touch child-started",
            Duration::from_secs(5),
            memory_capped(),
        );
        let Signal::Fault(reason) = runner.run_once(&base_in(&dir)) else {
            panic!("a jail that cannot be held to its ceiling must refuse its spawn");
        };
        assert!(reason.contains("could not launch /bin/sh"), "{reason}");
        assert!(reason.contains(CEILING_REFUSAL), "{reason}");
        assert!(!dir.path().join("ran").exists(), "its touch never ran");
        assert!(!dir.path().join("child-started").exists(), "no child ran");
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// The same jail refuses its first file call with the same words, and writes nothing.
    #[test]
    fn a_capped_process_jail_on_an_uncapped_host_refuses_its_first_file_call() {
        let arg = |text: &str| afkd_lang::ir::Arg {
            name: None,
            mutable: false,
            value: afkd_lang::ir::Expr::Value(afkd_lang::Value::Str(text.into())),
        };
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        let runner = jailed_runner_under(
            &dir,
            &groups,
            code_body(vec![call_stmt(
                "fs",
                "write_file",
                vec![arg("written"), arg("x")],
            )]),
            "touch child-started",
            Duration::from_secs(5),
            memory_capped(),
        )
        .with_naming_clock(fixed_clock());
        let trace = Arc::new(JsonlTraceSink::new());
        let runner = runner.with_trace_sink(Some(Arc::clone(&trace)));
        let base = base_in(&dir).with_trace(afkd_engine::trace::TraceHandle::new(
            Arc::clone(&trace) as Arc<dyn afkd_engine::trace::TraceSink>,
            "probe",
            fixed_clock(),
        ));
        runner.run_once(&base);
        let written = std::fs::read_to_string(
            dir.path()
                .join(format!("scratch/{FIXED_NAME}/{TRACE_FILE}")),
        )
        .unwrap();
        assert!(written.contains(CEILING_REFUSAL), "{written}");
        assert!(!dir.path().join("written").exists(), "nothing was written");
        assert!(!dir.path().join("child-started").exists(), "no child ran");
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// A child that ends without being done fails the scope with how its process ended, and the
    /// group it ran in is deregistered.
    #[test]
    fn a_child_that_ends_before_it_is_done_fails_the_scope_and_leaves_no_group() {
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        // It lives long enough to be sent its start, then ends with the start unread.
        let runner = jailed_runner(
            &dir,
            &groups,
            shell_body("touch ran"),
            "sleep 0.3",
            Duration::from_secs(5),
        );
        let Signal::Fault(reason) = runner.run_once(&base_in(&dir)) else {
            panic!("a child that never says done must fail its block");
        };
        assert!(
            reason.contains("the jail's process ended: exit status: 0"),
            "{reason}"
        );
        assert!(!dir.path().join("ran").exists());
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// The line a `bwrap` refused a namespace inside another writes, and that a child writes.
    const BWRAP_REFUSAL: &str = "bwrap: No permissions to create a new namespace";

    /// The reason the scope fails with when its jail's child is `/bin/sh -c script`, as the
    /// host of a jail inside a jail when `nested`, which has ended with no group left behind.
    fn fault_of_a_child_that_says(script: &str, nested: bool) -> String {
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        let mut runner = jailed_runner(
            &dir,
            &groups,
            shell_body("touch ran"),
            script,
            Duration::from_secs(5),
        );
        runner
            .process_jails
            .as_mut()
            .expect("process jails are on")
            .nested = nested;
        let Signal::Fault(reason) = runner.run_once(&base_in(&dir)) else {
            panic!("a child that never says done must fail its block");
        };
        assert!(!dir.path().join("ran").exists());
        assert_eq!(groups.tracked_groups(), 0);
        reason
    }

    /// A child of a jail inside a jail that ends with bwrap's refusal of a namespace fails the
    /// scope saying the host refuses it, then bwrap's line: when it ends at once, so the Start
    /// frame may not be sent, and when it lives to be sent it. The same child of a jail that is
    /// not nested gives its status, with no explanation.
    #[test]
    fn a_child_that_bwrap_refused_a_namespace_is_explained_only_when_the_jail_is_nested() {
        let at_once = format!("echo '{BWRAP_REFUSAL}' >&2; exit 1");
        let later = format!("sleep 0.3; {at_once}");
        let explained = format!("{NESTING_REFUSED}: {BWRAP_REFUSAL}");
        let status = "the jail's process ended: exit status: 1";
        for (script, nested, expected) in [
            (&at_once, true, explained.as_str()),
            (&later, true, explained.as_str()),
            (&at_once, false, status),
        ] {
            let reason = fault_of_a_child_that_says(script, nested);
            assert!(reason.contains(expected), "{script}: {reason}");
            assert_eq!(
                reason.contains(NESTING_REFUSED),
                nested,
                "{script}: {reason}"
            );
        }
    }

    /// Runs the jail whose child is `/bin/sh -c script`, and `after` the child's group is
    /// tracked: the reason the scope fails with, and how long the run took.
    fn failed_after(
        dir: &TempDir,
        groups: &Arc<ChildProcessGroups>,
        script: &str,
        after: impl FnOnce(&Arc<ChildProcessGroups>) + Send,
    ) -> (String, Duration) {
        let runner = jailed_runner(
            dir,
            groups,
            shell_body("touch ran"),
            script,
            Duration::from_secs(5),
        );
        let base = base_in(dir);
        let started = std::time::Instant::now();
        let signal = std::thread::scope(|scope| {
            let run = scope.spawn(|| runner.run_once(&base));
            // Bounded, so a regression reds instead of hanging.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while groups.tracked_groups() == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            // The shell has had time to start its `sleep`.
            std::thread::sleep(Duration::from_millis(200));
            after(groups);
            run.join().unwrap()
        });
        let Signal::Fault(reason) = signal else {
            panic!("a child that never says done must fail its block: {signal:?}");
        };
        (reason, started.elapsed())
    }

    /// A forced shutdown SIGKILLs the child's group at once, and the scope fails with the
    /// signal that ended it, leaving no group.
    #[test]
    fn a_child_killed_by_kill_all_fails_the_scope_with_the_signal_and_leaves_no_group() {
        use afkd_engine::process::ProcessGroups;

        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        let (reason, took) = failed_after(&dir, &groups, "sleep 60", |groups| groups.kill_all());
        assert!(
            reason.contains("the jail's process ended: signal: 9 (SIGKILL)"),
            "{reason}"
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(!dir.path().join("ran").exists());
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// A child that closes its channel and keeps running is killed after the exit grace, so the
    /// serve never hangs on it.
    #[test]
    fn a_child_that_closes_its_channel_and_keeps_running_is_killed_after_a_short_grace() {
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        let (reason, took) = failed_after(
            &dir,
            &groups,
            // The start is sent before the channel is closed: a closed one cannot be sent it.
            // Bash, since a plain sh may not close a descriptor numbered over 9.
            r#"exec bash -c 'sleep 0.3; eval "exec $AFKD_JAIL_CHANNEL>&-"; exec sleep 60'"#,
            |_| {},
        );
        assert!(
            reason.contains("the jail's process ended: signal: 9 (SIGKILL)"),
            "{reason}"
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// A child that does not end when its scope is cancelled is killed once the grace is up, and
    /// the run fails with its group gone.
    #[test]
    fn a_child_that_outlives_a_cancelled_scope_is_killed_after_the_grace() {
        let dir = TempDir::new().unwrap();
        let groups = ChildProcessGroups::with_confiner(Box::new(Identity));
        let runner = jailed_runner(
            &dir,
            &groups,
            shell_body("touch ran"),
            "sleep 60",
            Duration::from_millis(200),
        );
        let base = base_in(&dir);
        let started = std::time::Instant::now();
        let signal = std::thread::scope(|scope| {
            let run = scope.spawn(|| runner.run_once(&base));
            // Cancel once the child is there to be abandoned, bounded so a regression reds.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while groups.tracked_groups() == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            base.stop.stop();
            run.join().unwrap()
        });
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the child was waited out: {:?}",
            started.elapsed()
        );
        assert!(matches!(signal, Signal::Fault(_)), "{signal:?}");
        assert!(!dir.path().join("ran").exists());
        assert_eq!(groups.tracked_groups(), 0, "the child's group is gone");
    }
}
