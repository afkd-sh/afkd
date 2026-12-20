//! The engine↔wire trace mapping, both ways: the daemon maps each engine trace event to its
//! wire mirror before it frames it, and a client maps the frame back to the engine event its
//! dashboard folds. The mirror types are [`crate::proto`]'s, so the wire contract stays apart
//! from the engine's types.

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{
    NodeKind as EngineNodeKind, NodeStatus as EngineNodeStatus, OutSize as EngineOutSize,
    TraceEvent as EngineTraceEvent, TraceNode as EngineTraceNode,
};

use crate::proto::{NodeKind, NodeStatus, OutSize, Trace, TraceEvent, TraceNode, TraceStamp};

/// Maps an engine [`TraceEvent`](afkd_engine::trace::TraceEvent) to its wire mirror, the
/// inverse of [`trace_to_engine`]; `None` for what the wire does not carry, an agent's text
/// and a step's failure, which only `trace.jsonl` holds.
#[must_use]
pub fn trace_event_to_wire(ev: EngineTraceEvent) -> Option<TraceEvent> {
    Some(match ev {
        EngineTraceEvent::Opened { node, at } => TraceEvent::Opened {
            node: trace_node_to_wire(node),
            at: stamp_to_wire(at),
        },
        EngineTraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out,
            cost,
            turns,
            tokens,
        } => TraceEvent::Closed {
            id,
            status: status_to_wire(status),
            elapsed_ms,
            out: out.map(outsize_to_wire),
            cost,
            turns,
            tokens,
        },
        EngineTraceEvent::Relabeled { id, label } => TraceEvent::Relabeled { id, label },
        EngineTraceEvent::Said { .. } | EngineTraceEvent::Failed { .. } => return None,
    })
}

/// Maps an engine [`TraceNode`](afkd_engine::trace::TraceNode) to its wire mirror.
fn trace_node_to_wire(node: EngineTraceNode) -> TraceNode {
    TraceNode {
        id: node.id,
        parent: node.parent,
        kind: kind_to_wire(node.kind),
        label: node.label,
        detail: node.detail,
    }
}

/// Maps an engine [`NodeKind`](afkd_engine::trace::NodeKind) to its wire mirror.
fn kind_to_wire(kind: EngineNodeKind) -> NodeKind {
    match kind {
        EngineNodeKind::Workflow => NodeKind::Workflow,
        EngineNodeKind::Agent => NodeKind::Agent,
        EngineNodeKind::Cmd => NodeKind::Cmd,
        EngineNodeKind::Tool => NodeKind::Tool,
        EngineNodeKind::Sandbox => NodeKind::Sandbox,
        EngineNodeKind::Worktree => NodeKind::Worktree,
        EngineNodeKind::Queue => NodeKind::Queue,
        EngineNodeKind::QueueWait => NodeKind::QueueWait,
        EngineNodeKind::Unqueue => NodeKind::Unqueue,
        EngineNodeKind::Guard => NodeKind::Guard,
        EngineNodeKind::Parallel => NodeKind::Parallel,
        EngineNodeKind::Repeat => NodeKind::Repeat,
        EngineNodeKind::Sleep => NodeKind::Sleep,
        EngineNodeKind::Fs => NodeKind::Fs,
        EngineNodeKind::Lifecycle => NodeKind::Lifecycle,
        EngineNodeKind::Http => NodeKind::Http,
        EngineNodeKind::Call => NodeKind::Call,
    }
}

/// Maps an engine [`NodeStatus`](afkd_engine::trace::NodeStatus) to its wire mirror.
fn status_to_wire(status: EngineNodeStatus) -> NodeStatus {
    match status {
        EngineNodeStatus::Ok => NodeStatus::Ok,
        EngineNodeStatus::Failed => NodeStatus::Failed,
        EngineNodeStatus::Skipped => NodeStatus::Skipped,
        EngineNodeStatus::Killed => NodeStatus::Killed,
        EngineNodeStatus::Running => NodeStatus::Running,
    }
}

/// Maps an engine [`OutSize`](afkd_engine::trace::OutSize) to its wire mirror.
fn outsize_to_wire(out: EngineOutSize) -> OutSize {
    match out {
        EngineOutSize::Lines(n) => OutSize::Lines { n },
        EngineOutSize::Bytes(n) => OutSize::Bytes { n },
        EngineOutSize::Diff { added, removed } => OutSize::Diff { added, removed },
    }
}

/// Maps an engine [`StampTime`] to its wire mirror.
pub(crate) fn stamp_to_wire(at: StampTime) -> TraceStamp {
    TraceStamp {
        year: at.year,
        month: at.month,
        day: at.day,
        hour: at.hour,
        minute: at.minute,
        second: at.second,
        millis: at.millis,
    }
}

/// Splits a wire [`Trace`] frame into its service name and the engine event the client
/// folds, the inverse of [`trace_event_to_wire`].
#[must_use]
pub fn trace_to_engine(t: Trace) -> (String, EngineTraceEvent) {
    (t.service, trace_event_to_engine(t.event))
}

