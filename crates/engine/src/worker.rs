//! The worker seam: the [`Worker`] trait and the value types it exchanges with the
//! interpreter. The real launchers spawn processes, so they live in vendor provider
//! crates; this module keeps only the trait and its values, free of process concerns.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_lang::{Agent, ReplyShape, Value};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::context::RunContext;
use crate::inbox::Inbox;
use crate::log::CapturedOutput;
use crate::sandbox::SandboxStack;
use crate::tools::ToolMount;
use crate::trace::TraceHandle;

/// One unit of work handed to a [`Worker`]: the agent, the resolved prompt and the
/// per-run facts a launcher needs, never a vendor flag. The vendor settings reached the
/// provider at construction, not through the task, but for an agent a local's call made
/// as its code ran or a call set settings of, which only the task carries
/// ([`made`](Self::made)). `Debug` is hand-written because an `extra_env` value may carry a
/// credential.
#[derive(Clone)]
#[cfg_attr(any(test, feature = "testutil"), derive(PartialEq, Eq))]
pub struct WorkerTask {
    /// The name of the agent this unit of work runs, which the provider keys its
    /// configuration by.
    pub agent_name: String,
    /// The launcher kind routing this task to its worker provider.
    pub worker_kind: String,
    /// The fully resolved prompt text handed to the agent.
    pub prompt: String,
    /// The directory the work runs in.
    pub working_dir: PathBuf,
    /// The run token, which a launcher keys its process groups by; a `parallel` branch's
    /// derived `<run>+<n>` inside one.
    pub run_token: String,
    /// Environment values merged on top of the child's environment, winning a name clash.
    pub extra_env: BTreeMap<String, String>,
    /// The structural directories a confining backend binds read-write beyond
    /// `working_dir`: a worktree body's backing store. Deliberately not the scratch dir,
    /// which a sandbox reaches only by naming it.
    pub granted_dirs: Vec<PathBuf>,
    /// The per-run scratch directory, an agent-reachability fact rather than a bind: a
    /// provider permits its CLI to touch it even on an unconfined run, while a confining
    /// backend binds it only when the policy names it.
    pub scratch_dir: Option<PathBuf>,
    /// Subpaths of a `granted_dir` forced back to read-only, such as a worktree store's
    /// escape vectors.
    pub read_only_carveouts: Vec<PathBuf>,
    /// Paths a confining backend binds read-only where no grant of the policy reaches them,
    /// such as the program that serves the agent's tools.
    pub read_only_paths: Vec<PathBuf>,
    /// Where the engine staged this agent's skills under scratch, or `None`. A skills-aware
    /// provider points its CLI at it; the engine names no plugin layout or launch flag.
    pub skill_staging_dir: Option<PathBuf>,
    /// The confinement stack applied to this task's spawn, outermost first; empty means
    /// unsandboxed.
    pub sandbox: SandboxStack,
    /// The run-context map a deferred `@{run:KEY}` policy path late-binds against, kept apart
    /// from `extra_env` so a child-env override cannot move it.
    pub sandbox_context: BTreeMap<String, String>,
    /// Where this run's stdout/stderr is streamed, with the service prefix; `None` headless.
    /// Per-run because one shared worker cannot hold a per-service sink.
    pub log_capture: Option<CapturedOutput>,
    /// The run's trace handle, which a provider decoding its child's events uses to project
    /// each tool call into a node from the same id allocator.
    pub trace: Option<TraceHandle>,
    /// The enclosing `Agent` node a projected tool node parents onto.
    pub trace_parent: Option<u64>,
    /// The run's inbox, for a provider to deliver mid-run messages into the live
    /// conversation if its CLI can.
    pub inbox: Inbox,
    /// The run's stable claim, which [`WorkerTask::session_key`] resolves an
    /// `@{run:thread}` key against.
    pub claim: Option<String>,
    /// The service this run executes under, the first component of the
    /// `<service>/<agent>/<key>` session input, so two services grooming one unit never share
    /// a conversation.
    pub service_name: Option<String>,
    /// The conversation key a session value names, which wins over the agent's `session`
    /// setting; `None` for a plain send.
    pub session: Option<String>,
    /// The shape the reply is decoded into, which the call names in brackets, `ask critic[T](…)`
    /// (reference §7.4), and a provider whose CLI takes a JSON schema hands on; `None` for
    /// text.
    pub reply: Option<ReplyShape>,
    /// The whole agent when a local's call made it as its code ran,
    /// `writer := claude.agent(model=m)` (reference §7.1), or when a call runs it with its own
    /// `timeout`, `model` or `effort`, `ask critic(prompt, model="opus")` (§7.3): its settings,
    /// which the provider reads in place of the ones it was built with for
    /// [`agent_name`](Self::agent_name). `None` for a declared agent as it is declared.
    pub made: Option<Arc<Agent>>,
    /// The server of the procs the agent may call as tools in this run (reference §7.6), as
    /// its CLI starts it; `None` for an agent given none.
    pub tools: Option<ToolMount>,
}

