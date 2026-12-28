//! The run context threaded through a run, plus path resolution. Pure value transforms
//! with no I/O; it carries the opaque [`ReportHandle`] out and [`ControlHandle`] in,
//! both no-ops by default.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// The environment variable naming the per-run scratch directory, exported to every
/// child a step spawns; re-exported from its one home in `afkd-lang`.
pub use afkd_lang::ENV_SCRATCH_DIR;

use afkd_lang::Value;

use crate::action::{ActionHandle, PostRun};
use crate::control::ControlHandle;
use crate::eval::UsageSum;
use crate::inbox::Inbox;
use crate::log::{stdio_sink, CapturedOutput, LogSink, LogStream, MaskedSink};
use crate::payload::Payload;
use crate::queue::HeldPlace;
use crate::report::ReportHandle;
use crate::sandbox::{SandboxPolicy, SandboxStack};
use crate::secret::Mask;
use crate::step::RunFacts;
use crate::sync::StopToken;
use crate::trace::TraceHandle;
use crate::worktree::{BackingStore, Worktree};

/// A unique token naming one run, or one `parallel` branch of it (`<run>+<n>`): the
/// per-run worktree branch, the key its process groups are registered under, and its
/// identity in logs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunToken(String);

impl RunToken {
    /// Builds a token from `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The token as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The token of this run's (or branch's) `n`th `parallel` branch: `run1+3`, and
    /// `run1+3+5` for a branch nested inside it (reference §4.11).
    #[must_use]
    pub fn branch(&self, n: usize) -> Self {
        Self(format!("{}+{n}", self.0))
    }

    /// Whether `token` is `owner` or a branch token derived from it at any depth, so
    /// a kill aimed at a run also reaches every `parallel` branch it runs. `run1`
    /// covers `run1+2` and `run1+2+1`, never `run10`.
    #[must_use]
    pub fn covers(owner: &str, token: &str) -> bool {
        token
            .strip_prefix(owner)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('+'))
    }
}

impl std::fmt::Display for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A place a run holds on a lane, as its context carries it.
#[derive(Debug, Clone)]
pub struct HeldLane {
    /// The place, which an `unqueue` block gives back and takes again.
    pub place: HeldPlace,
    /// Whether the place came in through a `parallel` branch: the other branches run on it
    /// too, so none may give it back.
    pub shared: bool,
}

