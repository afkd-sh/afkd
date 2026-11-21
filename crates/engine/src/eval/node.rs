//! The trace bracket the interpreter's leaves share (ADR-0068): a [`Flow`] carrying a
//! leaf's signal and the agent usage observed under it, and [`Interpreter::traced`],
//! which opens the leaf's node, runs it under the node and closes the node once.

use std::time::Duration;

use super::{Interpreter, Usage};
use crate::context::RunContext;
use crate::signal::Signal;
use crate::trace::{NodeKind, NodeStatus};

/// A trace node's `kind`, `label` and `detail`, known before its leaf runs.
pub(super) type Node = (NodeKind, String, String);

/// The result of running a leaf: its control-flow [`Signal`] plus the agent usage
/// observed under it, which its node closes with. Only a send contributes; a scope
/// passes its body's through.
pub(super) struct Flow {
    pub(super) signal: Signal,
    pub(super) usage: Usage,
    /// The node status to close with when the signal cannot express it, as `Killed` for a
    /// send cut short; `None` derives it from the signal.
    pub(super) node_status: Option<NodeStatus>,
    /// The span a self-timing leaf already measured for its narration line, so the node
    /// closes with the same value; `None` measures it in the bracket.
    pub(super) node_elapsed: Option<Duration>,
    /// Why the leaf failed, as its node's `Failed` event says it; `None` for a leaf that did
    /// not, or whose failure the trace already holds. A scope never passes its body's up:
    /// the body's own node holds it.
    pub(super) failure: Option<String>,
}

impl Flow {
    /// A `Proceed` carrying no usage — the common leaf result.
    pub(super) fn proceed() -> Self {
        Self::of(Signal::Proceed)
    }

    /// A bare `signal` carrying no usage (a leaf fault).
    pub(super) fn of(signal: Signal) -> Self {
        Self {
            signal,
            usage: Usage::default(),
            node_status: None,
            node_elapsed: None,
            failure: None,
        }
    }

    /// Records `why` as the failure the leaf's node emits before it closes.
    pub(super) fn failing(mut self, why: impl Into<String>) -> Self {
        self.failure = Some(why.into());
        self
    }

    /// Carries `dur` as this leaf's already-measured node span.
    pub(super) fn timed(mut self, dur: Duration) -> Self {
        self.node_elapsed = Some(dur);
        self
    }

    /// Overrides the node status the bracket would derive from the signal.
    pub(super) fn status(mut self, status: NodeStatus) -> Self {
        self.node_status = Some(status);
        self
    }

    /// The fault this flow ended with, or `None` when it proceeded.
    pub(super) fn fault(self) -> Option<String> {
        match self.signal {
            Signal::Proceed | Signal::Break => None,
            Signal::Fault(error) => Some(error),
        }
    }
}

/// The node status a leaf's terminal [`Signal`] implies.
fn status_of(signal: &Signal) -> NodeStatus {
    match signal {
        Signal::Proceed | Signal::Break => NodeStatus::Ok,
        Signal::Fault(_) => NodeStatus::Failed,
    }
}

/// A summed subtree cost as the `Closed` cost: zero, no agent ran, is `None`, so the
/// tree leaves the cell blank rather than inventing `$0.00`.
fn opt_cost(cost: f64) -> Option<f64> {
    if cost > 0.0 {
        Some(cost)
    } else {
        None
    }
}

/// The present-only sum turns and tokens fold up the tree with: two present values add,
/// one present stays, two absent stay absent. `add` saturates.
pub(super) fn add_opt<T>(a: Option<T>, b: Option<T>, add: fn(T, T) -> T) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(add(a, b)),
        (a, b) => a.or(b),
    }
}

impl Interpreter<'_> {
    /// Runs `body` bracketed by the trace node `node` when there is one: opened before, and
    /// closed once after, so a leaf's early returns need no close of their own. The body runs
    /// under a context whose current node is the new one, so anything it opens parents here.
    /// A failure the body's flow carries is emitted as the node's `Failed` before it closes.
    pub(super) fn traced(
        &self,
        node: Option<Node>,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> (Flow, Duration) {
        let started = self.clock.now();
        let span = |flow: &Flow| {
            flow.node_elapsed
                .unwrap_or_else(|| self.clock.now().saturating_duration_since(started))
        };
        let Some((kind, label, detail)) = node else {
            let flow = body(ctx);
            let elapsed = span(&flow);
            return (flow, elapsed);
        };
        let id = ctx.trace.opened(ctx.trace_node, kind, label, detail);
        let mut flow = body(&ctx.with_node(id));
        let elapsed = span(&flow);
        let status = flow.node_status.unwrap_or_else(|| status_of(&flow.signal));
        // Said once, here: the flow handed back no longer carries it, so no scope around
        // this node says it again.
        if let Some(why) = flow.failure.take() {
            ctx.trace.failed(Some(id), why);
        }
        ctx.trace.closed(
            id,
            status,
            elapsed.as_millis() as u64,
            None,
            opt_cost(flow.usage.cost),
            flow.usage.turns,
            flow.usage.tokens,
        );
        (flow, elapsed)
    }

    /// Emits one afkd-narrated line, the tag then `text`, on the run's narration channel; a
    /// no-op without one, or when the channel's level hides the tag. Narration rides stderr
    /// and is never indented.
    pub(super) fn narrate(ctx: &RunContext, tag_label: &str, text: &str) {
        if let Some(narration) = &ctx.narration {
            narration.narrate(tag_label, text);
        }
    }
}
