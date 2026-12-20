//! The run-trace seam: a fire-and-forget [`TraceSink`] the interpreter drives so an
//! attached front-end can rebuild a run's tree with per-node status, duration, cost and
//! output size (ADR-0068). It is separate from the [`Reporter`](crate::report::Reporter)
//! because the two have different loss classes: service state must arrive, while trace
//! nodes are high-volume and loss-tolerant.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::logclock::{EpochLogClock, LogClock, StampTime};
use crate::narrate::{Narration, Narrator};
use crate::secret::Mask;

/// One node in a run tree: its identity, its place in the tree and the facts known when
/// it opens; the outcome rides [`TraceEvent::Closed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceNode {
    /// The node's per-service monotonic id.
    pub id: u64,
    /// The id of the enclosing node, or `None` for a run's root node.
    pub parent: Option<u64>,
    /// Which kind of step this node represents.
    pub kind: NodeKind,
    /// The node's headline label, such as the command line or the agent name.
    pub label: String,
    /// A secondary detail shown after the label, such as an agent's prompt's first line; may
    /// be empty.
    pub detail: String,
}

/// The vendor-blind kind of a trace node. `Tool` is opened only by a provider's
/// projection of its tool calls, never by the interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    /// A proc call.
    Workflow,
    /// An agent send.
    Agent,
    /// A `$` line or `sh` call.
    Cmd,
    /// A provider tool call.
    Tool,
    /// A sandbox scope.
    Sandbox,
    /// A worktree scope.
    Worktree,
    /// A `with queue(…)` block holding its place on a lane.
    Queue,
    /// A `with queue(…)` block's wait for a place on a lane, opened only when it waits.
    QueueWait,
    /// A `with unqueue(…)` block, which gives back the run's place on a lane for its extent.
    Unqueue,
    /// A guard decision.
    Guard,
    /// A `parallel` block.
    Parallel,
    /// A repeat loop.
    Repeat,
    /// A sleep.
    Sleep,
    /// A filesystem verb.
    Fs,
    /// An afkd control verb.
    Lifecycle,
    /// A request a `net` call sends.
    Http,
    /// A call out of the run's own process: a `git.*` call, or a plugin's action or
    /// withable.
    Call,
}

/// A node's terminal status; `Running` is the transient pre-close status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeStatus {
    /// The step succeeded.
    Ok,
    /// The step faulted.
    Failed,
    /// A guard evaluated false, so its body did not run.
    Skipped,
    /// afkd killed the step's child, as on a send's deadline.
    Killed,
    /// The node is still open (no close observed yet).
    Running,
}

/// A name `trace.jsonl` held that is no node kind or status.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown trace node name `{0}`")]
pub struct ParseNodeNameError(pub String);

impl NodeKind {
    /// The name the kind is written as in `trace.jsonl` and read back by its `FromStr`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workflow => "workflow",
            Self::Agent => "agent",
            Self::Cmd => "cmd",
            Self::Tool => "tool",
            Self::Sandbox => "sandbox",
            Self::Worktree => "worktree",
            Self::Queue => "queue",
            Self::QueueWait => "queue_wait",
            Self::Unqueue => "unqueue",
            Self::Guard => "guard",
            Self::Parallel => "parallel",
            Self::Repeat => "repeat",
            Self::Sleep => "sleep",
            Self::Fs => "fs",
            Self::Lifecycle => "lifecycle",
            Self::Http => "http",
            Self::Call => "call",
        }
    }
}

impl std::str::FromStr for NodeKind {
    type Err = ParseNodeNameError;