/// The context every step threads through: where it runs, the per-run scratch directory,
/// the run's token, its seams and its environment. `Debug` is hand-written because the
/// `log` sink is not `Debug`, and because an environment value may carry a credential.
#[derive(Clone)]
pub struct RunContext {
    /// The directory steps run in (switched to the copy inside a worktree body).
    pub working_dir: PathBuf,
    /// The per-run scratch directory (outside any worktree copy).
    pub scratch_dir: PathBuf,
    /// The token uniquely naming this run.
    pub run_token: RunToken,
    /// Environment values merged on top of a child's environment, winning a name clash.
    pub extra_env: BTreeMap<String, String>,
    /// The confinement stack applied to spawns this run makes; empty means unsandboxed.
    pub sandbox: SandboxStack,
    /// The run stands in the built-in jail `unconfined`, so an agent may run with an empty
    /// `sandbox` stack.
    pub unconfined: bool,
    /// The backing store a confined spawn inside a worktree body must reach to persist its
    /// work, granted read-write with the adapter's read-only carve-outs; empty elsewhere.
    /// Carried blindly: the engine names no VCS path.
    pub backing_store: BackingStore,
    /// The run's cooperative [`StopToken`], never absent. A drain or a service stop only
    /// winds it down, so the run carries on while its waits return early; an abandon cancels
    /// it, so the evaluator ends the run at its next statement.
    pub stop: StopToken,
    /// The run's observer handle, a no-op unless the supervisor stamps the service's own.
    pub report: ReportHandle,
    /// The run's write-side control handle, detached unless the supervisor stamps its own on
    /// both the headless and interactive paths.
    pub control: ControlHandle,
    /// The name of the service this run belongs to, so a step can resolve `self`; `None`
    /// outside a supervised service.
    pub service: Option<String>,
    /// The configuration the service's name is declared under
    /// (`afkd_lang::Service::configuration`), `None` for a daemon running its own files. Data,
    /// not parsed out of `service`: a package path holds `/` too, so
    /// `harbor/webapp.build_service` names no configuration.
    pub configuration: Option<String>,
    /// The run's log sink for per-step diagnostics, the console by default, so an
    /// interactive front-end can keep them off its alternate screen.
    pub log: Arc<dyn LogSink>,
    /// Where a send's child stdout/stderr is streamed, with the service prefix; `None`
    /// headless, where the worker just drains its pipes.
    pub captured_output: Option<CapturedOutput>,
    /// The run's trace observer handle, a no-op unless the supervisor stamps the service's
    /// own.
    pub trace: TraceHandle,
    /// The current trace node's id, the parent for anything the next step opens; `None` at
    /// a run's root.
    pub trace_node: Option<u64>,
    /// The run's inbox: messages arriving while the agent runs, for a provider to deliver
    /// into the live conversation. Detached unless a trigger watching its unit stamps it.
    pub inbox: Inbox,
    /// The stable claim (ADR-0067): the handle of the unit this run claimed, the same across
    /// every run of it and deliberately not the run token. `None` where no unit is claimed,
    /// never empty. A session planner resolves an `@{run:thread}` key against it.
    pub claim: Option<String>,
    /// The running trigger child its own plugin's actions go to; a no-op that serves no
    /// plugin by default.
    pub actions: ActionHandle,
    /// The deciding attempt's facts a post-run hook's `outcome` is made of.
    pub post_run: Option<PostRun>,
    /// What the trigger passes its run slots after `run`: an `fswatch`'s changes, a
    /// `webhook`'s request, a tracker's claimed item.
    pub payload: Option<Payload>,
    /// The values a plugin trigger's unit hands every slot of its kind, between the run and
    /// the item, in the order the kind's slots name them (reference §11.9).
    pub slot_values: Vec<Value>,
    /// The secrets this run shows as `***`: every value a plugin struct's `secret` field held
    /// that the run has met. Clones share it, so one registered anywhere in the run is masked
    /// everywhere from then on.
    pub mask: Mask,
    /// The places this run holds on lanes: its service's own place while it runs `on_run`,
    /// and every enclosing `with queue(…)` block's. A block on one of them takes no second
    /// place; a `parallel` branch's context holds them too, marked shared.
    pub lanes_held: Vec<HeldLane>,
    /// The files this run holds an `fs.lock` on, each as its path resolved, through every
    /// enclosing `with fs.lock(…)` block. A block on one of them takes no second lock; a
    /// `parallel` branch's context is a clone, so it holds them too.
    pub locks_held: Vec<PathBuf>,
    /// The worktrees this run has open, through every enclosing `with git.worktree(…)` block,
    /// innermost last. A `parallel` branch's context is a clone, so it holds them too, and
    /// cuts its own under its own token.
    pub worktrees_held: Vec<Worktree>,
    /// The proc calls open on the run's path to the code this context runs, that code's own
    /// call included: 0 in a slot's or `main`'s own code. A `parallel` branch's context and a
    /// tool call's are its caller's, so a branch or a tool counts on from its caller.
    pub(crate) calls: usize,
    /// The usage sums of the evaluator nodes open around the code this context runs,
    /// innermost last, which every send adds its usage to. A `parallel` branch's context and
    /// a tool call's hold their caller's.
    pub(crate) usage_sums: Vec<UsageSum>,
    /// The run-wide source of `parallel` branch and run-scoped session numbers, shared by
    /// every clone, so no two branches in one run share a token and no two sessions a key.
    /// A jail's context reaches the one of the run that started it through the channel.
    pub(crate) counts: Arc<dyn RunCounts>,
}

/// The run-wide counters a context numbers its `parallel` branches and run-scoped sessions
/// by: local atomics in the daemon, a channel proxy in a jail.
pub(crate) trait RunCounts: Send + Sync + std::fmt::Debug {
    /// The number of the run's next `parallel` branch, from 1.
    fn next_branch(&self) -> usize;
    /// The number of the run's next run-scoped session, from 1.
    fn next_session(&self) -> usize;
    /// How many branches the run has numbered so far.
    fn branches(&self) -> usize;
    /// How many sessions the run has numbered so far.
    fn sessions(&self) -> usize;
}

/// The counters of a run that holds them itself.
#[derive(Debug, Default)]
pub(crate) struct LocalCounts {
    branches: AtomicUsize,
    sessions: AtomicUsize,
}

