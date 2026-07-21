//! The run-trace seam: a fire-and-forget [`TraceSink`] the interpreter drives so an
//! attached front-end (the `afkd top` run tree, ADR-0068) can reconstruct the nested
//! shape of a single fire — `workflow ▸ agent ▸ tool-call` — with per-node status,
//! duration, cost, and output size, without the engine learning the front-end exists.
//!
//! It is a **third sibling** of the [`Reporter`](crate::report::Reporter) and
//! [`LogSink`](crate::log::LogSink) seams and takes the same ownership shape those two
//! document (`log.rs:18-24`, `report.rs:5-11`): the trait is defined in this backend
//! **leaf** (it depends only on [`crate::logclock`], so [`crate::context`] may carry a
//! [`TraceHandle`] exactly as it carries a [`crate::report::ReportHandle`]), the real
//! impl lives in the frontend, and the default [`NoopTraceSink`] is zero-cost, so a run
//! with no observer attached behaves exactly as before.
//!
//! **Two prune classes, two seams (ADR-0068 decision 1).** [`Reporter`](crate::report::Reporter)
//! carries low-volume *service state* whose loss desyncs the client's fold and is
//! therefore fatal; `TraceSink` carries high-volume *trace nodes* that are loss-tolerant.
//! Putting trace methods on `Reporter` would force lossy events down the lossless path,
//! so trace gets its own seam.
//!
//! **Vendor-blind and serializer-free (ADR-0006 §3/§5, ADR-0059).** Nothing here names
//! Claude, `std::process`, or a serializer: the [`NodeKind`]/[`NodeStatus`] vocabulary is
//! the whole surface the engine and wire see, and the JSONL projection lives beside
//! [`JsonSink`](crate::log::JsonSink) in [`crate::log`], not here.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::logclock::{EpochLogClock, LogClock, StampTime};

/// One node in a run tree: a step's identity, its place in the tree, and the
/// pre-run facts (kind + label + detail) an [`TraceEvent::Opened`] carries. The
/// per-close facts (status, duration, cost, …) ride [`TraceEvent::Closed`] instead —
/// they are not known until the step exits (ADR-0068 decision 7).
#[derive(Debug, Clone, PartialEq)]
pub struct TraceNode {
    /// The node's per-service monotonic id (ADR-0068 decision 3).
    pub id: u64,
    /// The id of the enclosing node, or `None` for a run's root node.
    pub parent: Option<u64>,
    /// Which kind of step this node represents.
    pub kind: NodeKind,
    /// The node's headline label (e.g. the command line, the agent/workflow name).
    pub label: String,
    /// A secondary detail shown after the label (e.g. an agent's prompt token); empty
    /// when there is nothing extra to show.
    pub detail: String,
}

/// The vendor-blind kind of a trace node — one per instrumented `Step` variant family
/// (ADR-0068 decision 2). `Tool` is reserved for the vendor-side projection (deferred to
/// `crates/claude`); the interpreter never opens one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// A `run_workflow` step.
    Workflow,
    /// A `run_agent` step.
    Agent,
    /// A `run_cmd` step.
    Cmd,
    /// A provider tool call (reserved for the vendor-side projection).
    Tool,
    /// An `in_sandbox` scope.
    Sandbox,
    /// An `in_worktree` scope.
    Worktree,
    /// An `if` guard decision.
    Guard,
    /// An `in_parallel` block.
    Parallel,
    /// A `times` (repeat) loop.
    Repeat,
    /// A `sleep` step.
    Sleep,
    /// A filesystem verb (`path_exists`/`is_file`/`is_dir`/`delete_file`/…).
    Fs,
    /// An afkd control verb (`fail`, `afkd_start`/`afkd_stop`/…).
    Lifecycle,
}

/// A node's terminal status (ADR-0068 decision 2). `Running` is the transient
/// pre-close status; `Unknown` is a *client-side* reconciliation status (decision 4/7)
/// the engine never emits, so it is not in this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatus {
    /// The step succeeded (`Proceed`/`Break`).
    Ok,
    /// The step faulted.
    Failed,
    /// A guard evaluated false, so its body did not run.
    Skipped,
    /// afkd killed the step's child (a `run_agent` deadline `CutShort`).
    Killed,
    /// The node is still open (no close observed yet).
    Running,
}

/// The size of a node's output, shown in the tree's `OUT` column (ADR-0068 decision 7).
/// An awaited `run_cmd` node carries its [`Lines`](OutSize::Lines) count; containers and
/// non-`run_cmd` leaves (and a detached `run_cmd`) close `out: None` — no output of their
/// own to report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutSize {
    /// A line count (a `run_cmd`/`Tool` result body). A `run_cmd` reports **lines, not
    /// bytes** — the count is free in the drain loop's `read_until(b'\n')`, matches the
    /// rail's `N ln` form, and avoids summing two differently-framed byte streams — and
    /// counts **stdout and stderr together** as one number (the tree has room for one
    /// `OUT` column, not two).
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

