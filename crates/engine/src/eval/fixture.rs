//! The interpreter over test doubles, for the tests that drive one leaf directly — a
//! send, a scope, an `fs` write, a sleep, an `afkd.*` control — rather than a loaded
//! program (`eval/tests.rs`'s harness): what its narration and trace node are, and which
//! seam it reached.

use std::sync::{Arc, Mutex, PoisonError};

use afkd_lang::{Agent, Workflow};

use afkd_lang::QueuePriority;

use super::Interpreter;
use crate::context::{RunContext, RunToken};
use crate::log::{CapturedOutput, LogSink};
use crate::logclock::EpochLogClock;
use crate::queue::QueueRegistry;
use crate::sandbox::SandboxPolicy;
use crate::skills::SkillPrep;
use crate::testutil::{
    FakeClock, FakeHost, FakeHttp, FakeRandom, FakeUnixClock, MockCommands, MockFs,
    MockProcessGroups, MockWorktrees, RecordingSink, RecordingWorker, Tick,
};
use crate::trace::{TraceEvent, TraceHandle, TraceSink};
use crate::worker::Worker;

/// The bare run context a leaf runs in: `/work`, `/scratch/run1`, run token `run1`.
pub(super) fn ctx() -> RunContext {
    RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
}

/// The doubles and registries an interpreter borrows, owned in one place.
pub(super) struct Parts {
    pub(super) worker: RecordingWorker,
    pub(super) commands: MockCommands,
    pub(super) fs: MockFs,
    pub(super) worktrees: MockWorktrees,
    pub(super) process: MockProcessGroups,
    pub(super) clock: FakeClock,
    pub(super) unix: FakeUnixClock,
    pub(super) host: FakeHost,
    pub(super) random: FakeRandom,
    pub(super) http: FakeHttp,
    pub(super) procs: Vec<Workflow>,
    pub(super) agents: Vec<Agent>,
    pub(super) sandboxes: Vec<(String, SandboxPolicy)>,
    pub(super) skill_prep: SkillPrep,
    /// The lanes a `with queue(…)` block takes its place on; `None`, as outside the daemon,
    /// unless a test wires them.
    pub(super) lanes: Option<Arc<QueueRegistry>>,
}

impl Parts {
    /// An empty clock script: every `wait` yields `Tick::UntilStop`, which blocks
    /// until the stop flips. Fine for the leaves that never wait; the ones that do
    /// (`sleep_for`, an awaited lifecycle) script their own ticks via
    /// [`Parts::with_ticks`].
    pub(super) fn new() -> Self {
        Self::with_ticks([])
    }

    pub(super) fn with_ticks(ticks: impl IntoIterator<Item = Tick>) -> Self {
        Self {
            worker: RecordingWorker::new(),
            commands: MockCommands::new(),
            fs: MockFs::new(),
            worktrees: MockWorktrees::new(),
            process: MockProcessGroups::new(),
            clock: FakeClock::new(ticks),
            unix: FakeUnixClock::default(),
            host: FakeHost::default(),
            random: FakeRandom::default(),
            http: FakeHttp::default(),
            procs: Vec::new(),
            agents: Vec::new(),
            sandboxes: Vec::new(),
            // Empty: no roots, no kinds ⇒ skill staging is a no-op (ADR-0017).
            skill_prep: SkillPrep::default(),
            lanes: None,
        }
    }

    /// The interpreter over these parts.
    pub(super) fn interp(&self) -> Interpreter<'_> {
        self.interp_with(&self.worker)
    }

    /// [`Self::interp`] with `worker` in place of the mock worker — for a send whose
    /// worker has to act (block past a deadline, capture its task).
    pub(super) fn interp_with<'a>(&'a self, worker: &'a (dyn Worker + Sync)) -> Interpreter<'a> {
        let interp = Interpreter::new(
            worker,
            &self.commands,
            &self.fs,
            &self.worktrees,
            &self.procs,
            &self.agents,
            &self.process,
            &self.clock,
            &self.unix,
            &self.host,
            &self.random,
            &self.http,
            &self.sandboxes,
            &self.skill_prep,
        );
        match &self.lanes {
            Some(lanes) => interp.with_lanes(lanes, QueuePriority::Normal),
            None => interp,
        }
    }

    /// Runs `f` against a context carrying a recording narration channel, returning
    /// every captured narration line, each still wearing the `[svc] ` prefix
    /// `CapturedOutput::emit` frames it with.
    pub(super) fn narrated(&self, f: impl FnOnce(&Interpreter<'_>, &RunContext)) -> Vec<String> {
        let captured = RecordingSink::shared();
        let c = ctx().with_narration(Some(CapturedOutput {
            sink: Arc::clone(&captured) as Arc<dyn LogSink>,
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
            level: crate::narrate::NarrationLevel::Every,
        }));
        f(&self.interp(), &c);
        captured.trimmed()
    }

    /// Runs `f` against a context carrying a recording [`TraceSink`], returning every
    /// emitted [`TraceEvent`].
    pub(super) fn traced(&self, f: impl FnOnce(&Interpreter<'_>, &RunContext)) -> Vec<TraceEvent> {
        let (c, rec) = traced_ctx();
        f(&self.interp(), &c);
        let events = rec.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.clone()
    }
}

/// [`ctx`] carrying a recording trace sink, and the sink.
pub(super) fn traced_ctx() -> (RunContext, Arc<RecordingTrace>) {
    let rec = Arc::new(RecordingTrace(Mutex::new(Vec::new())));
    let c = ctx().with_trace(TraceHandle::new(
        Arc::clone(&rec) as Arc<dyn TraceSink>,
        "svc",
        Arc::new(EpochLogClock),
    ));
    (c, rec)
}

/// A recording [`TraceSink`]: every emitted event lands in a shared `Vec`.
pub(super) struct RecordingTrace(pub(super) Mutex<Vec<TraceEvent>>);

impl TraceSink for RecordingTrace {
    fn emit(&self, ev: TraceEvent) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ev);
    }
}