impl RunCounts for LocalCounts {
    fn next_branch(&self) -> usize {
        self.branches.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn next_session(&self) -> usize {
        self.sessions.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn branches(&self) -> usize {
        self.branches.load(Ordering::Relaxed)
    }

    fn sessions(&self) -> usize {
        self.sessions.load(Ordering::Relaxed)
    }
}

impl std::fmt::Debug for RunContext {
    /// Prints every field plus a placeholder for the `log` sink, and `extra_env`'s names
    /// without their values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunContext")
            .field("working_dir", &self.working_dir)
            .field("scratch_dir", &self.scratch_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env.keys())
            .field("sandbox", &self.sandbox)
            .field("unconfined", &self.unconfined)
            .field("backing_store", &self.backing_store)
            .field("stop", &self.stop)
            .field("report", &self.report)
            .field("control", &self.control)
            .field("service", &self.service)
            .field("configuration", &self.configuration)
            .field("log", &"<log-sink>")
            .field("captured_output", &"<captured-output>")
            .field("trace", &self.trace)
            .field("trace_node", &self.trace_node)
            .field("inbox", &self.inbox)
            .field("claim", &self.claim)
            .field("actions", &self.actions)
            .field("post_run", &self.post_run)
            .field("payload", &self.payload)
            .field("slot_values", &self.slot_values.len())
            .field("mask", &self.mask)
            .field("lanes_held", &self.lanes_held)
            .field("locks_held", &self.locks_held)
            .field("worktrees_held", &self.worktrees_held)
            .field("calls", &self.calls)
            .field("usage_sums", &self.usage_sums)
            .field("counts", &self.counts)
            .finish()
    }
}

impl RunContext {
    /// Builds a context with no extra environment.
    pub fn new(
        working_dir: impl Into<PathBuf>,
        scratch_dir: impl Into<PathBuf>,
        run_token: RunToken,
    ) -> Self {
        Self {
            working_dir: working_dir.into(),
            scratch_dir: scratch_dir.into(),
            run_token,
            extra_env: BTreeMap::new(),
            sandbox: SandboxStack::default(),
            unconfined: false,
            backing_store: BackingStore::default(),
            stop: StopToken::new(),
            report: ReportHandle::noop(),
            control: ControlHandle::noop(),
            service: None,
            configuration: None,
            log: stdio_sink(),
            captured_output: None,
            trace: TraceHandle::noop(),
            trace_node: None,
            inbox: Inbox::detached(),
            claim: None,
            actions: ActionHandle::noop(),
            post_run: None,
            payload: None,
            slot_values: Vec::new(),
            mask: Mask::default(),
            lanes_held: Vec::new(),
            locks_held: Vec::new(),
            worktrees_held: Vec::new(),
            calls: 0,
            usage_sums: Vec::new(),
            counts: Arc::new(LocalCounts::default()),
        }
    }

    /// The token for the next `parallel` branch of this run: [`RunToken::branch`] of
    /// this context's token, numbered by the run's shared counter.
    pub(crate) fn next_branch_token(&self) -> RunToken {
        self.run_token.branch(self.counts.next_branch())
    }

    /// The number of the run's next run-scoped session, from 1, drawn from the run's
    /// shared counter.
    pub(crate) fn next_session(&self) -> usize {
        self.counts.next_session()
    }

    /// A copy of this context running under `token`, a `parallel` branch's, so the
    /// branch's worktrees, commands and agents are keyed by it.
    pub(crate) fn with_run_token(&self, token: RunToken) -> Self {
        Self {
            run_token: token,
            ..self.clone()
        }
    }

    /// A copy of this context whose log, captured output and trace show every secret its
    /// [`mask`](Self::mask) holds as `***`, those it learns later included (reference §13.3).
    #[must_use]
    pub fn masked(&self) -> Self {
        let mut masked = self.clone();
        masked.log = MaskedSink::over(&self.log, &self.mask);
        if let Some(capture) = &mut masked.captured_output {
            capture.sink = MaskedSink::over(&capture.sink, &self.mask);
        }
        masked.trace = self.trace.masked(&self.mask);
        masked
    }

    /// Emits one best-effort diagnostic `msg`, newline appended, through the run's
    /// [`log`](Self::log) sink.
    pub fn log_diagnostic(&self, msg: &str) {
        self.log
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
    }

