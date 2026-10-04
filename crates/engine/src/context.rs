//! The run context threaded through a workflow, plus path resolution.
//!
//! These are pure value transforms: this is a leaf module the seam traits sit
//! above (ADR-0005 decision 8). Prompt *reading* (which needs the
//! [`crate::filesystem::FileSystem`] seam) lives with the interpreter, not here,
//! so this module performs no I/O and depends on no effectful seam.
//!
//! It does **carry** the two fire-and-forget seam handles a step reaches the
//! supervisor through — [`ReportHandle`] out (ADR-0024) and [`ControlHandle`] in
//! (ADR-0052 §5) — both opaque Null Objects here. The control handle makes
//! [`crate::control`] a `use`-dependency of this module, and because a
//! [`crate::control::ServiceControl`] recipe names a
//! [`SupervisedService`](crate::supervisor::SupervisedService), the *module* graph
//! closes a cycle back through [`crate::supervisor`]. That is a type cycle behind
//! pointer indirection, not a layering one: nothing here calls up, and the
//! conceptual arrow still points into this module.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::action::{ActionHandle, PostRun};
use crate::control::ControlHandle;
use crate::inbox::Inbox;
use crate::log::{stdio_sink, CapturedOutput, LogSink, LogStream};
use crate::payload::Payload;
use crate::report::ReportHandle;
use crate::sandbox::{SandboxPolicy, SandboxStack};
use crate::sync::StopToken;
use crate::trace::TraceHandle;
use crate::worktree::BackingStore;

/// A unique token naming one run, or one `parallel` branch of it (`<run>+<n>`, still
/// prefixed by the run's name): used for the per-run worktree branch, as the key its
/// process groups are registered under, and for per-run identity in logs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunToken(String);

impl RunToken {
    /// Build a token from `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The token as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The token of this run's (or branch's) `n`th `parallel` branch: `run1+3`, and
    /// `run1+3+5` for a branch nested inside it (lang-v2 §7.7).
    pub fn branch(&self, n: usize) -> RunToken {
        RunToken(format!("{}+{n}", self.0))
    }

