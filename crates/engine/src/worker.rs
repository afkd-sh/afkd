//! The worker seam: the [`Worker`] trait, the task/outcome value types it
//! exchanges with the orchestrator, a [`WorkerError`], and a [`MockWorker`] for
//! tests.
//!
//! This module owns no process concerns: a `Worker` is handed a [`WorkerTask`]
//! (a generic, vendor-blind value) and returns a [`RunOutcome`] classifying how
//! the run ended. The real launcher that shells out to a worker CLI spawns
//! processes and owns a process group, so it lives in a vendor provider crate
//! (ADR-0005 decision 2 / ADR-0006 §3) — **not here**. This module keeps only
//! the trait, the value types, and the mock, so the pure seam stays free of
//! `nix`/process dependencies and names no vendor. It is one of the engine's
//! core seams (ADR-0006 §8.1/§9 fold the standalone worker crate in here).

use std::collections::BTreeMap;
use std::path::PathBuf;

use afkd_lang::Value;
use thiserror::Error;

use crate::inbox::Inbox;
use crate::log::CapturedOutput;
use crate::sandbox::SandboxStack;
use crate::trace::TraceHandle;

/// One unit of work handed to a [`Worker`].
///
/// Built by the interpreter from a named agent and the prompt of the step that
/// invokes it. It carries only generic run facts — never a vendor flag: the
/// agent's name (which provider validated at construction time) and its
/// `worker_kind` (which routes to that provider); the resolved prompt; the
/// working directory; and the per-run facts an effectful launcher needs (the run
/// token keying its process groups, the extra environment merged onto
/// the child, the structural dirs a confining backend binds, and the scratch dir
/// the agent must reach). The vendor settings travelled to the provider at
/// construction, not through this task (ADR-0006 §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerTask {
    /// The name of the agent this unit of work runs (the provider validated it
    /// at construction and keys its per-agent configuration by it).
    pub agent_name: String,
    /// The launcher kind routing this task to its worker provider.
    pub worker_kind: String,
    /// The fully resolved prompt text handed to the agent.
    pub prompt: String,
    /// The directory the work runs in.
    pub working_dir: PathBuf,
    /// The run token naming this run (string form; a launcher keys its
    /// process groups by it). Inside a `parallel` branch it is the branch's derived
    /// token, `<run>+<n>`, still prefixed by the run's name.
    pub run_token: String,
    /// Environment values merged on top of the child's environment (added
    /// values win on a name clash) — credentials and the scratch-dir location.
    pub extra_env: BTreeMap<String, String>,
    /// The **structural** directories a confining backend binds read-write beyond
    /// `working_dir` — a worktree body's backing store (ADR-0015 §5). Deliberately
    /// **not** the scratch dir: a sandbox reaches scratch only by naming it
    /// (ADR-0011 §4.3), so the bind set and the agent-reachable set are separate
    /// seams ([`Self::scratch_dir`], [`Self::add_dir_paths`]).
    pub granted_dirs: Vec<PathBuf>,
    /// The per-run scratch directory this run's `run.log`, task artifacts and staged
    /// skills live under (ADR-0050). Carried apart from `granted_dirs` because it is
    /// an **agent-reachability** fact, not a structural bind: a provider adds it to
    /// the set of dirs it permits its CLI to touch (which must work on the common
    /// *unconfined* run, where there is no policy at all), while a confining backend
    /// binds it only when the sandbox policy names it. `None` when the launcher needs
    /// no scratch reachability.
    pub scratch_dir: Option<PathBuf>,
    /// **Read-only carve-outs** inside the read-write structural grant (ADR-0015
    /// §6): subpaths of a `granted_dir` forced back to read-only — a read-only
    /// island in a read-write region (e.g. a worktree backing store's escape-vector
    /// carve-outs). Carried blindly; the worktree adapter decided the contents.
    pub read_only_carveouts: Vec<PathBuf>,
    /// The directory, under the run's scratch, where the engine **staged this
    /// agent's skills** for the worker (ADR-0017 Revision §2; `None` when the agent
    /// named no resolvable skill). **Vendor-blind**: the engine knows only that it
    /// staged the skills here — it does not name the vendor's plugin layout, manifest
    /// (`plugin.json`), or launch flag (`--plugin-dir`). A skills-aware provider reads
    /// this and points its CLI at the staged plugin (writing the manifest host-side
    /// before the spawn); a provider with no skills concept ignores it. Under scratch,
    /// so it is already read-write reachable and never lands in `.claude/` (ADR-0019
    /// §2/§5).
    pub skill_staging_dir: Option<PathBuf>,
    /// The confinement **stack** applied to this task's spawn (ADR-0011 §7): the
    /// containment chain of sandbox attachments, outermost → innermost. Carried as
    /// **structural context** beside `working_dir`/`granted_dirs`, not as vendor
    /// worker settings — the seam stays settings-free (ADR-0006 §5). Opaque here;
    /// the spawn chokepoint hands it to the `afkd-sandbox` algebra (which
    /// composes it) and a backend (which applies the result). An **empty** stack
    /// means unsandboxed (the deliberate default, ADR-0011 §2).
    pub sandbox: SandboxStack,
    /// The **run context** map (`scratch_dir`/`name` → value) the sandbox composer
    /// late-binds a deferred `@{run:KEY}` policy path against (ADR-0011 §4.3) — carried
    /// from the run's
    /// [`RunContext::run_context_map`](crate::context::RunContext::run_context_map). It
    /// rides beside `sandbox` and apart from `extra_env`: a policy that names
    /// `read_write "@{run:scratch_dir}"` resolves to this run's scratch dir from the
    /// context, never from a child-env override. Empty ⇒ no deferral.
    pub sandbox_context: BTreeMap<String, String>,
    /// Where this run's captured stdout/stderr is streamed, plus the rendered
    /// `[name]` prefix to stamp on each line (ADR-0027). `Some` only in the
    /// interactive front-end (the wiring mints the capturing sink); `None` headless,
    /// where the worker drains both pipes exactly as before — no sink writes, no
    /// console stdout dump. Carried per-run because the worker is a single shared
    /// `Arc<dyn Worker>` and so cannot hold a per-service sink as a field.
    pub log_capture: Option<CapturedOutput>,
    /// The run's trace observer handle (ADR-0068), beside `log_capture` as the other
    /// per-run seam a provider drives. A provider that decodes its child's events
    /// (Claude's `stream-json`) uses this to project each tool call into a trace node —
    /// drawing ids from the handle's shared allocator so they never collide with the
    /// interpreter's own. `None` outside an instrumented run; carried per-run for the
    /// same reason `log_capture` is (a single shared worker cannot hold a per-service
    /// handle as a field).
    pub trace: Option<TraceHandle>,
    /// The id of the **enclosing** trace node (the `run_agent` step's own `Agent` node)
    /// that any tool node a provider projects should parent onto. `None` when `trace`
    /// is `None`, or when the run has no current node.
    pub trace_parent: Option<u64>,
    /// The run's **inbox** (`crate::inbox`): a source of messages that arrive while
    /// this agent is already running, for the provider to deliver into the live
    /// conversation. Carried per-run beside `log_capture` and `trace` for the same
    /// reason (one shared `Arc<dyn Worker>` cannot hold a per-service producer as a
    /// field), and **vendor-blind**: the engine knows only that text may arrive: how a
    /// provider hands it to its CLI mid-run, and whether it can at all, is the
    /// provider's business. [Detached](crate::inbox::Inbox::detached) on every run
    /// with no watching trigger, which is the pre-inbox behaviour.
    pub inbox: Inbox,
    /// The run's **stable claim** (ADR-0067), carried per-run from
    /// [`RunContext::claim`](crate::context::RunContext::claim). `None` outside a
    /// claim-bearing run. Carried on the task for the same reason `log_capture` is —
    /// the worker is a single shared `Arc<dyn Worker>` with no per-service field — read
    /// by the claude `session` derivation to resolve an `@{run:thread}` key.
    pub claim: Option<String>,
    /// The name of the **service** this run executes under (ADR-0067), carried per-run
    /// from [`RunContext::service`](crate::context::RunContext::service). `None` outside
    /// a supervised service (a bare `run_workflow`/`load`/`doctor`). A vendor-blind run
    /// fact — the engine names no session id — read by the claude `session` derivation
    /// as the first component of the `<service>/<agent>/<key>` id input, so two services
    /// grooming the same unit never share one conversation.
    pub service_name: Option<String>,
    /// The conversation key a v2 session value names (lang-v2 §9.5), already resolved:
    /// it wins over the agent's `session` setting, and a provider folds it with the
    /// service and agent names exactly as it folds a resolved setting key. `None` for a
    /// plain send, which the setting governs.
    pub session: Option<String>,
}