/// One event on the trace seam: a node opening (with its identity, stamped at the open),
/// closing (with its outcome), or — for the one fact that changes *while* a node is open —
/// being relabelled. The open/close halves split on *when the fact is known*: the tree
/// shape is fixed at open, the outcome/duration/usage only at close (ADR-0068 decision 7,
/// amended).
#[derive(Debug, Clone, PartialEq)]
pub enum TraceEvent {
    /// A node was opened — its step began.
    Opened {
        /// The node's identity and pre-run facts.
        node: TraceNode,
        /// The local civil time the node opened (stamped by the [`TraceHandle`]).
        at: StampTime,
    },
    /// A node was closed — its step ended.
    Closed {
        /// The id of the node that closed (matching a prior [`TraceEvent::Opened`]).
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
    /// An **open** node's headline label changed — a fact that only becomes true partway
    /// through the step, so it rides neither the open nor the close. A `times` loop emits
    /// one per pass (`times 2/3`), so the tree shows how far through a long loop is.
    ///
    /// Loss-tolerant like the rest of the seam (ADR-0068 decision 4): a dropped relabel
    /// leaves a stale count that the next pass's relabel corrects, and the last one to
    /// arrive before the node's [`Closed`](TraceEvent::Closed) is also its settled value.
    Relabeled {
        /// The id of the open node being relabelled (matching a prior
        /// [`Opened`](TraceEvent::Opened)).
        id: u64,
        /// The node's new headline label, replacing the one it opened with.
        label: String,
    },
}

/// A fire-and-forget sink of [`TraceEvent`]s. Every call takes `&self`, returns `()`,
/// and must not block or panic: the interpreter emits these on its hot path and never
/// inspects a result, so a full/closed destination drops the event rather than stalling
/// the fire (the lossy prune class, ADR-0068 decision 4). `Send + Sync` so one shared
/// sink (`Arc`) fans out across every service thread — and the scoped `in_parallel`
/// branch threads.
pub trait TraceSink: Send + Sync {
    /// Emit one trace event. Best-effort: never block, never panic.
    fn emit(&self, ev: TraceEvent);
}

/// The default no-op sink: [`emit`](TraceSink::emit) is empty, so attaching it costs
/// nothing and a run with no front-end behaves exactly as before.
pub struct NoopTraceSink;

impl TraceSink for NoopTraceSink {
    fn emit(&self, _ev: TraceEvent) {}
}

/// The value carried in the [`RunContext`](crate::context::RunContext): a shared
/// [`TraceSink`] bound to one service, the shared per-service **id allocator**, and the
/// [`LogClock`] that stamps each [`TraceEvent::Opened`]. Cloned freely (three `Arc`s +
/// a `String`) so the context's `..self.clone()` builders propagate it — and so the
/// `in_parallel` branch clones **share** the one allocator, keeping ids per-service
/// monotonic and race-free (ADR-0068 decision 3).
#[derive(Clone)]
pub struct TraceHandle {
    sink: Arc<dyn TraceSink>,
    service: String,
    clock: Arc<dyn LogClock>,
    /// The per-service monotonic id source, shared across every clone of this handle so
    /// concurrent `in_parallel` branches draw distinct ids (ADR-0068 decision 3).
    next: Arc<AtomicU64>,
}

impl std::fmt::Debug for TraceHandle {
    /// Print the bound service name and a placeholder for the trait object — the
    /// `Arc<dyn TraceSink>` is not `Debug` (the trait carries only `Send + Sync`), so
    /// [`RunContext`](crate::context::RunContext)'s hand `Debug` needs this impl.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceHandle")
            .field("service", &self.service)
            .field("sink", &"<trace-sink>")
            .finish()
    }
}

impl PartialEq for TraceHandle {
    /// Compare by **identity** (`Arc::ptr_eq` on the three `Arc`s) plus the bound
    /// service name. This exists **only** to keep the derived `Eq` on
    /// [`WorkerTask`](crate::worker::WorkerTask), which now carries an
    /// `Option<TraceHandle>`, compilable — no production path equates two handles, so
    /// the ptr-eq is a structural compile-time convenience, not a value compare (the
    /// same rationale [`CapturedOutput`](crate::log::CapturedOutput)'s hand impl gives).
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.sink, &other.sink)
            && Arc::ptr_eq(&self.clock, &other.clock)
            && Arc::ptr_eq(&self.next, &other.next)
            && self.service == other.service
    }
}

impl Eq for TraceHandle {}