    /// Whether `token` is `owner` or a branch token derived from it at any depth, so
    /// a kill aimed at a run also reaches every `parallel` branch it runs. `run1`
    /// covers `run1+2` and `run1+2+1`, never `run10`.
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

/// The environment variable naming the per-run scratch directory
/// ([`RunContext::scratch_dir`]) for every child a step spawns. Exported by the
/// supervisor for **every** trigger kind (ADR-0050 §5), so a prompt or `run_cmd`
/// body's `$AFKD_SCRATCH_DIR` (shell-expanded, not by afkd) can anchor a path at the
/// run's scratch dir regardless of how the run ran. Re-exported from its single home
/// in `afkd-config` (beside [`afkd_config::CONTEXT_KEYS`]) — the config `validate` pass
/// and this crate read the one definition, so they cannot disagree.
pub use afkd_config::ENV_SCRATCH_DIR;

/// The small context every step threads through: where the steps run, the
/// per-run scratch directory, the run's token, and environment values added to
/// any child the step spawns.
///
/// `Debug` is hand-written (not derived) because the `log` sink is an
/// `Arc<dyn LogSink>` — the trait carries only `Send + Sync`, so it is not `Debug`
/// (the same reason [`ReportHandle`] hand-writes its `Debug`).
#[derive(Clone)]
pub struct RunContext {
    /// The directory steps run in (switched to the copy inside a worktree body).
    pub working_dir: PathBuf,
    /// The per-run scratch directory (outside any worktree copy).
    pub scratch_dir: PathBuf,
    /// The token uniquely naming this run.
    pub run_token: RunToken,
    /// Environment values merged on top of a child's environment (added values
    /// win on a name clash).
    pub extra_env: BTreeMap<String, String>,
    /// The confinement **stack** applied to spawns this run makes (ADR-0011 §7):
    /// the containment chain of attachments. Carried as **structural context**
    /// beside `working_dir`, exactly as the worker path carries it on its task —
    /// so the `run_cmd` shell spawn reaches the same chokepoint. Opaque here; an
    /// **empty** stack means unsandboxed (the deliberate default, ADR-0011 §2).
    pub sandbox: SandboxStack,
    /// The **backing store** reachable to spawns inside the current worktree body
    /// (ADR-0015 §5/§6): the store directories a confined spawn must reach to
    /// persist its work, granted read-write alongside `working_dir`, with the
    /// adapter's read-only carve-outs. Empty outside a worktree body (and on the
    /// base context); `in_worktree` stamps the copy's store here for the body's
    /// extent, exactly as it switches `working_dir`. Carried as **structural
    /// context** and **blindly** — the engine names no VCS path; the worktree
    /// adapter decided the contents (ADR-0015 §5).
    pub backing_store: BackingStore,
    /// The run's cooperative [`StopToken`] — per-run state, beside `run_token`
    /// (ADR-0009 §8). The supervisor mints one stop per service loop and the
    /// trigger stamps it onto the per-run context here, so a step can both
    /// **observe** stop (cooperative cancellation — an interruptible `sleep`
    /// waits on it, ADR-0009 §7) and **signal** a scoped child stop (sibling
    /// cancellation under an `in_parallel`, ADR-0009 §4).
    ///
    /// Read by every waiting step: `sleep` waits on it (§7), `in_parallel` runs
    /// each branch under a child of it (§4), and a `wait true` lifecycle step
    /// blocks on a child of it (ADR-0052 §5a). A context built without one
    /// (`new`) carries a fresh, un-flipped token — never `None`, so a step never
    /// has to handle an absent stop.
    ///
    /// The token has two levels ([`StopToken`]): a daemon drain or a service
    /// stop only winds it down, so the run carries on to its end while its waits
    /// return early; an abandon cancels it too, so the evaluator ends the run at
    /// its next statement.
    pub stop: StopToken,
    /// The run's observer handle (ADR-0024), beside `stop` as another leaf seam
    /// carried in the context. Defaults to a zero-cost [`ReportHandle::noop`]; the
    /// supervisor's [`ReportingRunner`](crate::supervisor::ReportingRunner) stamps
    /// the real, service-bound handle onto the per-run/per-body context, and the
    /// interpreter reads it to emit per-step breadcrumbs. With the no-op default no
    /// event is observed, so behavior is unchanged.
    pub report: ReportHandle,
    /// The run's **write-side** control handle (ADR-0052 §5), the exact mirror of
    /// `report`: where the observer carries events *out* of the run, this carries
    /// per-service commands *in* to the supervisor. Defaults to a detached
    /// [`ControlHandle::noop`]; the supervisor's
    /// [`ReportingRunner`](crate::supervisor::ReportingRunner) stamps the real handle onto
    /// the per-run/per-body context — on **both** the headless and interactive paths,
    /// because the supervisor mints that channel itself.
    ///
    /// The per-service lifecycle verbs (`afkd_stop`, `afkd_start`, …) write it. A command
    /// a step enqueues is **never re-entrant** — enqueue-and-return keeps the dispatch off
    /// this thread — but it is not deferred past this run either: the select loop and the
    /// service thread are concurrent (ADR-0052 §6, as amended). A `wait true` step blocks
    /// on the completion handle [`ControlHandle::send_awaiting`] hands back.
    pub control: ControlHandle,
    /// The **name of the service this run belongs to** (ADR-0052 §6), so a step can name
    /// its own service — the `self` operand of the per-service lifecycle verbs — when it
    /// writes to [`control`](Self::control). Stamped by the same
    /// [`ReportingRunner`](crate::supervisor::ReportingRunner); `None` outside a
    /// supervised service (a bare `run_workflow`, `load`, `doctor`), where there is no
    /// `self` to resolve.
    pub service: Option<String>,
    /// The run's log sink (ADR-0027), beside `report` as another leaf seam carried in
    /// the context. Defaults to the console [`stdio_sink`](crate::log::stdio_sink) (so a
    /// context built without one prints diagnostics to stderr byte-for-byte, exactly as
    /// the old `eprintln!` did). The wiring stamps the per-service capturing sink here
    /// in interactive mode, so a per-run diagnostic — e.g. the skill-prepare
    /// `link`/`flatten-collision` warnings — routes into the service's scrollback
    /// instead of corrupting the alternate screen. Reads only on those diagnostic
    /// paths; every other step is unaffected.
    pub log: Arc<dyn LogSink>,
    /// Where a `run_agent` run's child stdout/stderr is captured plus the rendered
    /// `[name]` prefix to stamp on each line (ADR-0027). Distinct from `log` (which
    /// carries per-step **diagnostics**): this is the **bulk child-output** capture a
    /// worker streams its pipes through, so an agent's output lands in the service's
    /// scrollback aligned with the `run_cmd` path. Defaults to `None` (headless: the
    /// worker drains its pipes as before, no streaming); the per-service runner stamps
    /// the capturing payload here in interactive mode, and the interpreter copies it
    /// onto the `WorkerTask`. Read only on the `run_agent` path; every other step is
    /// unaffected.
    pub captured_output: Option<CapturedOutput>,
    /// The run's per-service **narration** channel (the service-log overhaul): the
    /// `{sink, prefix}` pair the interpreter frames its tagged `[RUN]`/`[OK]`/…
    /// start/result lines through ([`CapturedOutput::emit`]). Distinct from
    /// `captured_output` only in role — both are the same per-service stamped sink —
    /// but carried in **both** modes (headless and interactive), so narration reaches
    /// the console under headless `afkd` and the scrollback under the TUI alike. Defaults
    /// to `None` (a context without a narration channel simply emits nothing), so the
    /// existing unit tests are unaffected; the per-service runner stamps it from the
    /// same sink it hands the command runner. Read only on the narration paths.
    pub narration: Option<CapturedOutput>,
    /// The run's trace observer handle (ADR-0068), beside `report` as another leaf seam
    /// carried in the context. It carries the per-service
    /// [`TraceSink`](crate::trace::TraceSink), the shared per-service node-id allocator,
    /// and the clock that stamps each node's open. Defaults to a zero-cost
    /// [`TraceHandle::noop`]; the supervisor's
    /// [`ReportingRunner`](crate::supervisor::ReportingRunner) stamps the real,
    /// service-bound handle onto the per-run/per-body context, and the interpreter opens
    /// and closes one node per instrumented step against it. With the no-op default no
    /// node is observed, so behavior is unchanged.
    pub trace: TraceHandle,
    /// The **current** trace node's id — the parent for anything the next instrumented
    /// step opens below (ADR-0068 decision 3). `None` at a run's root (a top-level step
    /// opens a root node); the interpreter's open/close bracket stamps the freshly-opened
    /// id here (via [`with_node`](Self::with_node)) before running the step's body, so a
    /// nested step reads it as its parent.
    pub trace_node: Option<u64>,
    /// The run's **inbox** (`crate::inbox`): messages that arrive while the agent is
    /// already running, for a provider to deliver into the live conversation rather
    /// than leaving them for the next run. Defaults to
    /// [`Inbox::detached`] — nothing to collect, the pre-inbox behaviour — and is
    /// stamped by a trigger that watches its unit for the extent of the run.
    pub inbox: Inbox,
    /// The **stable claim** (ADR-0067), readable *before* the run: the
    /// human-legible handle of the card/issue/PR/MR this run claimed — stable across
    /// every run of the same unit, distinct across units, and deliberately **not** the
    /// run token (which carries the timestamp and attempt). Stamped by the seven
    /// claim-bearing triggers at their per-run context build; `None` wherever no unit is
    /// claimed (keyless triggers, by construction) — never invented, never empty-stringed.
    /// Its reader is the claude worker's session planner (`worker.rs::plan_session`),
    /// which resolves an `@{run:thread}` session key against it; the interpreter carries
    /// it onto the worker task with `.with_claim(ctx.claim.clone())`.
    pub claim: Option<String>,
    /// The running trigger child its own plugin's actions and values go to (lang-v2
    /// §16.3), beside `claim` as the other thing a plugin trigger stamps on its attempts
    /// and hooks. Defaults to [`ActionHandle::noop`], which serves no plugin: an action
    /// it does not serve goes to a child of its own instead.
    pub actions: ActionHandle,
    /// The deciding attempt's facts a **post-run** hook's `outcome` parameter is made
    /// of (§12.6, §13.8). `None` everywhere else, where no slot is passed an outcome.
    pub post_run: Option<PostRun>,
    /// What the trigger passes its run slots after `run` (lang-v2 §12.6): an
    /// `fswatch`'s changes, a `webhook`'s request, a tracker's claimed item. Stamped by
    /// the trigger on the base context it hands the runner; `None` for a kind that passes
    /// nothing more, and in the base `on_start`/`on_stop`, which take nothing.
    pub payload: Option<Payload>,
    /// The run's `parallel` branch counter (lang-v2 §7.7), shared by every clone of
    /// the context: each branch token is drawn from it, so no two branches anywhere
    /// in one run, across its slots and nested `parallel`s, share a token.
    pub(crate) branch_seq: Arc<AtomicUsize>,
    /// The run's session counter (lang-v2 §9.5), shared by every clone of the context
    /// as `branch_seq` is: each `session_open` without a key draws its number from it,
    /// so no two run-scoped sessions anywhere in one run share a key.
    pub(crate) session_seq: Arc<AtomicUsize>,
}

impl std::fmt::Debug for RunContext {
    /// Print every field plus a placeholder for the `log` sink (an
    /// `Arc<dyn LogSink>`, which is not `Debug`) — the hand impl that field forces.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunContext")
            .field("working_dir", &self.working_dir)
            .field("scratch_dir", &self.scratch_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env)
            .field("sandbox", &self.sandbox)
            .field("backing_store", &self.backing_store)
            .field("stop", &self.stop)
            .field("report", &self.report)
            .field("control", &self.control)
            .field("service", &self.service)
            .field("log", &"<log-sink>")
            .field("captured_output", &"<captured-output>")
            .field("narration", &"<narration>")
            .field("trace", &self.trace)
            .field("trace_node", &self.trace_node)
            .field("inbox", &self.inbox)
            .field("claim", &self.claim)
            .field("actions", &self.actions)
            .field("post_run", &self.post_run)
            .field("payload", &self.payload)
            .field("branch_seq", &self.branch_seq)
            .field("session_seq", &self.session_seq)
            .finish()
    }
}