    /// Reads a kind from its [`as_str`](NodeKind::as_str) name.
    ///
    /// # Errors
    ///
    /// Returns [`ParseNodeNameError`] for a name that `as_str` never gives.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "workflow" => Ok(Self::Workflow),
            "agent" => Ok(Self::Agent),
            "cmd" => Ok(Self::Cmd),
            "tool" => Ok(Self::Tool),
            "sandbox" => Ok(Self::Sandbox),
            "worktree" => Ok(Self::Worktree),
            "queue" => Ok(Self::Queue),
            "queue_wait" => Ok(Self::QueueWait),
            "unqueue" => Ok(Self::Unqueue),
            "guard" => Ok(Self::Guard),
            "parallel" => Ok(Self::Parallel),
            "repeat" => Ok(Self::Repeat),
            "sleep" => Ok(Self::Sleep),
            "fs" => Ok(Self::Fs),
            "lifecycle" => Ok(Self::Lifecycle),
            "http" => Ok(Self::Http),
            "call" => Ok(Self::Call),
            _ => Err(ParseNodeNameError(s.to_owned())),
        }
    }
}

impl NodeStatus {
    /// The name the status is written as in `trace.jsonl` and read back by its `FromStr`;
    /// `Running` is never written at close.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Killed => "killed",
            Self::Running => "running",
        }
    }
}

impl std::str::FromStr for NodeStatus {
    type Err = ParseNodeNameError;

    /// Reads a status from its [`as_str`](NodeStatus::as_str) name.
    ///
    /// # Errors
    ///
    /// Returns [`ParseNodeNameError`] for a name that `as_str` never gives.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ok" => Ok(Self::Ok),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            "killed" => Ok(Self::Killed),
            "running" => Ok(Self::Running),
            _ => Err(ParseNodeNameError(s.to_owned())),
        }
    }
}

/// The size of a node's output, shown in the tree's `OUT` column; `None` for a node with
/// no output of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutSize {
    /// A line count, stdout and stderr together, since the tree has one `OUT` column and the
    /// count is free in the drain loop.
    Lines(u64),
    /// A byte count.
    Bytes(u64),
    /// An edit's `+added −removed` line delta.
    Diff {
        /// Lines added.
        added: u64,
        /// Lines removed.
        removed: u64,
    },
}

/// One event on the trace seam: a node opening, closing, or being relabelled while open.
/// They split on when a fact is known: the tree shape at open, the outcome at close.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TraceEvent {
    /// A node was opened.
    Opened {
        /// The node's identity and pre-run facts.
        node: TraceNode,
        /// The local civil time the node opened.
        at: StampTime,
    },
    /// A node was closed.
    Closed {
        /// The id of the node that closed.
        id: u64,
        /// The node's terminal status.
        status: NodeStatus,
        /// The engine-measured span the node took, in milliseconds.
        elapsed_ms: u64,
        /// The node's output size, or `None` when unmeasured/meaningless.
        out: Option<OutSize>,
        /// The subtree's agent cost in USD, or `None` when none was observed.
        cost: Option<f64>,
        /// The subtree's confirmed agent turn count, or `None`.
        turns: Option<u32>,
        /// The subtree's confirmed agent token total, or `None`.
        tokens: Option<u64>,
    },
    /// An open node's headline label changed partway through, as a repeat loop's per-pass
    /// count does. A dropped relabel is corrected by the next one.
    Relabeled {
        /// The id of the open node being relabelled.
        id: u64,
        /// The node's new headline label, replacing the one it opened with.
        label: String,
    },
    /// What an agent said: a text block of its reply, as it arrived. Narration only; the
    /// wire does not carry it.
    Said {
        /// The node the text belongs to: the agent's, or the `Task` it ran under; `None`
        /// when no node is open.
        parent: Option<u64>,
        /// The text.
        text: String,
    },
    /// Why a step failed, emitted once, where the failure arises. Narration only; the wire
    /// does not carry it.
    Failed {
        /// The node of the step that failed; `None` for the run itself, when a fault came
        /// before any node opened.
        id: Option<u64>,
        /// The error, as the step reports it.
        error: String,
    },
}

/// A fire-and-forget sink of [`TraceEvent`]s. It must not block or panic: a full or
/// closed destination drops the event rather than stalling the run.
pub trait TraceSink: Send + Sync {
    /// Emits one trace event. Best-effort: never block, never panic.
    fn emit(&self, ev: TraceEvent);
}

