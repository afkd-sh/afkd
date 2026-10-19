//! The trace bracket the interpreter's leaves share (ADR-0068): a [`Flow`] carrying a
//! leaf's signal and the agent usage observed under it, and [`Interpreter::traced`],
//! which opens the leaf's node, runs it under the node and closes the node once.

use std::time::Duration;

use super::Interpreter;
use crate::context::RunContext;
use crate::log::LogStream;
use crate::narrate;
use crate::signal::Signal;
use crate::trace::{NodeKind, NodeStatus};

/// A trace node's `kind`, `label` and `detail`, known before its leaf runs.
pub(super) type Node = (NodeKind, String, String);

/// The result of running a leaf: the control-flow [`Signal`] plus the **aggregate agent
/// usage** observed in its dynamic extent — the cost, turns and tokens its node closes
/// with.
///
/// Only a send contributes a non-zero value (its `Finished` envelope cost/turns/tokens,
/// else the neutral zero/`None`); a scope passes its body's through. Turns/tokens use the
/// `Option`-aware present-only merge ([`add_opt`]) the dashboard already applies — this
/// is arithmetic on the values the envelope produced, not a new measurement.
pub(super) struct Flow {
    pub(super) signal: Signal,
    pub(super) cost: f64,
    pub(super) turns: Option<u32>,
    pub(super) tokens: Option<u64>,
    /// The trace node status the leaf wants its [`TraceEvent::Closed`](crate::trace::TraceEvent::Closed)
    /// to carry, when it is not derivable from [`signal`](Flow::signal). `None` ⇒ the
    /// open/close bracket derives it (`Proceed`/`Break` ⇒ `Ok`, `Fault` ⇒ `Failed`);
    /// `Some` overrides it — a send cut short on its deadline closes `Killed`.
    pub(super) node_status: Option<NodeStatus>,
    /// The exact span a **self-timing** leaf already measured for its narration line
    /// (ADR-0068: "feed the same value to `Closed`"), so the bracket reuses it rather than
    /// reading the clock a second time. `None` ⇒ the bracket measures the span itself.
    pub(super) node_elapsed: Option<Duration>,
}

impl Flow {
    /// A `Proceed` carrying no usage — the common leaf result.
    pub(super) fn proceed() -> Self {
        Self::of(Signal::Proceed)
    }

    /// A bare `signal` carrying no usage (a leaf fault).
    pub(super) fn of(signal: Signal) -> Self {
        Flow {
            signal,
            cost: 0.0,
            turns: None,
            tokens: None,
            node_status: None,
            node_elapsed: None,
        }
    }

    /// Carry `dur` as this leaf's already-measured node span, so the open/close bracket
    /// closes the node with the exact value the narration used (no second clock read).
    pub(super) fn timed(mut self, dur: Duration) -> Self {
        self.node_elapsed = Some(dur);
        self
    }

    /// Override the node status the bracket would otherwise derive from the signal — the
    /// `Killed` case the signal alone cannot express.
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

/// The trace node status a leaf's terminal [`Signal`] implies, when the leaf does not
/// override it (ADR-0068): a `Proceed`/`Break` succeeded, a `Fault` failed.
fn status_of(signal: &Signal) -> NodeStatus {
    match signal {
        Signal::Proceed | Signal::Break => NodeStatus::Ok,
        Signal::Fault(_) => NodeStatus::Failed,
    }
}

/// Map a summed subtree cost to the `Closed` event's `Option<f64>`: a zero cost (no agent
/// ran under this node) is `None`, so the tree's `OUT` column is left **blank** rather than
/// fabricating a `$0.00` (a genuine `Some(0.0)` cost would still render `$0.00`).
fn opt_cost(cost: f64) -> Option<f64> {
    if cost > 0.0 {
        Some(cost)
    } else {
        None
    }
}

/// A saturating add, so folding turns/tokens can never overflow on a runaway
/// count. Implemented for just the two envelope integer widths — a tiny local
/// trait keeps [`add_opt`] generic without pulling in `num-traits`.
pub(crate) trait SatAdd: Copy {
    fn sat_add(self, other: Self) -> Self;
}

impl SatAdd for u32 {
    fn sat_add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

impl SatAdd for u64 {
    fn sat_add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

/// The `Option`-aware present-only sum used to fold agent turns/tokens up the tree:
/// two present values add (saturating); a present and an absent yields the present
/// one; two absent stay absent. This mirrors the dashboard's "add only the
/// confirmed values" rule (the envelope-verification contract) exactly — so a run's
/// aggregate is `Some` only when at least one contributing agent confirmed the field.
pub(crate) fn add_opt<T: SatAdd>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.sat_add(b)),
        (a, b) => a.or(b),
    }
}

impl Interpreter<'_> {
    /// Runs `body`, **bracketing** it with the trace node `node` when there is one:
    /// [`opened`](crate::trace::TraceHandle::opened) before the body, one
    /// [`closed`](crate::trace::TraceHandle::closed) after — the single close site, so
    /// the many early returns inside a leaf (esp. a send's five arms) each need no
    /// `Closed` of their own. A leaf with no node runs straight through.
    ///
    /// The node's parent is the context's current node; the body runs under a child
    /// context whose current node is the freshly-opened id, so anything it opens parents
    /// onto this node. The span is the leaf's own measurement when it carried one
    /// (`node_elapsed`), else the bracket's `Clock` span; the status is the leaf's
    /// override (`node_status`) when set, else [`status_of`] the terminal signal. The
    /// cost/turns/tokens come straight off the [`Flow`].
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
        let flow = body(&ctx.with_node(id));
        let elapsed = span(&flow);
        let status = flow.node_status.unwrap_or_else(|| status_of(&flow.signal));
        ctx.trace.closed(
            id,
            status,
            elapsed.as_millis() as u64,
            None,
            opt_cost(flow.cost),
            flow.turns,
            flow.tokens,
        );
        (flow, elapsed)
    }

    /// Emit one afkd-narrated line into the run's per-service narration channel (the
    /// service-log overhaul): the aligned `tag_label` tag followed by `text`. A no-op
    /// when the context carries no narration channel (the headless-default / unit-test
    /// case). All afkd narration rides `LogStream::Stderr` (the convention shared with
    /// the command runner and the supervisor fault path) and wears **no** indentation
    /// — nesting is conveyed by tags alone.
    pub(super) fn narrate(&self, ctx: &RunContext, tag_label: &str, text: &str) {
        if let Some(narration) = &ctx.narration {
            narration.emit(
                LogStream::Stderr,
                &format!("{} {text}", narrate::tag(tag_label)),
            );
        }
    }
}