/// The proto→engine `TraceEvent` map.
fn trace_event_to_engine(event: TraceEvent) -> EngineTraceEvent {
    match event {
        TraceEvent::Opened { node, at } => EngineTraceEvent::Opened {
            node: trace_node_to_engine(node),
            at: stamp_to_engine(at),
        },
        TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out,
            cost,
            turns,
            tokens,
        } => EngineTraceEvent::Closed {
            id,
            status: status_to_engine(status),
            elapsed_ms,
            out: out.and_then(outsize_to_engine),
            cost,
            turns,
            tokens,
        },
        TraceEvent::Relabeled { id, label } => EngineTraceEvent::Relabeled { id, label },
        // A `Closed` for id 0 is a no-op: the per-service allocator starts at 1.
        TraceEvent::Unknown => EngineTraceEvent::Closed {
            id: 0,
            status: EngineNodeStatus::Ok,
            elapsed_ms: 0,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        },
    }
}

/// Maps a wire [`TraceNode`] to the engine's; the tree's structure is in the ids, so an
/// unknown kind degrades to a neutral `Cmd` leaf.
fn trace_node_to_engine(node: TraceNode) -> EngineTraceNode {
    EngineTraceNode {
        id: node.id,
        parent: node.parent,
        kind: kind_to_engine(node.kind),
        label: node.label,
        detail: node.detail,
    }
}

/// Maps a wire [`NodeKind`]; an unknown one degrades to `Cmd`.
fn kind_to_engine(kind: NodeKind) -> EngineNodeKind {
    match kind {
        NodeKind::Workflow => EngineNodeKind::Workflow,
        NodeKind::Agent => EngineNodeKind::Agent,
        NodeKind::Cmd | NodeKind::Unknown => EngineNodeKind::Cmd,
        NodeKind::Tool => EngineNodeKind::Tool,
        NodeKind::Sandbox => EngineNodeKind::Sandbox,
        NodeKind::Worktree => EngineNodeKind::Worktree,
        NodeKind::Queue => EngineNodeKind::Queue,
        NodeKind::QueueWait => EngineNodeKind::QueueWait,
        NodeKind::Unqueue => EngineNodeKind::Unqueue,
        NodeKind::Guard => EngineNodeKind::Guard,
        NodeKind::Parallel => EngineNodeKind::Parallel,
        NodeKind::Repeat => EngineNodeKind::Repeat,
        NodeKind::Sleep => EngineNodeKind::Sleep,
        NodeKind::Fs => EngineNodeKind::Fs,
        NodeKind::Lifecycle => EngineNodeKind::Lifecycle,
        NodeKind::Http => EngineNodeKind::Http,
        NodeKind::Call => EngineNodeKind::Call,
    }
}

/// Maps a wire [`NodeStatus`]. The engine has no `Unknown` (it is the client's own
/// reconciliation status), so a newer daemon's degrades to a terminal `Failed`.
fn status_to_engine(status: NodeStatus) -> EngineNodeStatus {
    match status {
        NodeStatus::Ok => EngineNodeStatus::Ok,
        NodeStatus::Failed | NodeStatus::Unknown => EngineNodeStatus::Failed,
        NodeStatus::Skipped => EngineNodeStatus::Skipped,
        NodeStatus::Killed => EngineNodeStatus::Killed,
        NodeStatus::Running => EngineNodeStatus::Running,
    }
}

/// Maps a wire [`OutSize`]; an unknown one shows no size.
fn outsize_to_engine(out: OutSize) -> Option<EngineOutSize> {
    Some(match out {
        OutSize::Lines { n } => EngineOutSize::Lines(n),
        OutSize::Bytes { n } => EngineOutSize::Bytes(n),
        OutSize::Diff { added, removed } => EngineOutSize::Diff { added, removed },
        OutSize::Unknown => return None,
    })
}

/// Maps a wire [`TraceStamp`] to the engine's.
#[must_use]
pub fn stamp_to_engine(at: TraceStamp) -> StampTime {
    StampTime {
        year: at.year,
        month: at.month,
        day: at.day,
        hour: at.hour,
        minute: at.minute,
        second: at.second,
        millis: at.millis,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_events_only_the_trace_file_holds_map_to_nothing() {
        let said = EngineTraceEvent::Said {
            parent: Some(3),
            text: "Looks fine — 問題なし ✓\n\"quoted\"".into(),
        };
        assert_eq!(trace_event_to_wire(said), None);
        for id in [Some(7), None] {
            let failed = EngineTraceEvent::Failed {
                id,
                error: "exit status 1 — 失敗".into(),
            };
            assert_eq!(trace_event_to_wire(failed), None, "{id:?}");
        }
        // The events the wire carries still map.
        let relabeled = EngineTraceEvent::Relabeled {
            id: 2,
            label: "times 2/3".into(),
        };
        assert_eq!(
            trace_event_to_wire(relabeled),
            Some(TraceEvent::Relabeled {
                id: 2,
                label: "times 2/3".into()
            })
        );
    }

    #[test]
    fn a_call_node_maps_both_ways() {
        let at = StampTime {
            year: 2026,
            month: 11,
            day: 21,
            hour: 15,
            minute: 50,
            second: 5,
            millis: 7,
        };
        let node = EngineTraceNode {
            id: 4,
            parent: Some(1),
            kind: EngineNodeKind::Call,
            label: "git.fetch(\"origin\", \"master\")".into(),
            detail: String::new(),
        };
        let wire = trace_event_to_wire(EngineTraceEvent::Opened {
            node: node.clone(),
            at,
        })
        .expect("an opening is on the wire");
        let TraceEvent::Opened { node: mirrored, .. } = &wire else {
            panic!("an opening: {wire:?}");
        };
        assert_eq!(mirrored.kind, NodeKind::Call);
        let back = trace_event_to_engine(wire);
        assert_eq!(back, EngineTraceEvent::Opened { node, at });
    }
}