/// The default no-op sink.
#[derive(Debug)]
pub struct NoopTraceSink;

impl TraceSink for NoopTraceSink {
    fn emit(&self, _ev: TraceEvent) {}
}

/// A shared [`TraceSink`] bound to one service, carried in the
/// [`RunContext`](crate::context::RunContext), with the per-service id allocator its
/// clones share and the [`LogClock`] that stamps each open.
#[derive(Clone)]
pub struct TraceHandle {
    sink: Arc<dyn TraceSink>,
    service: String,
    clock: Arc<dyn LogClock>,
    /// The per-service monotonic id source, shared across clones so concurrent `parallel`
    /// branches draw distinct ids.
    next: Arc<AtomicU64>,
}

impl std::fmt::Debug for TraceHandle {
    /// Prints the bound service name and a placeholder for the trait object.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceHandle")
            .field("service", &self.service)
            .field("sink", &"<trace-sink>")
            .finish_non_exhaustive()
    }
}

impl PartialEq for TraceHandle {
    /// Compares by identity plus the bound service name, only so [`WorkerTask`]'s
    /// derived `Eq` compiles; no production path equates two handles.
    ///
    /// [`WorkerTask`]: crate::worker::WorkerTask
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.sink, &other.sink)
            && Arc::ptr_eq(&self.clock, &other.clock)
            && Arc::ptr_eq(&self.next, &other.next)
            && self.service == other.service
    }
}

impl Eq for TraceHandle {}

impl TraceHandle {
    /// A handle bound to no service over [`NoopTraceSink`], the context default.
    #[must_use]
    pub fn noop() -> Self {
        Self {
            sink: Arc::new(NoopTraceSink),
            service: String::new(),
            clock: Arc::new(EpochLogClock),
            next: Arc::new(AtomicU64::new(1)),
        }
    }

    /// A handle forwarding to `sink`, bound to `service`, stamping opens from `clock`, with a
    /// fresh id allocator.
    pub fn new(
        sink: Arc<dyn TraceSink>,
        service: impl Into<String>,
        clock: Arc<dyn LogClock>,
    ) -> Self {
        Self {
            sink,
            service: service.into(),
            clock,
            next: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Allocates the next id, emits a stamped [`TraceEvent::Opened`], and returns the id.
    #[must_use]
    pub fn opened(
        &self,
        parent: Option<u64>,
        kind: NodeKind,
        label: String,
        detail: String,
    ) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.sink.emit(TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind,
                label,
                detail,
            },
            at: self.clock.now_local(),
        });
        id
    }

    /// A handle on the same service, clock and id allocator that emits into `sink`, so a
    /// sink that watches part of a run draws its nodes' ids from the run's own.
    #[must_use]
    pub(crate) fn through(&self, sink: Arc<dyn TraceSink>) -> Self {
        Self {
            sink,
            ..self.clone()
        }
    }

    /// This handle with every secret `mask` holds, now or later, shown as `***` in each
    /// node's label and detail, each relabel, each text an agent said and each error
    /// (reference §13.3).
    #[must_use]
    pub fn masked(&self, mask: &Mask) -> Self {
        self.through(Arc::new(MaskedTrace {
            inner: Arc::clone(&self.sink),
            mask: mask.clone(),
        }))
    }

    /// This handle narrating the run whose root line is `root` through `narration`: every
    /// event it emits is rendered as the tree's lines first, then reaches the sink this handle
    /// holds, on the same service, clock and id sequence.
    #[must_use]
    pub fn narrated(&self, narration: Narration, root: String) -> Self {
        self.through(Arc::new(Narrator::new(
            Arc::clone(&self.sink),
            narration,
            root,
        )))
    }

    /// Emits a pre-built [`TraceEvent`], as a provider's tool-call projection does.
    pub fn emit(&self, ev: TraceEvent) {
        self.sink.emit(ev);
    }

    /// The per-service id allocator, so a caller minting its own nodes cannot collide with
    /// the interpreter's ids.
    #[must_use]
    pub fn id_source(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.next)
    }

    /// The [`LogClock`] a caller minting its own nodes stamps them from.
    #[must_use]
    pub fn clock(&self) -> Arc<dyn LogClock> {
        Arc::clone(&self.clock)
    }

    /// Emits a [`TraceEvent::Relabeled`] giving the open node `id` a new headline label.
    pub fn relabeled(&self, id: u64, label: String) {
        self.sink.emit(TraceEvent::Relabeled { id, label });
    }

    /// Emits a [`TraceEvent::Said`]: `text`, an agent's, under `parent`.
    pub fn said(&self, parent: Option<u64>, text: String) {
        self.sink.emit(TraceEvent::Said { parent, text });
    }

    /// Emits a [`TraceEvent::Failed`]: why the step `id` failed, or the run if `None`.
    pub fn failed(&self, id: Option<u64>, error: String) {
        self.sink.emit(TraceEvent::Failed { id, error });
    }

    /// Emits an [`TraceEvent::Closed`] for `id` with its terminal outcome.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per field of the `Closed` event it emits"
    )]
    pub fn closed(
        &self,
        id: u64,
        status: NodeStatus,
        elapsed_ms: u64,
        out: Option<OutSize>,
        cost: Option<f64>,
        turns: Option<u32>,
        tokens: Option<u64>,
    ) {
        self.sink.emit(TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out,
            cost,
            turns,
            tokens,
        });
    }
}