impl std::fmt::Debug for WorkerTask {
    /// Prints every field, and `extra_env`'s names without their values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerTask")
            .field("agent_name", &self.agent_name)
            .field("worker_kind", &self.worker_kind)
            .field("prompt", &self.prompt)
            .field("working_dir", &self.working_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env.keys())
            .field("granted_dirs", &self.granted_dirs)
            .field("scratch_dir", &self.scratch_dir)
            .field("read_only_carveouts", &self.read_only_carveouts)
            .field("read_only_paths", &self.read_only_paths)
            .field("skill_staging_dir", &self.skill_staging_dir)
            .field("sandbox", &self.sandbox)
            .field("sandbox_context", &self.sandbox_context)
            .field("log_capture", &self.log_capture)
            .field("trace", &self.trace)
            .field("trace_parent", &self.trace_parent)
            .field("inbox", &self.inbox)
            .field("claim", &self.claim)
            .field("service_name", &self.service_name)
            .field("session", &self.session)
            .field("reply", &self.reply)
            .field("made", &self.made)
            .field("tools", &self.tools)
            .finish()
    }
}

impl WorkerTask {
    /// Builds a task for the agent `agent_name` of kind `worker_kind`, with every per-run
    /// fact at its default; a caller sets the ones it has with struct-update syntax.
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
            read_only_paths: Vec::new(),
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
            reply: None,
            made: None,
            tools: None,
        }
    }

    /// The directories the agent is permitted to reach: the scratch dir, then
    /// [`Self::granted_dirs`]. Wider than the bind set, because the flag must hold on an
    /// unconfined run, which reads no policy. A sandbox from a loaded config binds the scratch
    /// dir read-write anyway (reference §8.1, ADR-0011 §4.3), so the flag and the namespace
    /// agree for every sandbox a user can write.
    #[must_use]
    pub fn add_dir_paths(&self) -> Vec<PathBuf> {
        self.scratch_dir
            .iter()
            .cloned()
            .chain(self.granted_dirs.iter().cloned())
            .collect()
    }

    /// The conversation key this run continues: [`Self::session`], else the agent's setting
    /// with `@{run:thread}` replaced by [`Self::claim`]. `None` on a cold start, and never a
    /// key built over a missing claim, which would collide every claimless run onto one
    /// conversation.
    #[must_use]
    pub fn session_key(&self, setting: Option<&str>) -> Option<String> {
        if let Some(key) = &self.session {
            return Some(key.clone());
        }
        let raw = setting?;
        if !raw.contains(crate::run_ref::THREAD_REF) {
            return Some(raw.to_owned());
        }
        Some(raw.replace(crate::run_ref::THREAD_REF, self.claim.as_deref()?))
    }
}

/// How a [`WorkerTask`] run ended. Only `Finished` lets a send succeed, and it means only
/// that the run completed under its own power, not that the task succeeded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RunOutcome {
    /// The run completed under its own power, with the usage its envelope confirmed and what
    /// a reply reads.
    Finished {
        /// The number of agent turns, when the envelope reported it.
        turns: Option<u32>,
        /// The run cost in USD, when the envelope reported it.
        cost: Option<f64>,
        /// The total tokens consumed, input, output and cache, when reported.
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
    /// The run stopped short under a provider-specific bound, such as a turn limit.
    Unfinished,
    /// The provider produced no usable reply.
    NoReply {
        /// Why, in the provider's own words, when it gave a reason.
        reason: Option<String>,
    },
    /// The run ended without a reply that fits the schema it was handed, either after the
    /// provider's own retries or because the agent answered in text instead, with the usage
    /// its envelope confirmed.
    Unfit {
        /// The number of agent turns, when the envelope reported it.
        turns: Option<u32>,
        /// The run cost in USD, when the envelope reported it.
        cost: Option<f64>,
        /// The total tokens consumed, when reported.
        tokens: Option<u64>,
        /// The id of the conversation the run resumed or created; `None` on a cold start.
        session: Option<String>,
        /// What the agent answered in text instead of a reply in the schema, verbatim; `None`
        /// when it gave up fitting one.
        text: Option<String>,
    },
    /// The engine's per-agent deadline fired and the worker's process group was killed.
    CutShort,
    /// The run reported success with background work still pending, which the provider
    /// killed with the run.
    Abandoned {
        /// How many background tasks were still pending at the final result.
        pending: u32,
    },
}