impl TraceHandle {
    /// A handle bound to no service over the zero-cost [`NoopTraceSink`] — the context
    /// default, so a step always has a handle to call and never has to branch on an
    /// absent observer. Its id source is fresh (never shared with a real run).
    pub fn noop() -> Self {
        Self {
            sink: Arc::new(NoopTraceSink),
            service: String::new(),
            clock: Arc::new(EpochLogClock),
            next: Arc::new(AtomicU64::new(1)),
        }
    }

    /// A handle forwarding to `sink`, bound to `service`, stamping `Opened.at` from
    /// `clock`. Mints a fresh per-service id allocator (shared across clones).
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

    /// Allocate the next per-service id, emit an [`TraceEvent::Opened`] stamped with the
    /// clock's current civil time, and return the id (the parent for anything opened
    /// under it). The id draw is atomic, so concurrent `in_parallel` branches never
    /// collide (ADR-0068 decision 3).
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

    /// Emit a pre-built [`TraceEvent`] straight onto the sink. A vendor-side projection
    /// builds its own [`TraceEvent::Opened`]/`Closed` for a provider tool call — drawing
    /// ids from [`id_source`](Self::id_source) and stamping from [`clock`](Self::clock) —
    /// and pushes them through here, so `opened`/`closed` stay the engine's own
    /// convenience constructors.
    pub fn emit(&self, ev: TraceEvent) {
        self.sink.emit(ev);
    }

    /// Clone the per-service id allocator so a caller minting its own nodes (the
    /// vendor-side tool-call projection) draws ids from the **same** source the
    /// interpreter uses — otherwise its ids would collide with the engine's own and
    /// break the client fold (ADR-0068 decision 3).
    pub fn id_source(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.next)
    }

    /// Clone the [`LogClock`] a caller minting its own nodes stamps its opens/closes
    /// from — the same civil-time source [`opened`](Self::opened) reads.
    pub fn clock(&self) -> Arc<dyn LogClock> {
        Arc::clone(&self.clock)
    }

    /// Emit a [`TraceEvent::Relabeled`] giving the still-open node `id` a new headline
    /// label — the `times` loop's per-pass counter.
    pub fn relabeled(&self, id: u64, label: String) {
        self.sink.emit(TraceEvent::Relabeled { id, label });
    }

    /// Emit an [`TraceEvent::Closed`] for `id` with its terminal outcome.
    #[allow(clippy::too_many_arguments)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A recording sink capturing every emitted event, standing in for the frontend's
    /// real `JsonlTraceSink`.
    struct Recorder(Mutex<Vec<TraceEvent>>);

    impl TraceSink for Recorder {
        fn emit(&self, ev: TraceEvent) {
            self.0.lock().unwrap().push(ev);
        }
    }

    #[test]
    fn noop_sink_emit_is_inert() {
        // Every emit through `&dyn TraceSink` is an empty no-op — it does not panic and
        // records nothing.
        let sink: &dyn TraceSink = &NoopTraceSink;
        sink.emit(TraceEvent::Closed {
            id: 1,
            status: NodeStatus::Ok,
            elapsed_ms: 0,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        });
    }

    #[test]
    fn opened_allocates_monotonic_ids_and_stamps_at() {
        // Successive `opened` calls draw 1, 2, 3 and each emits an `Opened` carrying the
        // stamped `at` from the (epoch) clock.
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let a = handle.opened(None, NodeKind::Sandbox, "sbox".into(), String::new());
        let b = handle.opened(Some(a), NodeKind::Cmd, "true".into(), String::new());
        let c = handle.opened(Some(a), NodeKind::Cmd, "false".into(), String::new());
        assert_eq!((a, b, c), (1, 2, 3));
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

    #[test]
    fn a_clone_shares_the_id_allocator() {
        // The `..self.clone()` context builders (and `in_parallel` branch clones) must
        // share the one allocator, so ids stay per-service monotonic across clones.
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let a = handle.opened(None, NodeKind::Cmd, "a".into(), String::new());
        let clone = handle.clone();
        let b = clone.opened(None, NodeKind::Cmd, "b".into(), String::new());
        assert_eq!((a, b), (1, 2), "the clone continues the same id sequence");
    }

    #[test]
    fn debug_hides_the_sink_and_names_the_service() {
        let handle = TraceHandle::new(Arc::new(NoopTraceSink), "svc", Arc::new(EpochLogClock));
        let shown = format!("{handle:?}");
        assert!(shown.contains("service"));
        assert!(shown.contains("svc"));
        assert!(shown.contains("<trace-sink>"));
    }

    #[test]
    fn default_handle_is_the_noop_handle() {
        // `TraceHandle::default()` is the zero-cost no-op handle: `opened`/`closed` are
        // inert (the noop sink records nothing) and the Debug carries an empty service.
        let handle = TraceHandle::default();
        let id = handle.opened(None, NodeKind::Cmd, "x".into(), String::new());
        handle.closed(id, NodeStatus::Ok, 0, None, None, None, None);
        assert!(format!("{handle:?}").contains("\"\""));
    }
}