impl WorkerTask {
    /// Build a task for the agent named `agent_name` of kind `worker_kind`, with
    /// `prompt`, running in `working_dir`, and no per-run token / environment /
    /// granted directories (the builder methods add those).
    pub fn new(
        agent_name: impl Into<String>,
        worker_kind: impl Into<String>,
        prompt: impl Into<String>,
        working_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            agent_name: agent_name.into(),
            worker_kind: worker_kind.into(),
            prompt: prompt.into(),
            working_dir: working_dir.into(),
            run_token: String::new(),
            extra_env: BTreeMap::new(),
            granted_dirs: Vec::new(),
            scratch_dir: None,
            read_only_carveouts: Vec::new(),
            skill_staging_dir: None,
            sandbox: SandboxStack::default(),
            sandbox_context: BTreeMap::new(),
            log_capture: None,
            trace: None,
            trace_parent: None,
            inbox: Inbox::detached(),
            claim: None,
            service_name: None,
            session: None,
        }
    }

    /// Set the run token naming this run.
    pub fn with_run_token(mut self, token: impl Into<String>) -> Self {
        self.run_token = token.into();
        self
    }

    /// Set the environment merged on top of the child's environment.
    pub(crate) fn with_extra_env(mut self, extra_env: BTreeMap<String, String>) -> Self {
        self.extra_env = extra_env;
        self
    }

    /// Set the structural directories a confining backend binds read-write.
    pub fn with_granted_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.granted_dirs = dirs;
        self
    }

    /// Set the per-run scratch directory the agent must be able to reach (ADR-0050).
    /// Left `None` unless the interpreter's `run_agent` arm stamped `ctx.scratch_dir`
    /// onto the task.
    pub fn with_scratch_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.scratch_dir = dir;
        self
    }

    /// The directories the **agent** is permitted to reach: the per-run scratch dir
    /// first, then the structural [`Self::granted_dirs`]. A provider maps this onto
    /// its CLI's reachability flag.
    ///
    /// Deliberately **wider** than the sandbox bind set (ADR-0011 §4.3): scratch is
    /// where the task's artifacts and the staged skills live, and the flag must hold
    /// on the unconfined run — which consults no policy — so scratch reachability
    /// cannot follow the named bind. Under a sandbox that does not name scratch, the
    /// agent is permitted a path its namespace lacks and the write fails; that is the
    /// misconfiguration `afkd validate` warns about.
    pub fn add_dir_paths(&self) -> Vec<PathBuf> {
        self.scratch_dir
            .iter()
            .cloned()
            .chain(self.granted_dirs.iter().cloned())
            .collect()
    }

    /// Set the read-only carve-outs inside the read-write structural grant
    /// (ADR-0015 §6): subpaths of a granted dir to force read-only.
    pub(crate) fn with_read_only_carveouts(mut self, carveouts: Vec<PathBuf>) -> Self {
        self.read_only_carveouts = carveouts;
        self
    }

    /// Set the scratch dir where the engine staged this agent's skills (ADR-0017
    /// Revision §2). Left `None` (no skills staged) unless the skill-prep step
    /// returned a staged plugin dir.
    pub fn with_skill_staging_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.skill_staging_dir = dir;
        self
    }

    /// Set the confinement stack applied to this task's spawn (ADR-0011 §7).
    /// Left empty (unsandboxed) unless the wiring assembled one for the run.
    pub fn with_sandbox(mut self, sandbox: SandboxStack) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Set the run-context map the sandbox composer late-binds a `@{run:KEY}` policy path
    /// against (ADR-0011 §4.3). Left empty unless the interpreter's `run_agent` arm
    /// stamped `ctx.run_context_map()` onto the task.
    pub fn with_sandbox_context(mut self, context: BTreeMap<String, String>) -> Self {
        self.sandbox_context = context;
        self
    }

    /// Set the captured-output payload streaming this run's child stdout/stderr to
    /// the service's sink (ADR-0027). Left `None` (no streaming, console unchanged)
    /// unless the interactive wiring stamped a capturing sink onto the context.
    pub fn with_log_capture(mut self, capture: Option<CapturedOutput>) -> Self {
        self.log_capture = capture;
        self
    }

    /// Set the run's trace handle and the parent node id a provider's projected tool
    /// nodes should hang under (ADR-0068). Left `None`/`None` (no trace projection)
    /// unless the interpreter's `run_agent` arm stamped its own node onto the task.
    pub fn with_trace(mut self, trace: Option<TraceHandle>, parent: Option<u64>) -> Self {
        self.trace = trace;
        self.trace_parent = parent;
        self
    }

    /// Set the run's inbox (`crate::inbox`), carried from the context. Left
    /// [detached](Inbox::detached) unless the interpreter's `run_agent` arm stamped
    /// `ctx.inbox` onto the task.
    pub fn with_inbox(mut self, inbox: Inbox) -> Self {
        self.inbox = inbox;
        self
    }

    /// Set the run's stable claim (ADR-0067), carried from the
    /// context. Left `None` (no claimed unit) unless the interpreter's `run_agent`
    /// arm stamped `ctx.claim` onto the task.
    pub fn with_claim(mut self, claim: Option<String>) -> Self {
        self.claim = claim;
        self
    }

    /// Set the run's service name (ADR-0067), carried from the context. Left `None`
    /// (no supervised service) unless the interpreter's `run_agent` arm stamped
    /// `ctx.service` onto the task.
    pub fn with_service_name(mut self, service_name: Option<String>) -> Self {
        self.service_name = service_name;
        self
    }

    /// Set the conversation key a session value names (lang-v2 §9.5). Left `None` (the
    /// agent's `session` setting decides) unless a v2 send on a session stamped it.
    pub fn with_session(mut self, session: Option<String>) -> Self {
        self.session = session;
        self
    }
}