impl Default for TraceHandle {
    fn default() -> Self {
        Self::noop()
    }
}

/// A [`TraceSink`] that masks the text of each event through its run's [`Mask`] before the
/// sink it wraps sees it.
struct MaskedTrace {
    inner: Arc<dyn TraceSink>,
    mask: Mask,
}

impl TraceSink for MaskedTrace {
    fn emit(&self, ev: TraceEvent) {
        let masked = |text: String| match self.mask.mask(&text) {
            Cow::Borrowed(_) => text,
            Cow::Owned(masked) => masked,
        };
        self.inner.emit(match ev {
            TraceEvent::Opened { node, at } => TraceEvent::Opened {
                node: TraceNode {
                    label: masked(node.label),
                    detail: masked(node.detail),
                    ..node
                },
                at,
            },
            TraceEvent::Relabeled { id, label } => TraceEvent::Relabeled {
                id,
                label: masked(label),
            },
            TraceEvent::Said { parent, text } => TraceEvent::Said {
                parent,
                text: masked(text),
            },
            TraceEvent::Failed { id, error } => TraceEvent::Failed {
                id,
                error: masked(error),
            },
            closed @ TraceEvent::Closed { .. } => closed,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    #[test]
    fn every_node_kind_and_status_name_reads_back_as_itself() {
        // Name every kind with no wildcard, so a new kind does not build until it is listed
        // below.
        let _ = |kind: NodeKind| match kind {
            NodeKind::Workflow
            | NodeKind::Agent
            | NodeKind::Cmd
            | NodeKind::Tool
            | NodeKind::Sandbox
            | NodeKind::Worktree
            | NodeKind::Queue
            | NodeKind::QueueWait
            | NodeKind::Unqueue
            | NodeKind::Guard
            | NodeKind::Parallel
            | NodeKind::Repeat
            | NodeKind::Sleep
            | NodeKind::Fs
            | NodeKind::Lifecycle
            | NodeKind::Http
            | NodeKind::Call => {}
        };
        let kinds = [
            NodeKind::Workflow,
            NodeKind::Agent,
            NodeKind::Cmd,
            NodeKind::Tool,
            NodeKind::Sandbox,
            NodeKind::Worktree,
            NodeKind::Queue,
            NodeKind::QueueWait,
            NodeKind::Unqueue,
            NodeKind::Guard,
            NodeKind::Parallel,
            NodeKind::Repeat,
            NodeKind::Sleep,
            NodeKind::Fs,
            NodeKind::Lifecycle,
            NodeKind::Http,
            NodeKind::Call,
        ];
        for kind in kinds {
            assert_eq!(kind.as_str().parse(), Ok(kind), "{kind:?}");
        }
        assert_eq!(
            kinds
                .iter()
                .map(|k| k.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
            kinds.len(),
            "each kind has its own name"
        );

        // Name every status with no wildcard, so a new status does not build until it is
        // listed below.
        let _ = |status: NodeStatus| match status {
            NodeStatus::Ok
            | NodeStatus::Failed
            | NodeStatus::Skipped
            | NodeStatus::Killed
            | NodeStatus::Running => {}
        };
        let statuses = [
            NodeStatus::Ok,
            NodeStatus::Failed,
            NodeStatus::Skipped,
            NodeStatus::Killed,
            NodeStatus::Running,
        ];
        for status in statuses {
            assert_eq!(status.as_str().parse(), Ok(status), "{status:?}");
        }
        assert_eq!(
            statuses
                .iter()
                .map(|s| s.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
            statuses.len(),
            "each status has its own name"
        );

        assert_eq!(
            "quantum".parse::<NodeKind>(),
            Err(ParseNodeNameError("quantum".to_owned()))
        );
        assert_eq!(
            "".parse::<NodeStatus>(),
            Err(ParseNodeNameError(String::new()))
        );
    }

    #[test]
    fn one_event_of_each_variant_round_trips_through_serde_json() {
        let events = [
            TraceEvent::Opened {
                node: TraceNode {
                    id: 4,
                    parent: Some(1),
                    kind: NodeKind::Cmd,
                    label: "echo 日本".to_owned(),
                    detail: String::new(),
                },
                at: StampTime {
                    year: 2025,
                    month: 11,
                    day: 25,
                    hour: 18,
                    minute: 7,
                    second: 11,
                    millis: 250,
                },
            },
            TraceEvent::Closed {
                id: 4,
                status: NodeStatus::Failed,
                elapsed_ms: 1500,
                out: Some(OutSize::Diff {
                    added: 3,
                    removed: 1,
                }),
                cost: Some(0.125),
                turns: Some(2),
                tokens: Some(900),
            },
            TraceEvent::Relabeled {
                id: 4,
                label: "pass 2".to_owned(),
            },
            TraceEvent::Said {
                parent: None,
                text: "done\nfor now".to_owned(),
            },
            TraceEvent::Failed {
                id: Some(4),
                error: "exit 1".to_owned(),
            },
        ];
        for event in events {
            let text = serde_json::to_string(&event).unwrap();
            let read: TraceEvent = serde_json::from_str(&text).unwrap();
            assert_eq!(read, event, "{text}");
        }
    }

    /// A recording sink capturing every emitted event, standing in for the frontend's
    /// real `JsonlTraceSink`.
    struct Recorder(Mutex<Vec<TraceEvent>>);

    impl TraceSink for Recorder {
        fn emit(&self, ev: TraceEvent) {
            self.0.lock().unwrap().push(ev);
        }
    }

    #[test]
    fn opened_allocates_monotonic_ids_and_stamps_at() {
        // Successive `opened` calls draw 1, 2, 3 and each emits an `Opened` carrying the
        // stamped `at` from the (epoch) clock. The `..self.clone()` context builders (and
        // `in_parallel` branch clones) share the one allocator, so ids stay per-service
        // monotonic across clones.
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let a = handle.opened(None, NodeKind::Sandbox, "sbox".into(), String::new());
        let b = handle.opened(Some(a), NodeKind::Cmd, "true".into(), String::new());
        let c = handle
            .clone()
            .opened(Some(a), NodeKind::Cmd, "false".into(), String::new());
        assert_eq!(
            (a, b, c),
            (1, 2, 3),
            "the clone continues the same id sequence"
        );
        let events = rec.0.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            TraceEvent::Opened { node, .. } if node.id == 1 && node.parent.is_none()
        ));
        assert!(matches!(
            &events[1],
            TraceEvent::Opened { node, .. } if node.id == 2 && node.parent == Some(1)
        ));
    }

    /// A narrated handle draws its ids from the sequence of the handle it came from, forwards
    /// every event to that handle's sink, and writes the root line once a step beneath it
    /// prints.
    #[test]
    fn a_narrated_handle_shares_the_ids_forwards_and_prints_the_root_with_its_first_line() {
        use crate::log::LogSink;
        use crate::narrate::Level;
        use crate::testutil::RecordingSink;

        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let written = RecordingSink::shared();
        let narrated = handle.narrated(
            Narration {
                sink: Arc::clone(&written) as Arc<dyn LogSink>,
                prefix: Arc::from(b"".as_slice()),
                level: Level::Every,
                width: 120,
            },
            "main".to_owned(),
        );
        let a = narrated.opened(None, NodeKind::Workflow, "build()".into(), String::new());
        assert!(
            written.texts().is_empty(),
            "a proc prints once something beneath it does"
        );
        let b = narrated.opened(Some(a), NodeKind::Cmd, "make".into(), String::new());
        narrated.failed(Some(b), "exit status 2".into());
        narrated.closed(b, NodeStatus::Failed, 5, None, None, None, None);
        let c = handle.opened(None, NodeKind::Cmd, "plain".into(), String::new());
        assert_eq!((a, b, c), (1, 2, 3), "one id sequence");
        assert_eq!(
            written.texts(),
            [
                "main\n",
                "  build()\n",
                "    $ make\n",
                "      ✗ make failed: exit status 2\n"
            ]
        );
        let events = rec.0.lock().unwrap();
        assert_eq!(events.len(), 5, "every event reaches the handle's sink");
        assert!(matches!(&events[3], TraceEvent::Closed { id: 2, .. }));
        assert!(matches!(
            &events[4],
            TraceEvent::Opened { node, .. } if node.label == "plain"
        ));
    }

    #[test]
    fn a_masked_handle_hides_secrets_in_labels_details_and_relabels_on_one_id_sequence() {
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let mask = Mask::default();
        let masked = handle.masked(&mask);
        let a = masked.opened(None, NodeKind::Cmd, "echo tok-秘密".into(), String::new());
        // A secret registered after the handle was made is masked from then on.
        mask.add("tok-秘密");
        let b = masked.opened(
            Some(a),
            NodeKind::Agent,
            "echo tok-秘密 ✓".into(),
            "prompt: tok-秘密\nsecond line".into(),
        );
        masked.relabeled(b, "pass 2: tok-秘密".into());
        masked.said(Some(b), "the token is tok-秘密 — 日本".into());
        masked.failed(Some(b), "denied for tok-秘密".into());
        masked.failed(None, "run faulted: tok-秘密".into());
        masked.closed(b, NodeStatus::Ok, 5, None, None, None, None);
        // The unmasked handle draws from the same ids.
        let c = handle.opened(None, NodeKind::Cmd, "plain".into(), String::new());
        assert_eq!((a, b, c), (1, 2, 3));
        let events = rec.0.lock().unwrap();
        let texts: Vec<String> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => {
                    Some(format!("{} | {}", node.label, node.detail))
                }
                TraceEvent::Relabeled { label, .. } => Some(label.clone()),
                TraceEvent::Said { parent, text } => Some(format!("said {parent:?}: {text}")),
                TraceEvent::Failed { id, error } => Some(format!("failed {id:?}: {error}")),
                TraceEvent::Closed { .. } => None,
            })
            .collect();
        assert_eq!(
            texts,
            [
                "echo tok-秘密 | ",
                "echo *** ✓ | prompt: ***\nsecond line",
                "pass 2: ***",
                "said Some(2): the token is *** — 日本",
                "failed Some(2): denied for ***",
                "failed None: run faulted: ***",
                "plain | ",
            ]
        );
        assert!(
            matches!(events[6], TraceEvent::Closed { id: 2, .. }),
            "a close passes through: {:?}",
            events[6]
        );
    }
}
