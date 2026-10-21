//! The worker seam: the [`Worker`] trait, the task/outcome value types it
//! exchanges with the orchestrator, and a [`WorkerError`].
//!
//! This module owns no process concerns: a `Worker` is handed a [`WorkerTask`]
//! (a generic, vendor-blind value) and returns a [`RunOutcome`] classifying how
//! the run ended. The real launcher that shells out to a worker CLI spawns
//! processes and owns a process group, so it lives in a vendor provider crate
//! (ADR-0005 decision 2 / ADR-0006 §3) — **not here**. This module keeps only
//! the trait and the value types, so the pure seam stays free of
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
    /// by [`WorkerTask::session_key`], which both providers' `session` derivations
    /// call, to resolve an `@{run:thread}` key.
    pub claim: Option<String>,
    /// The name of the **service** this run executes under (ADR-0067), carried per-run
    /// from [`RunContext::service`](crate::context::RunContext::service). `None` outside
    /// a supervised service (a bare `run_workflow`/`load`/`doctor`). A vendor-blind run
    /// fact — the engine names no session id — read by both providers' `session`
    /// derivations as the first component of the `<service>/<agent>/<key>` id input, so
    /// two services grooming the same unit never share one conversation.
    pub service_name: Option<String>,
    /// The conversation key a v2 session value names (lang-v2 §9.5), already resolved:
    /// it wins over the agent's `session` setting, and a provider folds it with the
    /// service and agent names exactly as it folds a resolved setting key. `None` for a
    /// plain send, which the setting governs.
    pub session: Option<String>,
}

impl WorkerTask {
    /// Build a task for the agent named `agent_name` of kind `worker_kind`, with
    /// `prompt`, running in `working_dir`, and every per-run fact at its default — no
    /// token, environment, grant, sandbox or seam; a caller sets the ones it has with
    /// struct-update syntax.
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

    /// The conversation key this run continues (ADR-0067): [`Self::session`] when the
    /// task was sent on a session value, else the agent's `session` `setting` with every
    /// `@{run:thread}` substituted by [`Self::claim`]. A constant key passes through
    /// unchanged. `None` — a cold start — when there is no setting, or when the setting
    /// names `@{run:thread}` but the run carries no claim: the keyless-gate makes that
    /// unreachable in a valid config, but a key must never be built over an empty claim,
    /// which would collide every claimless run onto one conversation. Each provider then
    /// folds the key with the service and agent names its own way.
    pub fn session_key(&self, setting: Option<&str>) -> Option<String> {
        if let Some(key) = &self.session {
            return Some(key.clone());
        }
        let raw = setting?;
        if !raw.contains(crate::run_ref::THREAD_REF) {
            return Some(raw.to_string());
        }
        Some(raw.replace(crate::run_ref::THREAD_REF, self.claim.as_deref()?))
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
    /// A scripted test worker (`testutil::RecordingWorker`) ran out of scripted
    /// outcomes.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::RecordingWorker;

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
            PathBuf::from("/home/u/.local/state/afkd/runs/afkd.selfdev/260721-070037-card-1");
        let store = PathBuf::from("/home/u/git/afkd/.git");
        let task = WorkerTask {
            granted_dirs: vec![store.clone()],
            scratch_dir: Some(scratch.clone()),
            ..sample_task()
        };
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
        let task = WorkerTask {
            granted_dirs: vec![store.clone()],
            ..sample_task()
        };
        assert_eq!(task.add_dir_paths(), vec![store]);
        assert!(sample_task().add_dir_paths().is_empty());
    }

    /// A task carrying `claim`, resolving the `session` `setting` against it.
    fn session_key(setting: Option<&str>, claim: Option<&str>) -> Option<String> {
        WorkerTask {
            claim: claim.map(str::to_string),
            ..sample_task()
        }
        .session_key(setting)
    }

    #[test]
    fn session_key_substitutes_the_claim() {
        // Realistic shapes an afkd fire produces: a bare reference, one embedded in a
        // larger key, one repeated, a unicode/wide claim, a claim carrying the `/` and
        // `#` forge unit keys do, and an empty claim (substituted, not refused).
        for (raw, claim, want) in [
            ("@{run:thread}", "card-1OW0pvbF", "card-1OW0pvbF"),
            (
                "groom-@{run:thread}",
                "card-1OW0pvbF",
                "groom-card-1OW0pvbF",
            ),
            (
                "@{run:thread}/@{run:thread}",
                "card-1OW0pvbF",
                "card-1OW0pvbF/card-1OW0pvbF",
            ),
            ("@{run:thread}", "デプロイ 案件 #12", "デプロイ 案件 #12"),
            (
                "review-@{run:thread}",
                "afkd-sh/afkd#472",
                "review-afkd-sh/afkd#472",
            ),
            ("@{run:thread}", "", ""),
        ] {
            assert_eq!(
                session_key(Some(raw), Some(claim)).as_deref(),
                Some(want),
                "`session {raw:?}` with claim {claim:?}",
            );
        }
    }

    #[test]
    fn session_key_passes_a_constant_through() {
        assert_eq!(session_key(Some("digest"), None).as_deref(), Some("digest"));
        assert_eq!(
            session_key(Some("digest"), Some("card-42")).as_deref(),
            Some("digest")
        );
        // Lookalikes are literal text, not the reference: a near-miss key and another
        // `@{run:…}` key pass through untouched.
        assert_eq!(
            session_key(Some("@{run:threads}"), Some("card-1")).as_deref(),
            Some("@{run:threads}")
        );
        assert_eq!(
            session_key(Some("literal @{run:scratch_dir}"), Some("card-1")).as_deref(),
            Some("literal @{run:scratch_dir}")
        );
    }

    #[test]
    fn session_key_without_a_claim_is_the_cold_start_fallback() {
        // `@{run:thread}` named but no claim present ⇒ `None` (run cold), never a key
        // over an empty claim; no setting at all is a cold start too.
        assert_eq!(session_key(Some("@{run:thread}"), None), None);
        assert_eq!(session_key(Some("groom-@{run:thread}"), None), None);
        assert_eq!(session_key(None, Some("card-42")), None);
    }

    #[test]
    fn a_session_value_wins_over_the_setting() {
        // A send on a session value (lang-v2 §9.5) names its key already resolved: it
        // is taken as is, over the setting and whether or not the run has a claim.
        let task = WorkerTask {
            session: Some("review-7".into()),
            ..sample_task()
        };
        assert_eq!(
            task.session_key(Some("groom-@{run:thread}")).as_deref(),
            Some("review-7")
        );
        assert_eq!(task.session_key(None).as_deref(), Some("review-7"));
    }

    #[test]
    fn mock_replays_scripted_outcomes_in_order() {
        let mock = RecordingWorker::new();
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
        let mock = RecordingWorker::new();
        mock.push(RunOutcome::NoReply);
        assert_eq!(mock.run(&sample_task()).unwrap(), RunOutcome::NoReply);
    }

    #[test]
    fn mock_can_script_an_error() {
        let mock = RecordingWorker::new();
        mock.push_error(WorkerError::MockExhausted);
        assert!(matches!(
            mock.run(&sample_task()),
            Err(WorkerError::MockExhausted)
        ));
    }

    #[test]
    fn mock_without_script_is_exhausted() {
        let mock = RecordingWorker::new();
        assert!(matches!(
            mock.run(&sample_task()),
            Err(WorkerError::MockExhausted)
        ));
    }
}