    /// A copy of this context carrying `report` as the run's observer handle.
    #[must_use]
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// A copy of this context carrying `trace` as the run's trace observer handle.
    #[must_use]
    pub fn with_trace(mut self, trace: TraceHandle) -> Self {
        self.trace = trace;
        self
    }

    /// A copy of this context carrying `inbox` as the run's mid-run message source.
    #[must_use]
    pub fn with_inbox(mut self, inbox: Inbox) -> Self {
        self.inbox = inbox;
        self
    }

    /// A copy of this context carrying the facts a post-run hook's `outcome` is made of.
    #[must_use]
    pub fn with_post_run(mut self, post_run: PostRun) -> Self {
        self.post_run = Some(post_run);
        self
    }

    /// The context a finished run's `on_fail` runs in: this one with the run's payload and
    /// slot values cleared, so the hook is passed the run and its outcome alone, `facts`'
    /// fault and duration as that outcome, and a live stop that only a force quit cuts short.
    #[must_use]
    pub fn after_fault(mut self, facts: &RunFacts) -> Self {
        self.payload = None;
        self.slot_values.clear();
        self.post_run = Some(facts.post_run(false));
        self.with_live_stop()
    }

    /// A copy of this context carrying what the trigger passes its run slots.
    #[must_use]
    pub fn with_payload(mut self, payload: Payload) -> Self {
        self.payload = Some(payload);
        self
    }

    /// A copy of this context holding the place `place`, so a `with queue(…)` on its lane
    /// inside goes straight through.
    #[must_use]
    pub fn with_lane_held(&self, place: HeldPlace) -> Self {
        let mut lanes_held = self.lanes_held.clone();
        lanes_held.push(HeldLane {
            place,
            shared: false,
        });
        Self {
            lanes_held,
            ..self.clone()
        }
    }

    /// Whether this run already holds a place on the lane `lane`.
    #[must_use]
    pub fn holds_lane(&self, lane: &str) -> bool {
        self.lanes_held.iter().any(|held| held.place.name() == lane)
    }

    /// The innermost entry for the place this run holds on the lane `lane`, or `None`.
    #[must_use]
    pub fn held_place(&self, lane: &str) -> Option<&HeldLane> {
        self.lanes_held
            .iter()
            .rev()
            .find(|held| held.place.name() == lane)
    }

    /// A copy of this context inside an `unqueue` block on the lane `lane`: its innermost
    /// place on it is given back, so the run holds none there.
    #[must_use]
    pub fn without_lane(&self, lane: &str) -> Self {
        let mut lanes_held = self.lanes_held.clone();
        if let Some(at) = lanes_held
            .iter()
            .rposition(|held| held.place.name() == lane)
        {
            lanes_held.remove(at);
        }
        Self {
            lanes_held,
            ..self.clone()
        }
    }

    /// A copy of this context for a `parallel` branch: every place it inherits is marked
    /// shared, since the other branches run on it too.
    #[must_use]
    pub(crate) fn in_branch(&self) -> Self {
        let mut branch = self.clone();
        for held in &mut branch.lanes_held {
            held.shared = true;
        }
        branch
    }

    /// A copy of this context holding the `fs.lock` on the file `path`, so a
    /// `with fs.lock(…)` on it inside goes straight through.
    #[must_use]
    pub fn with_lock_held(&self, path: &Path) -> Self {
        let mut locks_held = self.locks_held.clone();
        locks_held.push(path.to_path_buf());
        Self {
            locks_held,
            ..self.clone()
        }
    }

    /// Whether this run already holds the `fs.lock` on the file `path`.
    #[must_use]
    pub fn holds_lock(&self, path: &Path) -> bool {
        self.locks_held.iter().any(|held| held == path)
    }

    /// A copy of this context holding the worktree `worktree` open, so a
    /// `with git.worktree(…)` inside is cut knowing it.
    #[must_use]
    pub fn with_worktree_held(&self, worktree: &Worktree) -> Self {
        let mut worktrees_held = self.worktrees_held.clone();
        worktrees_held.push(worktree.clone());
        Self {
            worktrees_held,
            ..self.clone()
        }
    }

    /// A copy of this context with `id` as the current trace node, the parent of every node
    /// opened inside the step's body.
    #[must_use]
    pub fn with_node(&self, id: u64) -> Self {
        Self {
            trace_node: Some(id),
            ..self.clone()
        }
    }