impl RunOutcome {
    /// A [`RunOutcome::Finished`] with every field empty, for the call sites that only care
    /// that a run finished.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn finished() -> Self {
        Self::Finished {
            turns: None,
            cost: None,
            tokens: None,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        }
    }

    /// A [`RunOutcome::NoReply`] with no reason, for a run whose provider gave none.
    #[must_use]
    pub fn no_reply() -> Self {
        Self::NoReply { reason: None }
    }
}

/// A fault raised while a [`Worker`] runs a task.
#[derive(Debug, Error, Serialize, Deserialize)]
pub enum WorkerError {
    /// A scripted test worker ran out of scripted outcomes.
    #[error("mock worker has no scripted outcome left for this task")]
    MockExhausted,
    /// The provider routed for this task exists but cannot serve it on this build. The
    /// wiring composes the whole sentence; the engine names no vendor.
    #[error("{0}")]
    Unavailable(String),
    /// The provider could not set the task's run up, as a whole sentence: a reply schema
    /// it could not write.
    #[error("{0}")]
    Prepare(String),
}

/// Runs a [`WorkerTask`], producing a [`RunOutcome`] or a [`WorkerError`]. Synchronous:
/// threads and channels coordinate concurrency above it. A worker that needs a host
/// tool also implements [`DeclaresHostNeeds`](crate::readiness::DeclaresHostNeeds),
/// read at construction, never through this seam.
pub trait Worker {
    /// Runs one unit of work.
    ///
    /// # Errors
    ///
    /// Returns [`WorkerError::Unavailable`] when the provider routed for the task cannot serve it
    /// on this build, and [`WorkerError::MockExhausted`] when a scripted test worker has no outcome
    /// left.
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError>;

    /// [`run`](Self::run) for a task a jailed body sent over its channel: `task` is what the
    /// body wrote and cannot be trusted, `record` is the daemon's own record of the scope the
    /// body runs in, and `tools_dir` the directory of a tool server this daemon has open for
    /// the task, if the task's mount is one. A worker that starts processes overrides this to
    /// run the task under `record`'s policy, narrowed by what the task asks for, with only the
    /// paths the record and `tools_dir` admit; the default has nothing to check and runs the
    /// task as sent, as a double that starts no process needs.
    ///
    /// # Errors
    ///
    /// As [`run`](Self::run), and [`WorkerError::Prepare`] for a task the record does not
    /// allow.
    fn run_jailed(
        &self,
        task: &WorkerTask,
        record: &RunContext,
        tools_dir: Option<&Path>,
    ) -> Result<RunOutcome, WorkerError> {
        let _ = (record, tools_dir);
        self.run(task)
    }

    /// The reply fields `worker_kind` declares, each at its type's zero, which a finished
    /// send's reply starts from before the fields the run reported. Empty for every
    /// compiled-in kind, and for a kind that declares none.
    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, Value> {
        let _ = worker_kind;
        BTreeMap::new()
    }

    /// Whether a run of `worker_kind` has to happen in the daemon's own process: a plugin's
    /// worker, whose child the daemon holds. `false` for every compiled-in kind, which runs
    /// wherever the code that sends does.
    fn runs_in_daemon(&self, worker_kind: &str) -> bool {
        let _ = worker_kind;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task() -> WorkerTask {
        WorkerTask::new("planner", "test-worker", "do it", ".")
    }

    /// A worker that overrides nothing runs wherever its code does: not in the daemon.
    #[test]
    fn a_minimal_worker_does_not_run_in_the_daemon() {
        struct Minimal;
        impl Worker for Minimal {
            fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                Ok(RunOutcome::finished())
            }
        }
        assert!(!Minimal.runs_in_daemon("claude"));
        assert!(!Minimal.runs_in_daemon("@acme/échoer.echoer"));
    }

    /// Each shape of outcome, with unicode text and a reply field, comes back equal from its
    /// JSON.
    #[test]
    fn a_run_outcome_round_trips_through_serde_json() {
        let outcomes = [
            RunOutcome::Finished {
                turns: Some(3),
                cost: Some(0.0123),
                tokens: Some(4_521),
                text: "Fertig ✓ — 完了".to_owned(),
                session: Some("sitzung-é".to_owned()),
                fields: BTreeMap::from([(
                    "zusammenfassung".to_owned(),
                    Value::Str("Größe".to_owned()),
                )]),
            },
            RunOutcome::Unfinished,
            RunOutcome::NoReply {
                reason: Some("keine Antwort 🤷".to_owned()),
            },
            RunOutcome::Unfit {
                turns: None,
                cost: None,
                tokens: Some(9),
                session: None,
                text: Some("plain réponse".to_owned()),
            },
            RunOutcome::CutShort,
            RunOutcome::Abandoned { pending: 2 },
        ];
        for outcome in outcomes {
            let text = serde_json::to_string(&outcome).unwrap();
            assert_eq!(serde_json::from_str::<RunOutcome>(&text).unwrap(), outcome);
        }
    }