/// How a [`WorkerTask`] run ended, classified the way the step interpreter needs
/// it (ADR-0005 decision 2).
///
/// Only [`RunOutcome::Finished`] lets a `run_agent` step proceed; every other
/// variant faults with "the agent did not finish its run". Note that `Finished`
/// confirms only that the run completed under its own power — it is **not** proof
/// the task succeeded; a later gate step (e.g. a file-exists check) is the real
/// success signal.
///
/// `Eq` is **not** derived: `Finished` carries a `cost: Option<f64>` parsed from the
/// provider's result envelope for the `[OK]` narration line, and `f64` is not
/// `Eq`. No `Eq`/`Hash` use of `RunOutcome` exists (only `assert_eq!`/`matches!`),
/// so `PartialEq` suffices. Nor is it `Copy`: `Finished` owns the agent's final text.
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// The run completed under its own power (provider-signalled success). Carries
    /// the metadata the `[OK]` narration line and the dashboard's usage counter
    /// show — the turn count, the run cost, and the total tokens consumed — each
    /// `Some` only when the provider's envelope confirmed the field (the
    /// envelope-verification rule); duration is measured at the narration site, not
    /// carried here. It also carries what a v2 reply reads (lang-v2 §9.3): the
    /// agent's final message and the conversation it ran in.
    Finished {
        /// The number of agent turns, when the envelope reported it.
        turns: Option<u32>,
        /// The run cost in USD, when the envelope reported it.
        cost: Option<f64>,
        /// The total tokens consumed (input + output + cache), when the envelope's
        /// `usage` block reported it.
        tokens: Option<u64>,
        /// The agent's final message, verbatim; empty when the provider reported none.
        text: String,
        /// The id of the conversation the run resumed or created under the agent's
        /// `session` key; `None` on a cold start.
        session: Option<String>,
        /// A plugin kind's reply fields beyond the core ones, typed by its manifest;
        /// empty for a compiled-in kind.
        fields: BTreeMap<String, Value>,
    },
    /// The run stopped short of completion under a provider-specific bound
    /// (e.g. a turn or budget limit) without faulting.
    Unfinished,
    /// The provider produced no usable reply (undecodable/absent result).
    NoReply,
    /// The engine's per-agent deadline fired; the worker's process group was
    /// killed and the run was cut short (ADR-0006 OQ1: timeout is
    /// core-guaranteed, enforced by the engine, not the provider).
    CutShort,
    /// The run reported success but ended while work it had started in the
    /// background was still pending; the provider killed that work with the run.
    Abandoned {
        /// How many background tasks were still pending at the final result.
        pending: u32,
    },
}