    /// The context a proc call's body runs in: `id`, the call's node, as the current trace
    /// node, and one more call open on the run's path.
    #[must_use]
    pub(crate) fn in_call(&self, id: u64) -> Self {
        Self {
            trace_node: Some(id),
            calls: self.calls + 1,
            ..self.clone()
        }
    }

    /// A copy of this context with `sum` open around the code it runs: every send under it
    /// adds its usage to `sum`, as to every sum already open.
    #[must_use]
    pub(crate) fn summing(&self, sum: &UsageSum) -> Self {
        let mut usage_sums = self.usage_sums.clone();
        usage_sums.push(sum.clone());
        Self {
            usage_sums,
            ..self.clone()
        }
    }

    /// A copy of this context carrying `control` as the run's write-side control handle.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn with_control(mut self, control: ControlHandle) -> Self {
        self.control = control;
        self
    }

    /// The configuration the run's service is declared under, `develop` for
    /// `develop/builder`; `None` outside a supervised service and for a service of no
    /// configuration.
    #[must_use]
    pub fn configuration(&self) -> Option<&str> {
        self.configuration.as_deref()
    }

    /// A copy of this context carrying `configuration` as the configuration its service is
    /// declared under.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn with_configuration(mut self, configuration: impl Into<String>) -> Self {
        self.configuration = Some(configuration.into());
        self
    }

    /// The name of the definition the run's code names `name`: the one its configuration
    /// declares ([`afkd_lang::qualified`]), so a run never reaches another configuration's,
    /// and `name` itself outside one.
    #[must_use]
    pub fn qualified(&self, name: &str) -> String {
        afkd_lang::qualified(self.configuration(), name)
    }

    /// A copy of this context carrying `service` as the name of the service it belongs to.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn with_service(mut self, service: impl Into<String>) -> Self {
        self.service = Some(service.into());
        self
    }

    /// A copy of this context carrying `stop` as the run's cooperative stop token.
    #[must_use]
    pub fn with_stop(mut self, stop: StopToken) -> Self {
        self.stop = stop;
        self
    }

    /// A copy of this context with a stop linked to nothing, for a tracker hook that must
    /// run to its end whatever stopped the run it brackets; only a force quit's `kill_all`
    /// cuts it short.
    #[must_use]
    pub fn with_live_stop(self) -> Self {
        self.with_stop(StopToken::new())
    }

    /// A copy of this context carrying `sandbox` as its confinement stack.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn with_sandbox(mut self, sandbox: SandboxStack) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// A copy of this context standing in the built-in jail `unconfined`: an agent may run
    /// in it with an empty `sandbox` stack.
    #[must_use]
    pub fn with_unconfined(&self) -> Self {
        Self {
            unconfined: true,
            ..self.clone()
        }
    }

    /// A copy of this context with `policy` pushed as the innermost attachment, so the
    /// effective policy at a spawn is the meet of every enclosing scope. Key-blind.
    pub(crate) fn with_pushed_sandbox(&self, policy: SandboxPolicy) -> Self {
        let mut sandbox = self.sandbox.clone();
        sandbox.0.push(policy);
        Self {
            sandbox,
            ..self.clone()
        }
    }

    /// A copy of this context carrying the backing store reachable to spawns in the current
    /// worktree body.
    #[must_use]
    pub fn with_backing_store(&self, backing_store: BackingStore) -> Self {
        Self {
            backing_store,
            ..self.clone()
        }
    }

    /// A copy of this context with `additions` merged on top of `extra_env`, the additions
    /// winning; leaving the scope restores the prior environment by dropping the copy.
    #[must_use]
    pub fn with_env(&self, additions: &BTreeMap<String, String>) -> Self {
        let mut extra_env = self.extra_env.clone();
        for (name, value) in additions {
            extra_env.insert(name.clone(), value.clone());
        }
        Self {
            extra_env,
            ..self.clone()
        }
    }

    /// The run context as a `key → value` map ([`afkd_lang::CONTEXT_KEYS`]), the one builder
    /// every late-bind surface derives from. Built from `scratch_dir` alone, not `extra_env`,
    /// so a user's `AFKD_SCRATCH_DIR` binding cannot move the sandbox boundary.
    #[must_use]
    pub fn run_context_map(&self) -> BTreeMap<String, String> {
        crate::run_ref::context_map(&self.scratch_dir)
    }

    /// Resolves a path literally: kept if absolute, else anchored to the working directory.
    pub(crate) fn resolve_path(&self, raw: &str) -> PathBuf {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            self.working_dir.join(path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn ctx() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// A new context is not unconfined; `with_unconfined` sets the flag and the builders
    /// that copy a context keep it.
    #[test]
    fn with_unconfined_sets_the_flag_and_the_other_builders_keep_it() {
        assert!(!ctx().unconfined);
        assert!(!format!("{:?}", ctx()).contains("unconfined: true"));
        let c = ctx().with_unconfined();
        assert!(c.unconfined);
        assert!(format!("{c:?}").contains("unconfined: true"));
        let pushed = c.with_pushed_sandbox(SandboxPolicy::new(afkd_lang::SettingsTree::default()));
        assert!(pushed.unconfined, "a pushed sandbox keeps the flag");
        assert!(c.with_run_token(RunToken::new("run2")).unconfined);
        assert!(c.in_branch().unconfined);
    }

    /// A relative path anchors to the working dir verbatim and an absolute one is kept.
    /// `.afkd` is afkd's runtime dir name, not a scratch shorthand, and a `$VAR` is never
    /// expanded (the run-time half of the "afkd expands nothing in `$`" policy, ADR-0057
    /// reverted: a future "expand `$` everywhere" pass MUST make this fail).
    #[test]
    fn resolve_path_anchors_relative_paths_verbatim() {
        let rows = [
            ("plan.md", "/work/plan.md"),
            (".afkd/note.txt", "/work/.afkd/note.txt"),
            ("$AFKD_SCRATCH_DIR/x", "/work/$AFKD_SCRATCH_DIR/x"),
            ("ünï 日本/notes.md", "/work/ünï 日本/notes.md"),
            (
                "/home/u/.config/afkd/afkd.conf",
                "/home/u/.config/afkd/afkd.conf",
            ),
            ("/etc/hosts", "/etc/hosts"),
        ];
        for (path, expected) in rows {
            assert_eq!(ctx().resolve_path(path), Path::new(expected), "{path}");
        }
    }

    #[test]
    fn with_live_stop_is_reached_by_neither_a_drain_nor_a_stop() {
        // A hook context swaps the run's (possibly already stopped) token for a
        // fresh one: a flip on the run's token, either level, never reaches it.
        let stop = StopToken::new();
        stop.wind_down();
        let c = ctx().with_stop(stop.clone()).with_live_stop();
        assert!(!c.stop.is_stopped());
        stop.stop();
        assert!(!c.stop.is_stopped());
        assert!(!c.stop.is_cancelled());
    }

    /// The stamped report, trace, current node, control handle and identity propagate
    /// through the `..self.clone()` builders (`with_stop`, `with_pushed_sandbox`) for
    /// free (ADR-0068 §3): a step deep inside an `in_sandbox` body still reports
    /// and emits against its service, parents its nodes onto the carried `trace_node`,
    /// reaches the supervisor and knows which service it is.
    #[test]
    fn every_stamped_handle_survives_the_other_builders() {
        use crate::control::{control_channel, ControlHandle, Roster, ServiceControl};
        use crate::testutil::RecordingReporter;
        use crate::trace::{NodeKind, TraceEvent, TraceHandle, TraceSink};
        use std::sync::{Arc, Mutex};
        struct Rec(Mutex<Vec<TraceEvent>>);
        impl TraceSink for Rec {
            fn emit(&self, ev: TraceEvent) {
                self.0.lock().unwrap().push(ev);
            }
        }
        let reporter = RecordingReporter::shared();
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        let (sender, rx) = control_channel();
        let c = ctx()
            .with_report(reporter.handle("svc"))
            .with_trace(TraceHandle::new(
                Arc::clone(&rec) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(crate::logclock::EpochLogClock),
            ))
            .with_node(7)
            .with_control(ControlHandle::new(sender, Roster::default()))
            .with_service("svc")
            .with_stop(StopToken::new())
            .with_pushed_sandbox(SandboxPolicy::new(afkd_lang::SettingsTree::default()));

        c.report.run_started();
        assert_eq!(reporter.snapshot(), vec!["run_started:svc".to_owned()]);
        assert_eq!(c.trace_node, Some(7), "the current node survives");
        let _ = c
            .trace
            .opened(c.trace_node, NodeKind::Cmd, "true".into(), String::new());
        assert!(matches!(
            &rec.0.lock().unwrap()[0],
            TraceEvent::Opened { node, .. } if node.parent == Some(7)
        ));
        assert_eq!(c.service.as_deref(), Some("svc"));
        c.control.send(ServiceControl::Restart {
            name: c.service.clone().unwrap(),
        });
        assert!(
            matches!(rx.recv().unwrap().command, ServiceControl::Restart { name } if name == "svc")
        );
    }

    #[test]
    fn after_fault_drops_the_payload_and_slot_values_and_carries_the_fault() {
        use crate::payload::WebhookRequest;
        use crate::signal::Signal;
        use std::time::Duration;
        let request = WebhookRequest {
            method: "POST".to_owned(),
            path: "/hook/déploiement".to_owned(),
            body: "{\"msg\":\"héllo ✓\"}".to_owned(),
            headers: BTreeMap::new(),
        };
        let mut run = ctx().with_payload(Payload::Request(request));
        run.slot_values.push(Value::Str("repo — 日本".into()));
        let stop = StopToken::new();
        stop.stop();
        let run = run.with_stop(stop);
        let facts = RunFacts::of(Signal::Fault("daemon.afk:4: boom — 失敗".into()))
            .with_duration(Duration::from_millis(1_500));
        let hook = run.clone().after_fault(&facts);
        assert_eq!(hook.payload, None);
        assert_eq!(hook.slot_values, Vec::<Value>::new());
        assert_eq!(
            hook.post_run,
            Some(PostRun {
                ok: false,
                duration: Duration::from_millis(1_500),
                error: "daemon.afk:4: boom — 失敗".into(),
            })
        );
        assert!(!hook.stop.is_stopped(), "a hook runs to its end");
        // Where and as whom it runs are the run's own.
        assert_eq!(hook.working_dir, run.working_dir);
        assert_eq!(hook.scratch_dir, run.scratch_dir);
        assert_eq!(hook.run_token, run.run_token);
        assert!(run.payload.is_some(), "the run's own context is untouched");
    }

    #[test]
    fn a_run_token_covers_itself_and_its_branches_only() {
        let nested = RunToken::new("run1").branch(1).branch(3);
        assert_eq!(nested.as_str(), "run1+1+3", "branch tokens nest");
        for token in ["run1", "run1+1", "run1+1+3"] {
            assert!(RunToken::covers("run1", token), "{token}");
        }
        for token in ["run10", "run1-1", "run", "run10+1"] {
            assert!(!RunToken::covers("run1", token), "{token}");
        }
        assert!(RunToken::covers("run1+1", "run1+1+3"));
        assert!(!RunToken::covers("run1+1", "run1+10"));
    }

    #[test]
    fn with_env_merges_additions_over_extra_env_child_wins() {
        // `with_env` clones, merges additions on top (additions win a clash), and
        // leaves the parent untouched (ADR-0023).
        let mut base = ctx();
        base.extra_env.insert("KEEP".into(), "base".into());
        base.extra_env.insert("SHADOW".into(), "base".into());
        let mut additions = BTreeMap::new();
        additions.insert("SHADOW".into(), "child".into());
        additions.insert("NEW".into(), "added".into());
        let child = base.with_env(&additions);
        // Child sees the base var, the added var, and the addition winning the clash.
        assert_eq!(child.extra_env.get("KEEP").unwrap(), "base");
        assert_eq!(child.extra_env.get("NEW").unwrap(), "added");
        assert_eq!(child.extra_env.get("SHADOW").unwrap(), "child");
        // The parent is untouched — pop-by-shadowing restores it when the child drops.
        assert_eq!(base.extra_env.get("SHADOW").unwrap(), "base");
        assert!(!base.extra_env.contains_key("NEW"));
    }

    #[test]
    fn debug_names_the_extra_env_without_its_values() {
        let mut base = ctx();
        base.extra_env
            .insert("LINEAR_TOKEN".into(), "lin_api_9fQ2vX7tR4kLmN8pZ3wY".into());
        base.extra_env.insert("AFKD_INSTANCE".into(), "0".into());
        let printed = format!("{base:?}");
        assert!(printed.contains("\"LINEAR_TOKEN\""), "{printed}");
        assert!(printed.contains("\"AFKD_INSTANCE\""), "{printed}");
        assert!(
            !printed.contains("lin_api_9fQ2vX7tR4kLmN8pZ3wY"),
            "{printed}"
        );
    }
}