    /// The agent-reachable set is deliberately WIDER than the bind set: it leads
    /// with the scratch dir the sandbox binds only when named, then the structural grant;
    /// with no scratch dir (the `None` default) it is the grant unchanged, with no
    /// placeholder entry. Realistic paths: a stamped central run dir and a worktree
    /// backing store, as `eval/agent.rs` builds them.
    #[test]
    fn add_dir_paths_is_scratch_then_the_structural_grant() {
        let scratch =
            PathBuf::from("/home/u/.local/state/afkd/runs/afkd.selfdev/260721-070037-card-1");
        let store = PathBuf::from("/home/u/git/afkd/.git");
        let rows = [
            (
                Some(scratch.clone()),
                vec![store.clone()],
                vec![scratch, store.clone()],
            ),
            (None, vec![store.clone()], vec![store.clone()]),
            (None, vec![], vec![]),
        ];
        for (scratch_dir, granted_dirs, expected) in rows {
            let task = WorkerTask {
                granted_dirs: granted_dirs.clone(),
                scratch_dir: scratch_dir.clone(),
                ..sample_task()
            };
            assert_eq!(task.add_dir_paths(), expected, "{scratch_dir:?}");
            assert_eq!(
                task.granted_dirs, granted_dirs,
                "the bind set stays scratch-free"
            );
        }
    }

    /// The `session` setting resolved against the run's claim, one row per (setting,
    /// claim, session value) → key. `@{run:thread}` substitutes the claim wherever it
    /// appears (an empty claim is substituted, not refused); a constant and a lookalike
    /// pass through as literal text; a named reference with no claim, or no setting, is
    /// the cold-start `None`; and a session value (reference §7.5) names its key already
    /// resolved, so it wins over the setting and the claim.
    #[test]
    fn session_key_resolves_claim_constant_and_override() {
        type Row = (
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        let rows: &[Row] = &[
            (
                Some("@{run:thread}"),
                Some("card-1OW0pvbF"),
                None,
                Some("card-1OW0pvbF"),
            ),
            (
                Some("groom-@{run:thread}"),
                Some("card-1OW0pvbF"),
                None,
                Some("groom-card-1OW0pvbF"),
            ),
            (
                Some("@{run:thread}/@{run:thread}"),
                Some("card-1OW0pvbF"),
                None,
                Some("card-1OW0pvbF/card-1OW0pvbF"),
            ),
            (
                Some("@{run:thread}"),
                Some("デプロイ 案件 #12"),
                None,
                Some("デプロイ 案件 #12"),
            ),
            (
                Some("review-@{run:thread}"),
                Some("afkd-sh/afkd#472"),
                None,
                Some("review-afkd-sh/afkd#472"),
            ),
            (Some("@{run:thread}"), Some(""), None, Some("")),
            (Some("digest"), None, None, Some("digest")),
            (Some("digest"), Some("card-42"), None, Some("digest")),
            (
                Some("@{run:threads}"),
                Some("card-1"),
                None,
                Some("@{run:threads}"),
            ),
            (
                Some("literal @{run:scratch_dir}"),
                Some("card-1"),
                None,
                Some("literal @{run:scratch_dir}"),
            ),
            (Some("@{run:thread}"), None, None, None),
            (Some("groom-@{run:thread}"), None, None, None),
            (None, Some("card-42"), None, None),
            (
                Some("groom-@{run:thread}"),
                Some("card-42"),
                Some("review-7"),
                Some("review-7"),
            ),
            (None, None, Some("review-7"), Some("review-7")),
        ];
        for (setting, claim, session, expected) in rows {
            let task = WorkerTask {
                claim: claim.map(str::to_owned),
                session: session.map(str::to_owned),
                ..sample_task()
            };
            assert_eq!(
                task.session_key(*setting).as_deref(),
                *expected,
                "setting {setting:?}, claim {claim:?}, session {session:?}"
            );
        }
    }

    #[test]
    fn debug_names_the_extra_env_without_its_values() {
        let mut task = sample_task();
        task.extra_env
            .insert("LINEAR_TOKEN".into(), "lin_api_9fQ2vX7tR4kLmN8pZ3wY".into());
        let printed = format!("{task:?}");
        assert!(printed.contains("\"LINEAR_TOKEN\""), "{printed}");
        assert!(
            !printed.contains("lin_api_9fQ2vX7tR4kLmN8pZ3wY"),
            "{printed}"
        );
    }
}