impl RunOutcome {
    /// A metadata-agnostic [`RunOutcome::Finished`] (no turns, no cost, no tokens, no
    /// text, no session, no reply fields) — the value the many call sites that only care *that* a run
    /// finished (mocks, tests, the classify-success arm before it reads the envelope)
    /// construct, so they need not spell the empty fields.
    pub fn finished() -> Self {
        RunOutcome::Finished {
            turns: None,
            cost: None,
            tokens: None,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        }
    }
}

/// A fault raised while a [`Worker`] runs a task.
#[derive(Debug, Error)]
pub enum WorkerError {
    /// The mock ran out of scripted outcomes.
    #[error("mock worker has no scripted outcome left for this task")]
    MockExhausted,
    /// The provider routed for this task's `worker_kind` exists but cannot serve it on
    /// this build. The `String` is the whole operator-facing sentence, composed by the
    /// wiring layer that knows *which* provider and *why* — the engine names neither,
    /// exactly as it names no vendor anywhere else.
    #[error("{0}")]
    Unavailable(String),
}

/// Runs a [`WorkerTask`], producing a [`RunOutcome`] or a [`WorkerError`].
///
/// Synchronous and uncoloured: ADR-0005 decision 1 keeps the seam blocking
/// (OS threads + channels coordinate concurrency above it), so this shape is
/// unchanged from ADR-0001 — only the success type richened from a plain
/// success flag to the [`RunOutcome`] classification.
///
/// A provider whose run-time launch needs a host tool *additionally* implements
/// that standalone trait on its concrete worker type, and the wiring reads the
/// declaration at construction time (storing it as data on the constructed graph
/// node) — never through this seam and never by downcasting a `dyn Worker`. A
/// worker with no host dependency simply does not implement `DeclaresHostNeeds`
/// (silence by omission).
pub trait Worker {
    /// Run one unit of work.
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError>;