impl RunContext {
    /// Build a context with no extra environment.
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
            backing_store: BackingStore::default(),
            stop: StopToken::new(),
            report: ReportHandle::noop(),
            control: ControlHandle::noop(),
            service: None,
            log: stdio_sink(),
            captured_output: None,
            narration: None,
            trace: TraceHandle::noop(),
            trace_node: None,
            inbox: Inbox::detached(),
            claim: None,
            actions: ActionHandle::noop(),
            post_run: None,
            payload: None,
            branch_seq: Arc::new(AtomicUsize::new(0)),
            session_seq: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The token for the next `parallel` branch of this run: [`RunToken::branch`] of
    /// this context's token, numbered by the run's shared counter.
    pub(crate) fn next_branch_token(&self) -> RunToken {
        let n = self.branch_seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.run_token.branch(n)
    }

    /// The number of the run's next run-scoped session, from 1, drawn from the run's
    /// shared counter.
    pub(crate) fn next_session(&self) -> usize {
        self.session_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A copy of this context running under `token`, a `parallel` branch's, so the
    /// branch's worktrees, commands and agents are keyed by it.
    pub(crate) fn with_run_token(&self, token: RunToken) -> Self {
        Self {
            run_token: token,
            ..self.clone()
        }
    }

    /// A copy of this context carrying `log` as the run's log sink (ADR-0027). The
    /// wiring stamps the per-service capturing sink here so a per-run diagnostic (e.g.
    /// the skill-prepare warnings) routes into the service's scrollback in interactive
    /// mode; left the console [`stdio_sink`](crate::log::stdio_sink) unless stamped, so a
    /// headless diagnostic still reaches the terminal.
    pub(crate) fn with_log(mut self, log: Arc<dyn LogSink>) -> Self {
        self.log = log;
        self
    }

    /// A copy of this context carrying `narration` as the run's per-service narration
    /// channel (the service-log overhaul). The per-service runner stamps the same
    /// stamped sink it hands the command runner here — in **both** modes — so the
    /// interpreter's tagged start/result lines land in the same ring as the command
    /// runner's. Left `None` unless stamped, so a context built without one emits no
    /// narration.
    pub fn with_narration(mut self, narration: Option<CapturedOutput>) -> Self {
        self.narration = narration;
        self
    }

    /// Emit one best-effort diagnostic `msg` on stderr through the run's
    /// [`log`](Self::log) sink (ADR-0027), appending the trailing newline an
    /// `eprintln!` would. Under the default console sink the same line reaches stderr,
    /// rendered as printable cells; under an interactive capturing sink it lands in the
    /// service's scrollback rather than corrupting the alternate screen. Never blocks,
    /// never panics, never faults the run.
    pub fn log_diagnostic(&self, msg: &str) {
        self.log
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
    }

    /// A copy of this context carrying `report` as the run's observer handle
    /// (ADR-0024). The supervisor's reporting decorator stamps the service-bound
    /// handle here onto the per-run/per-body context so the interpreter can emit
    /// per-step breadcrumbs. Left a no-op unless stamped, exactly as `with_stop`
    /// leaves the stop a fresh token.
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// A copy of this context carrying `trace` as the run's trace observer handle
    /// (ADR-0068) — the trace sibling of [`with_report`](Self::with_report). The
    /// supervisor's reporting decorator stamps the service-bound handle here onto the
    /// per-run/per-body context so the interpreter can open/close one node per
    /// instrumented step. Left a no-op (no node observed) unless stamped.
    pub fn with_trace(mut self, trace: TraceHandle) -> Self {
        self.trace = trace;
        self
    }

    /// A copy of this context carrying `inbox` as the run's mid-run message source
    /// (`crate::inbox`) — the inbox sibling of [`with_trace`](Self::with_trace). A
    /// trigger that watches its claimed unit for the extent of the run stamps the
    /// producing handle here; left [detached](Inbox::detached) unless stamped, so a
    /// run with no watcher behaves exactly as it did before the seam existed.
    pub fn with_inbox(mut self, inbox: Inbox) -> Self {
        self.inbox = inbox;
        self
    }

    /// A copy of this context carrying `actions` as the trigger child its plugin's
    /// actions and values go to (lang-v2 §16.3). Left [`ActionHandle::noop`] unless a
    /// plugin trigger running one of its attempts or hooks stamps it.
    pub fn with_actions(mut self, actions: ActionHandle) -> Self {
        self.actions = actions;
        self
    }

    /// A copy of this context carrying `post_run` as the facts a post-run hook's
    /// `outcome` parameter is made of (§12.6, §13.8).
    pub fn with_post_run(mut self, post_run: PostRun) -> Self {
        self.post_run = Some(post_run);
        self
    }

    /// A copy of this context carrying `payload` as what the trigger passes its run
    /// slots after `run` (lang-v2 §12.6).
    pub fn with_payload(mut self, payload: Payload) -> Self {
        self.payload = Some(payload);
        self
    }

    /// A copy of this context with `id` as the **current** trace node (ADR-0068
    /// decision 3): the interpreter's open/close bracket stamps a freshly-opened node's
    /// id here before running the step's body, so every node opened inside that body
    /// reads `id` as its parent. Uses the `..self.clone()` builder idiom, so it
    /// propagates the trace handle (and every other field) forward unchanged.
    pub fn with_node(&self, id: u64) -> Self {
        Self {
            trace_node: Some(id),
            ..self.clone()
        }
    }

    /// A copy of this context carrying `control` as the run's write-side control handle
    /// (ADR-0052 §5) — the mirror of [`with_report`](Self::with_report). The supervisor's
    /// reporting decorator stamps its own attached handle here onto the per-run/per-body
    /// context so a lifecycle step can enqueue a per-service command. Left detached (a
    /// no-op) unless stamped, exactly as `with_report` leaves the report a no-op.
    pub fn with_control(mut self, control: ControlHandle) -> Self {
        self.control = control;
        self
    }

    /// A copy of this context carrying `service` as the name of the service this run
    /// belongs to (ADR-0052 §6), so a step can resolve `self`. Stamped beside
    /// [`with_control`](Self::with_control) by the same decorator; left `None` outside a
    /// supervised service.
    pub fn with_service(mut self, service: impl Into<String>) -> Self {
        self.service = Some(service.into());
        self
    }

    /// A copy of this context carrying `stop` as the run's cooperative stop
    /// token (ADR-0009 §8). The trigger calls this to stamp the per-service-loop
    /// stop the supervisor minted onto the base context before starting a run, so
    /// steps reach the same token a graceful shutdown flips. Left as a fresh
    /// un-flipped token unless stamped.
    pub fn with_stop(mut self, stop: StopToken) -> Self {
        self.stop = stop;
        self
    }

    /// A copy of this context carrying a **live** stop: a fresh token linked to
    /// nothing, so neither a drain, a service stop nor an abandon reaches it. For a
    /// lifecycle hook that must run to its end — a tracker's `on_claim`, `on_done`,
    /// `on_park` and `on_fail` — whatever stopped the run it brackets. Only the
    /// force quit's `kill_all` cuts such a hook short. `on_stop` does not need it:
    /// a drain or a service stop only winds its token down.
    pub fn with_live_stop(self) -> Self {
        self.with_stop(StopToken::new())
    }

    /// A copy of this context carrying `sandbox` as its confinement stack
    /// (ADR-0011 §7). Left empty (unsandboxed) unless the wiring assembled one.
    pub fn with_sandbox(mut self, sandbox: SandboxStack) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// A copy of this context with `policy` pushed onto the confinement stack as
    /// the new **innermost** attachment (ADR-0015 §2). This realizes the lexical
    /// nesting → meet composition: an `in_sandbox NAME { … }` scope pushes its
    /// resolved policy for the body's dynamic extent, so the effective policy at a
    /// spawn inside the body is the meet of every enclosing scope (ADR-0011 §2).
    /// The push is **key-blind** — it only moves an opaque attachment onto the
    /// stack; the meet over the stack is the `afkd-sandbox` algebra's job.
    pub(crate) fn with_pushed_sandbox(&self, policy: SandboxPolicy) -> Self {
        let mut sandbox = self.sandbox.clone();
        sandbox.0.push(policy);
        Self {
            sandbox,
            ..self.clone()
        }
    }

    /// A copy of this context with the working directory switched to `dir`
    /// (used when a worktree body runs inside an isolated copy; the scratch
    /// directory deliberately still points outside it).
    pub(crate) fn with_working_dir(&self, dir: impl Into<PathBuf>) -> Self {
        Self {
            working_dir: dir.into(),
            ..self.clone()
        }
    }

    /// A copy of this context carrying `backing_store` as the store reachable to
    /// spawns in the current worktree body (ADR-0015 §5/§6). `in_worktree` stamps
    /// the copy's store here (beside switching the working dir) so every spawn the
    /// body makes — `run_cmd` and `run_agent` alike — grants the store read-write
    /// with the adapter's read-only carve-outs. Empty (no extra store) unless
    /// stamped; carried blindly, like `working_dir`.
    pub fn with_backing_store(&self, backing_store: BackingStore) -> Self {
        Self {
            backing_store,
            ..self.clone()
        }
    }

    /// A copy of this context with `additions` merged on top of `extra_env`, the
    /// **additions winning** a name clash (ADR-0023). Immutable — the parent context
    /// is untouched, so leaving an `in_env` body restores the prior environment
    /// simply by dropping the child context (pop-by-shadowing, like
    /// [`Self::with_pushed_sandbox`]).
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

    /// The run **context** as a `key → value` map ([`afkd_config::CONTEXT_KEYS`]:
    /// `scratch_dir`, `name`) — the **one** builder every late-bind surface derives its
    /// bind map from (the interpreter's step operands, the sandbox composer's policy
    /// paths, the runner's `work_dir`/`env` baseline), so `scratch_dir` and `name` can
    /// never disagree. The loop over the key set lives in
    /// [`crate::run_ref::context_map`], beside the single per-key renderer where `name`'s
    /// leaf logic lives — and the same leaf `RunFacts::run_id` reads back off the run
    /// dir, so a `@{run:name}` in a run body and in a post-run comment render identically.
    ///
    /// Built from [`scratch_dir`](Self::scratch_dir) alone, **not** from
    /// [`extra_env`](Self::extra_env): a user's `env { AFKD_SCRATCH_DIR "…" }` binding
    /// therefore cannot move `@{run:scratch_dir}` or the sandbox boundary it draws.
    pub fn run_context_map(&self) -> BTreeMap<String, String> {
        crate::run_ref::context_map(&self.scratch_dir)
    }

    /// Late-bind the `@{run:KEY}` context references in `raw` against **this run's**
    /// context map — the run-side entry point to [`afkd_config::bind_run_context`], and
    /// the one place "which context" is decided (always [`Self::run_context_map`]).
    ///
    /// # Errors
    ///
    /// A message naming the key when a referenced context key has no value for this run:
    /// fail-closed, never the literal.
    pub(crate) fn bind_run_context(&self, raw: &str) -> Result<String, String> {
        afkd_config::bind_run_context(raw, &self.run_context_map())
    }

    /// Resolve a path reference: a path is taken **literally** — kept as-is if
    /// absolute, otherwise anchored to the working directory. There is no token
    /// rewriting; `.afkd` (afkd's own runtime dir name) is a plain literal
    /// like any other path component, never substituted for the scratch dir.
    ///
    /// It stays **infallible**: a `@{run:…}` operand is already late-bound by the time
    /// it reaches here (the interpreter binds a step's operands at dispatch), so this
    /// only ever anchors a real path.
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

    #[test]
    fn resolve_path_anchors_relative_to_working_dir() {
        let c = ctx();
        assert_eq!(c.resolve_path("plan.md"), Path::new("/work/plan.md"));
    }

    #[test]
    fn resolve_path_anchors_dot_afkd_literally_not_to_scratch() {
        // `.afkd` is afkd's runtime dir name, not a scratch shorthand: a
        // relative `.afkd/...` path anchors to the working dir verbatim — it is
        // NOT rewritten to the scratch directory.
        let c = ctx();
        assert_eq!(
            c.resolve_path(".afkd/note.txt"),
            Path::new("/work/.afkd/note.txt")
        );
    }

    #[test]
    fn resolve_path_leaves_literal_home_afkd_substring_untouched() {
        // A user-written absolute path mentioning `.afkd` stays exactly as
        // written (no scratch substitution anywhere in the string).
        let c = ctx();
        assert_eq!(
            c.resolve_path("/home/u/.config/afkd/afkd.conf"),
            Path::new("/home/u/.config/afkd/afkd.conf")
        );
    }

    #[test]
    fn resolve_path_leaves_a_dollar_var_literal_never_expands_it() {
        // The run-time half of the "afkd expands nothing in `$`" policy (ADR-0057
        // reverted): a `$VAR` in a path operand is anchored verbatim, not
        // substituted against the env. `$AFKD_SCRATCH_DIR` reaches the fs as the
        // literal four-token component it was written as. A future "expand `$`
        // everywhere" pass MUST make this fail.
        let c = ctx();
        assert_eq!(
            c.resolve_path("$AFKD_SCRATCH_DIR/x"),
            Path::new("/work/$AFKD_SCRATCH_DIR/x")
        );
    }

    #[test]
    fn new_context_carries_a_fresh_unflipped_stop() {
        // The default stop is reachable and not flipped: a step can observe it
        // without ever having to handle an absent token.
        assert!(!ctx().stop.is_stopped());
    }

    #[test]
    fn with_stop_shares_the_runs_token() {
        // Stamping the run's stop makes the context observe a later flip: this is
        // exactly how a trigger routes the supervisor's stop into the run.
        let stop = StopToken::new();
        let c = ctx().with_stop(stop.clone());
        assert!(!c.stop.is_stopped());
        stop.stop();
        assert!(c.stop.is_stopped(), "the context sees the run's stop flip");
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

    #[test]
    fn new_context_carries_a_noop_report() {
        // The default report handle is reachable and inert: a step always has a
        // handle to call and a `{:?}` of the context still formats (the hand Debug
        // impl on ReportHandle keeps the RunContext derive compiling).
        let c = ctx();
        c.report.run_started(); // a no-op: does not panic, records nothing
        let shown = format!("{c:?}");
        assert!(shown.contains("report"));
    }

    #[test]
    fn with_report_survives_the_other_builders() {
        // A stamped report handle propagates through the `..self.clone()` builders
        // (with_stop / with_pushed_sandbox) for free: the field is carried forward
        // exactly as `working_dir`/`sandbox` are.
        use crate::testutil::RecordingReporter;
        let rec = RecordingReporter::shared();
        let c = ctx()
            .with_report(rec.handle("svc"))
            .with_stop(StopToken::new())
            .with_pushed_sandbox(SandboxPolicy::new(afkd_config::SettingsTree::default()));
        c.report.run_started();
        assert_eq!(rec.snapshot(), vec!["run_started:svc".to_string()]);
    }

    #[test]
    fn with_trace_and_node_survive_the_other_builders() {
        // A stamped trace handle and the current node id propagate through the
        // `..self.clone()` builders for free (ADR-0068 decision 3): a step deep inside an
        // `in_sandbox` body still emits against the service's sink, and its opened nodes
        // parent onto the carried `trace_node`.
        use crate::trace::{NodeKind, TraceEvent, TraceHandle, TraceSink};
        use std::sync::{Arc, Mutex};
        struct Rec(Mutex<Vec<TraceEvent>>);
        impl TraceSink for Rec {
            fn emit(&self, ev: TraceEvent) {
                self.0.lock().unwrap().push(ev);
            }
        }
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        let c = ctx()
            .with_trace(TraceHandle::new(
                Arc::clone(&rec) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(crate::logclock::EpochLogClock),
            ))
            .with_node(7)
            .with_stop(StopToken::new())
            .with_pushed_sandbox(SandboxPolicy::new(afkd_config::SettingsTree::default()));
        assert_eq!(
            c.trace_node,
            Some(7),
            "the current node survives the builders"
        );
        c.trace
            .opened(c.trace_node, NodeKind::Cmd, "true".into(), String::new());
        assert!(matches!(
            &rec.0.lock().unwrap()[0],
            TraceEvent::Opened { node, .. } if node.parent == Some(7)
        ));
    }

    #[test]
    fn new_context_carries_a_noop_trace_at_the_root() {
        // The default trace handle is reachable and inert, the current node is `None` (a
        // top-level step opens a root node), and the hand `Debug` prints both fields.
        let c = ctx();
        assert!(c.trace_node.is_none());
        // A no-op: does not panic, records nothing.
        c.trace
            .opened(None, crate::trace::NodeKind::Cmd, "x".into(), String::new());
        let shown = format!("{c:?}");
        assert!(shown.contains("trace"), "{shown}");
        assert!(shown.contains("trace_node"), "{shown}");
    }

    #[test]
    fn new_context_carries_a_detached_control_and_no_service() {
        // The write-side mirror of `new_context_carries_a_noop_report`: the default
        // handle is reachable and inert, there is no `self` to resolve outside a
        // supervised service, and the hand `Debug` prints both fields.
        let c = ctx();
        assert!(c.service.is_none());
        // Detached, in the spelling a `wait true` step sees it: no supervisor to resolve
        // the request, so there is no waiter to hand back.
        assert!(c
            .control
            .send_awaiting(crate::control::ServiceControl::Stop("svc".into()), &c.stop)
            .is_none());
        // A no-op: does not panic, reaches no supervisor.
        c.control
            .send(crate::control::ServiceControl::Stop("svc".into()));
        let shown = format!("{c:?}");
        assert!(shown.contains("control"), "{shown}");
        assert!(shown.contains("service"), "{shown}");
    }

    #[test]
    fn with_control_and_with_service_survive_the_other_builders() {
        // A stamped control handle + identity propagate through the `..self.clone()`
        // builders exactly as `report` does — so a step deep inside an `in_sandbox` body
        // still reaches the supervisor and still knows which service it is.
        use crate::control::{control_channel, ControlHandle, ServiceControl};
        let (sender, rx) = control_channel();
        let c = ctx()
            .with_control(ControlHandle::new(sender))
            .with_service("svc")
            .with_stop(StopToken::new())
            .with_pushed_sandbox(SandboxPolicy::new(afkd_config::SettingsTree::default()));

        assert_eq!(c.service.as_deref(), Some("svc"));
        c.control.send(ServiceControl::Restart {
            name: c.service.clone().unwrap(),
        });
        assert!(
            matches!(rx.recv().unwrap().command, ServiceControl::Restart { name } if name == "svc")
        );
    }

    #[test]
    fn a_run_token_covers_itself_and_its_branches_only() {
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
    fn branch_tokens_nest() {
        let token = RunToken::new("run1").branch(1).branch(3);
        assert_eq!(token.as_str(), "run1+1+3");
    }

    #[test]
    fn branch_tokens_are_unique_across_clones_of_one_run() {
        // Every clone shares the run's counter, a branch's own context included, so a
        // later slot or a nested `parallel` never reuses a number.
        let c = ctx();
        let first = c.next_branch_token();
        let second = c.with_node(7).next_branch_token();
        let nested = c.with_run_token(second.clone()).next_branch_token();
        assert_eq!(
            [first.as_str(), second.as_str(), nested.as_str()],
            ["run1+1", "run1+2", "run1+2+3"]
        );
        assert_eq!(ctx().next_branch_token().as_str(), "run1+1");
    }

    #[test]
    fn resolve_path_keeps_absolute() {
        let c = ctx();
        assert_eq!(c.resolve_path("/etc/hosts"), Path::new("/etc/hosts"));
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
}