    /// The value each extra reply field of `worker_kind` reads on a send that did not
    /// finish — every field a [`RunOutcome::Finished`] of that kind carries, at its
    /// type's zero, as a failed reply's core fields are. Empty for a kind with none,
    /// which is every compiled-in kind.
    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, Value> {
        let _ = worker_kind;
        BTreeMap::new()
    }
}

/// A worker that replays scripted outcomes, for tests and for driving the
/// deterministic shell without contacting a model.
///
/// Each call to [`Worker::run`] consumes the next scripted result in order; an
/// exhausted mock yields [`WorkerError::MockExhausted`]. The queue is behind a
/// [`Mutex`](std::sync::Mutex) (not a `RefCell`) so the mock is `Sync` and can
/// stand in for the real worker wherever a `Worker` must cross threads.
#[derive(Debug, Default)]
pub struct MockWorker {
    scripted: std::sync::Mutex<std::collections::VecDeque<Result<RunOutcome, WorkerError>>>,
}

impl MockWorker {
    /// A mock with no scripted outcomes (every `run` is [`WorkerError::MockExhausted`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue an outcome to be returned by a later [`Worker::run`] call.
    pub fn push(&self, outcome: RunOutcome) {
        self.lock().push_back(Ok(outcome));
    }

    /// Queue an error to be returned by a later [`Worker::run`] call.
    pub fn push_error(&self, error: WorkerError) {
        self.lock().push_back(Err(error));
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::VecDeque<Result<RunOutcome, WorkerError>>>
    {
        self.scripted.lock().unwrap_or_else(|p| p.into_inner())
    }
}

// The mock has no host dependency, so it does not implement `DeclaresHostNeeds`
// at all (silence by omission, ADR-0014 §7) — it never declares a host need.
impl Worker for MockWorker {
    fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        self.lock()
            .pop_front()
            .unwrap_or(Err(WorkerError::MockExhausted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task() -> WorkerTask {
        WorkerTask::new("planner", "test-worker", "do it", ".")
    }

    #[test]
    fn add_dir_paths_is_scratch_then_the_structural_grant() {
        // The agent-reachable set is deliberately WIDER than the bind set — it
        // leads with the scratch dir the sandbox binds only when named, then the
        // structural grant. Realistic paths: a stamped central run dir and a worktree
        // backing store, as `eval/agent.rs` builds them.
        let scratch =
            PathBuf::from("/home/u/.local/state/afkd/runs/afkd::selfdev/260721-070037-card-1");
        let store = PathBuf::from("/home/u/git/afkd/.git");
        let task = sample_task()
            .with_granted_dirs(vec![store.clone()])
            .with_scratch_dir(Some(scratch.clone()));
        assert_eq!(task.add_dir_paths(), vec![scratch, store.clone()]);
        assert_eq!(
            task.granted_dirs,
            vec![store.clone()],
            "the bind set stays scratch-free"
        );
    }

    #[test]
    fn add_dir_paths_without_a_scratch_dir_is_just_the_grant() {
        // A launcher that carries no scratch reachability (the `None` default) yields
        // the structural grant unchanged — no empty/placeholder entry sneaks in.
        let store = PathBuf::from("/home/u/git/afkd/.git");
        let task = sample_task().with_granted_dirs(vec![store.clone()]);
        assert_eq!(task.add_dir_paths(), vec![store]);
        assert!(sample_task().add_dir_paths().is_empty());
    }

    #[test]
    fn mock_replays_scripted_outcomes_in_order() {
        let mock = MockWorker::new();
        mock.push(RunOutcome::finished());
        mock.push(RunOutcome::Unfinished);
        mock.push(RunOutcome::CutShort);
        let task = sample_task();
        assert_eq!(mock.run(&task).unwrap(), RunOutcome::finished());
        assert_eq!(mock.run(&task).unwrap(), RunOutcome::Unfinished);
        assert_eq!(mock.run(&task).unwrap(), RunOutcome::CutShort);
    }

    #[test]
    fn mock_scripts_no_reply() {
        let mock = MockWorker::new();
        mock.push(RunOutcome::NoReply);
        assert_eq!(mock.run(&sample_task()).unwrap(), RunOutcome::NoReply);
    }

    #[test]
    fn mock_can_script_an_error() {
        let mock = MockWorker::new();
        mock.push_error(WorkerError::MockExhausted);
        assert!(matches!(
            mock.run(&sample_task()),
            Err(WorkerError::MockExhausted)
        ));
    }

    #[test]
    fn mock_without_script_is_exhausted() {
        let mock = MockWorker::new();
        assert!(matches!(
            mock.run(&sample_task()),
            Err(WorkerError::MockExhausted)
        ));
    }
}
