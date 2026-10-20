//! A bounded, loss-tolerant per-service **run tree** (ADR-0068) — the structural
//! sibling of [`LogRing`](crate::logring::LogRing), folded from the `Frame::Trace`
//! stream the daemon fans over the control wire.
//!
//! **Pure**: no `ratatui`, no clock, no I/O — it folds engine
//! [`TraceEvent`](afkd_engine::trace::TraceEvent)s into a value the renderer (a later
//! change) reads. The `afkd top` client hangs one of these on each
//! [`CardModel`](crate::model::CardModel) and routes every inbound trace frame into
//! [`apply`](TraceTree::apply).
//!
//! **It tolerates loss** because trace frames take the lossy prune class (ADR-0068
//! decision 4): a busy agent bursts nodes and a slow client drops frames, so the fold
//! must reconcile the four gaps the ADR names, none of which may panic or fault:
//!
//! 1. a `Closed` for an id we never opened → **ignore**;
//! 2. an `Opened` whose `parent` we never saw → **attach it to the root as an orphan**;
//! 3. closing a node **implicitly closes any still-open descendant** as [`Unknown`](NodeStatus::Unknown);
//! 4. a node still open when the service next runs (a new root opens) → [`Unknown`](NodeStatus::Unknown).
//!
//! **It is bounded** like the log ring, but evicts a **whole completed root at a time**
//! (oldest first) so a run is never shown half-evicted — never a live run, never a
//! partial subtree.

use std::collections::BTreeMap;

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{
    NodeKind, NodeStatus as EngineNodeStatus, OutSize, TraceEvent, TraceNode as EngineTraceNode,
};

/// How many nodes a service's run tree retains before it evicts its oldest completed
/// root. Mirrors [`LOG_RING_CAPACITY`](crate::logring::LOG_RING_CAPACITY): generous
/// enough for a deep run's tree, bounded so a chatty agent cannot grow memory without
/// limit. The bound may be transiently exceeded rather than half-evict a live run.
///
/// It is also the **reader's** window bound: the on-attach disk backfill
/// (`afkd_app::backfill::tree_backfill_window`) walks a service's run dirs newest→oldest
/// until the kept nodes reach this same number, so a reconnecting client folds the runs a
/// client that stayed connected still retains — one bound, not a second constant that can
/// drift from it (which is why this is `pub` and re-exported from the crate root).
pub const TRACE_TREE_CAPACITY: usize = 2000;

/// A node's status in the folded tree: the engine's five terminal/transient states plus
/// the **client-only** [`Unknown`](NodeStatus::Unknown) — the reconciliation status the
/// fold assigns to a node abandoned by loss (rules 3 & 4), which the daemon never emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatus {
    /// The step succeeded.
    Ok,
    /// The step faulted.
    Failed,
    /// A guard evaluated false, so its body did not run.
    Skipped,
    /// afkd killed the step's child.
    Killed,
    /// The node is still open (no close observed yet).
    Running,
    /// The node was abandoned by the fold: a still-open descendant of a closed parent
    /// (rule 3), or a node left open when the service next run (rule 4). Never a
    /// status the daemon sends — the engine has no such variant.
    Unknown,
}

impl From<EngineNodeStatus> for NodeStatus {
    /// Map the engine's five emitted statuses 1:1. The client-only
    /// [`Unknown`](NodeStatus::Unknown) is never reached here — the engine cannot emit
    /// it — so it has no arm.
    fn from(status: EngineNodeStatus) -> Self {
        match status {
            EngineNodeStatus::Ok => NodeStatus::Ok,
            EngineNodeStatus::Failed => NodeStatus::Failed,
            EngineNodeStatus::Skipped => NodeStatus::Skipped,
            EngineNodeStatus::Killed => NodeStatus::Killed,
            EngineNodeStatus::Running => NodeStatus::Running,
        }
    }
}

/// One folded node in a run tree: its identity and pre-run facts (from the `Opened`),
/// its place in the tree (`parent`/`children`, both resolved by the fold), and its
/// per-close outcome (`status`/`elapsed_ms`/usage, filled on the `Closed`). Public
/// fields — the renderer (and the e2e) read the shape directly.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// The node's per-service monotonic id.
    pub id: u64,
    /// The enclosing node's id, or `None` for a root — including an **orphan** root the
    /// fold re-parented because its declared parent was never seen (rule 2).
    pub parent: Option<u64>,
    /// Which kind of step this node represents.
    pub kind: NodeKind,
    /// The node's headline label **as it opened** (the command line, agent/workflow name,
    /// …). Immutable once folded: [`open`](TraceTree::open)'s replay-dedup compares it to
    /// tell an identical backfill/live replay from a daemon restart (and wipes the tree on
    /// a mismatch), so a mid-step relabel must not touch it — it lands in
    /// [`relabel`](Node::relabel) instead.
    pub label: String,
    /// The live overlay on [`label`](Node::label): a `Relabeled` event's newer headline
    /// text (a `times` loop's pass counter), or `None` while the node still reads as it
    /// opened. The renderer shows this when set; the last one folded before the close is
    /// also the node's settled label.
    pub relabel: Option<String>,
    /// A secondary detail shown after the label; empty when there is nothing extra.
    pub detail: String,
    /// The civil time the node opened.
    pub at: StampTime,
    /// The node's children, in the order they opened.
    pub children: Vec<u64>,
    /// The node's status — [`Running`](NodeStatus::Running) until a `Closed` or a
    /// reconciliation (rules 3 & 4) settles it.
    pub status: NodeStatus,
    /// The engine-measured span the node took, in milliseconds (0 until closed).
    pub elapsed_ms: u64,
    /// The node's output size, or `None` when unmeasured/meaningless/unclosed.
    pub out: Option<OutSize>,
    /// The subtree's agent cost in USD, or `None`.
    pub cost: Option<f64>,
    /// The subtree's confirmed agent turn count, or `None`.
    pub turns: Option<u32>,
    /// The subtree's confirmed agent token total, or `None`.
    pub tokens: Option<u64>,
}

/// A service's folded run tree: the node set keyed by id, and the roots in open order
/// (each run is a root, plus any orphan the fold re-parented). Loss-tolerant and
/// bounded — see the module docs for the four reconciliation rules and the
/// whole-root eviction policy.
#[derive(Debug, Clone, Default)]
pub struct TraceTree {
    /// Every retained node, keyed by its per-service id.
    nodes: BTreeMap<u64, Node>,
    /// The root ids in the order they opened (oldest first) — the eviction order. In a
    /// **family** tree ([`apply_from`](Self::apply_from)) the order is each root's start
    /// instead, so two copies' runs read by when they began, however they arrived.
    roots: Vec<u64>,
    /// The source each node of a **family** tree was folded from — one slot per copy of a
    /// multi-copy service, minted by `family::FamilyTrace`. Filled only by
    /// [`apply_from`](Self::apply_from) and [`adopt`](Self::adopt), so a plain per-service
    /// tree keeps it empty and every node reads as source `0`.
    sources: BTreeMap<u64, u32>,
}

impl TraceTree {
    /// Fold one engine [`TraceEvent`] into the tree, reconciling loss per the four
    /// rules (module docs). Never panics; an event it cannot place is dropped, not an
    /// error.
    pub fn apply(&mut self, event: TraceEvent) {
        match event {
            TraceEvent::Opened { node, at } => self.open(node, at, None),
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            } => self.close(id, status, elapsed_ms, out, cost, turns, tokens),
            TraceEvent::Relabeled { id, label } => self.relabel(id, label),
        }
    }

    /// Fold one event of a **family** tree: the runs of every copy of a multi-copy service
    /// in one tree, each copy's events tagged with its `source` slot. The caller
    /// (`family::FamilyTrace`) has already remapped the copy's own ids onto one id space
    /// that only grows, so the generation guard in [`open`](Self::open) never fires here.
    ///
    /// Two rules read the source. Rule 4 (module docs) abandons only the still-open nodes
    /// **of the same source**: copies run side by side, so one copy's new run says nothing
    /// about its sibling's. And a root takes its place by **start** rather than by arrival,
    /// so the roots read in the order the runs began however the copies' backfills and
    /// live streams interleave. A close or relabel folds exactly as [`apply`](Self::apply)
    /// does.
    pub(crate) fn apply_from(&mut self, source: u32, event: TraceEvent) {
        match event {
            TraceEvent::Opened { node, at } => self.open(node, at, Some(source)),
            other => self.apply(other),
        }
    }

    /// Whether an `Opened` for `node` at `at` is an **identical replay** of the node already
    /// held under its id — same resolved parent, kind, label, detail and start. The one
    /// definition of "the same emit reaching the tree twice", read by [`open`](Self::open)'s
    /// replay no-op and by the family remap, which must tell a replay from a re-minted id
    /// before it hands the event on.
    pub(crate) fn is_replay(&self, node: &EngineTraceNode, at: StampTime) -> bool {
        let Some(existing) = self.nodes.get(&node.id) else {
            return false;
        };
        // Resolve the incoming's declared parent the way the insert will (rule 2), so an
        // orphan replayed identically still compares equal.
        let incoming_parent = node.parent.filter(|p| self.nodes.contains_key(p));
        existing.parent == incoming_parent
            && existing.kind == node.kind
            && existing.label == node.label
            && existing.detail == node.detail
            && existing.at == at
    }

    /// Stamp every node as folded from `source` — a family tree adopting the history one
    /// copy already held, its ids taken over unchanged.
    pub(crate) fn adopt(&mut self, source: u32) {
        for &id in self.nodes.keys() {
            self.sources.insert(id, source);
        }
    }

    /// Drop every node folded from `source`, and its roots: the copy's allocator was
    /// re-minted (a cold reload restaged it), so its old ids are about to be reused.
    pub(crate) fn drop_source(&mut self, source: u32) {
        let dropped: std::collections::BTreeSet<u64> = self
            .sources
            .iter()
            .filter(|&(_, &s)| s == source)
            .map(|(&id, _)| id)
            .collect();
        self.nodes.retain(|id, _| !dropped.contains(id));
        self.sources.retain(|id, _| !dropped.contains(id));
        self.roots.retain(|id| !dropped.contains(id));
        for node in self.nodes.values_mut() {
            node.children.retain(|id| !dropped.contains(id));
        }
    }

    /// Settle a retired copy's still-open nodes as [`Unknown`](NodeStatus::Unknown): the
    /// copy left the board, so no close is coming for them. Its runs stay as history.
    pub(crate) fn retire_source(&mut self, source: u32) {
        for (id, node) in &mut self.nodes {
            if node.status == NodeStatus::Running && self.sources.get(id) == Some(&source) {
                node.status = NodeStatus::Unknown;
            }
        }
    }

    /// The root ids, in open order (the eviction order).
    pub fn roots(&self) -> &[u64] {
        &self.roots
    }

    /// Borrow a node by id, or `None` if it is unknown or has been evicted.
    pub fn get(&self, id: u64) -> Option<&Node> {
        self.nodes.get(&id)
    }

    /// The greatest retained node id, or `None` for an empty tree. Ids are monotonic in
    /// open order (the per-service allocator, ADR-0068) and eviction drops whole oldest
    /// roots without reassigning ids, so the greatest key is the **newest-opened** node
    /// still retained — the growing edge follow mode anchors on.
    pub fn newest(&self) -> Option<u64> {
        self.nodes.keys().next_back().copied()
    }

    /// The id of the newest node **that has children**, within the newest run that has any
    /// nesting at all — or `None` when no retained node anywhere has children (every run is a
    /// lone childless node, or the tree is empty). This is the active-branch peek's anchor:
    /// the deepest container to roll leaves under.
    ///
    /// [`newest`](Self::newest) alone (the newest-*opened* node) is a poor anchor on a
    /// **finished** run — the last thing to open on the winning branch is often a shallow
    /// childless guard *beside* the interesting container, so rolling its parent's children
    /// rests one level too shallow (the finished agent hides its tool leaves). Descending to
    /// the newest node *with children* steps past that trailing guard to the real container.
    /// While a tool still streams, that same node (the agent) is still the newest container, so
    /// the growing edge is preserved — one rule covers live and finished.
    ///
    /// **Why the newest run *with content* rather than the newest run.** A tree unions all of a
    /// service's retained runs, and a run's root is childless for the whole window between its
    /// `Opened` and its first child's — so anchoring strictly on the newest root blanks the peek
    /// the instant a run starts (and, on a service that keeps opening bare containers, blanks it
    /// for good). Falling back to the newest root that actually contains nesting keeps showing
    /// the last real work; those rows are self-labelling (closed status + final durations), and
    /// they are superseded the moment the fresh run nests its first child.
    ///
    /// Sound because a node with children implies **every** ancestor up to its own root has
    /// children: the newest root with children is therefore the newest run holding any nesting,
    /// and every node-with-children whose id is `≥` that root belongs to it (a later run cannot
    /// hold one — its own root would then have children and be newer). So the anchor, its
    /// ancestors and its children are all inside one run; the peek can never mix two.
    /// `O(#roots from the end + trailing childless nodes in that run)` — the reverse `roots`
    /// scan short-circuits an all-childless tree without touching the node map at all.
    pub(crate) fn peek_container(&self) -> Option<u64> {
        let root_id = *self
            .roots
            .iter()
            .rev()
            .find(|id| self.nodes.get(id).is_some_and(|n| !n.children.is_empty()))?;
        self.nodes
            .range(root_id..)
            .rev()
            .find(|(_, n)| !n.children.is_empty())
            .map(|(&id, _)| id)
    }

    /// The latest run's roots — a `≤1`-element tail of [`roots`](Self::roots), empty for an
    /// empty tree. The peek's degrade rolls these instead of the whole retained
    /// [`roots`](Self::roots), which is a service's *entire* run history (one bare row per
    /// run), not one run's active branch.
    ///
    /// It is a `≤1`-element tail because the fold has no run boundary to group roots by: rule 4
    /// (module docs) treats **every** new root as the start of a run, and an orphan the fold
    /// re-rooted (rule 2) is indistinguishable from one, since its declared parent is discarded.
    /// So the newest root is the only root guaranteed to belong to the current run. The cost is
    /// that a *flat* multi-step run — whose top-level steps are each a root of their own —
    /// degrades to its newest step rather than its last few; the gain is that no run's rows can
    /// ever be mistaken for another's. A run with any nesting never reaches here at all
    /// ([`peek_container`](Self::peek_container) answers first), so this only trims the shallowest
    /// runs there are.
    pub(crate) fn latest_run_roots(&self) -> &[u64] {
        &self.roots[self.roots.len().saturating_sub(1)..]
    }

    /// The newest `n` retained nodes in **chronological** order (oldest→newest). Ids are
    /// monotonic in open order
    /// (the per-service allocator, ADR-0068), so the greatest keys are the most
    /// recently-opened nodes: take them off the tail of the id-ordered map, then re-reverse so
    /// the caller reads them top-to-bottom oldest→newest. Fewer than `n` nodes yields all of
    /// them; an empty tree yields an empty vector.
    pub fn recent(&self, n: usize) -> Vec<&Node> {
        let mut recent: Vec<&Node> = self.nodes.values().rev().take(n).collect();
        recent.reverse();
        recent
    }

    /// The number of retained nodes.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the tree holds no nodes (a fresh or fully-evicted tree).
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Whether an executing command/tool **leaf** is open right now — the `Liveness` cell
    /// freezes its silent-age facet while this holds (a running command is not dead air).
    /// A leaf is a still-[`Running`](NodeStatus::Running) node whose kind is the executing
    /// step ([`Cmd`](NodeKind::Cmd)/[`Tool`](NodeKind::Tool), the same pair treeview treats
    /// as a leaf). Container kinds — an [`Agent`](NodeKind::Agent) open between tool calls,
    /// a [`Workflow`](NodeKind::Workflow) — deliberately don't count: a quiet agent with no
    /// open leaf still climbs, preserving the genuine gone-silent signal.
    pub(crate) fn has_open_leaf(&self) -> bool {
        self.nodes.values().any(|n| {
            n.status == NodeStatus::Running && matches!(n.kind, NodeKind::Cmd | NodeKind::Tool)
        })
    }

    /// Fold an `Opened`: a new run's root (rule 4) first abandons every node still open
    /// from a prior run; then the node is inserted, linked to its parent (or re-parented
    /// as an orphan root when the parent is unknown — rule 2), and the bound enforced.
    fn open(&mut self, node: EngineTraceNode, at: StampTime, source: Option<u32>) {
        // Reopen of an id we already hold splits two ways (ADR-0068), because a busy
        // service's in-progress run is now backfilled from disk *and* streamed live, so
        // the `[register, disk-read]` overlap window replays a handful of the same
        // `Opened`s twice:
        //
        // - **Identical replay → no-op.** Within one daemon generation the per-service id
        //   allocator is strictly monotonic and never re-mints an id, so a same-id
        //   `Opened` carrying the same parent/kind/label/detail/`at` is the *same emit*
        //   reaching the tree twice through that overlap. Dropping it leaves the already
        //   folded node (and its since-attached children/close) untouched — no wipe, no
        //   duplicate sibling.
        // - **Genuinely different node → reset.** A same id with a different shape can only
        //   mean the daemon **restarted** and reset its counter to 1, the fresh
        //   post-restart run re-using the low id range a completed backfilled run left
        //   behind. Clear the stale tree and rebuild from this fresh root so the re-opened
        //   id never double-links. Across a real restart the re-mint has a later
        //   wall-clock `at` (seconds apart), so `at` discriminates it even when the label
        //   repeats.
        //
        // The check runs **before** rule 4 below so an identical replayed root does not
        // spuriously abandon still-open siblings opened live since the backfill.
        if self.is_replay(&node, at) {
            return;
        }
        // **The generation guard.** An exact id *collision* is the wrong detector for a
        // re-minted allocator, and it is the id **regression at a root** that is the real
        // one: the per-service id allocator is re-minted on every daemon boot and every cold
        // reload (`TraceHandle::new`), and within one generation ids strictly increase in
        // open order — an invariant `newest`/`recent`/`peek_container` all read as "opened
        // later". So a root whose id is at or below the frontier can only come from a fresh
        // allocator. Detecting it by collision alone misses two ways: the older generation's
        // *low* ids age out of the reader's window, so its first collision lands wherever the
        // new counter re-enters the retained range — **mid-run**, wiping the live run's own
        // ancestors and leaving every later event to re-root as an orphan; and two
        // generations whose retained ranges do not overlap collide not at all, so yesterday's
        // high ids masquerade as the newest nodes and the peek anchors on yesterday's run.
        //
        // Scoped to **declared** roots (`node.parent`, not rule 2's resolved parent): a
        // re-mint always begins with a fresh run root, while an orphan whose parent was lost
        // must never wipe the tree, and a lower id arriving *inside* a run could only come
        // from an emit-order race between `in_parallel` branches (`TraceHandle::opened`'s
        // `fetch_add` and `sink.emit` are not one atomic step) — never seen in a real trace,
        // and not worth risking a full-tree wipe over.
        let regressed_root =
            node.parent.is_none() && self.newest().is_some_and(|newest| node.id <= newest);
        if regressed_root || self.nodes.contains_key(&node.id) {
            self.nodes.clear();
            self.roots.clear();
        }
        // Rule 4: a new root means the previous run is over. Runs are sequential, so any
        // node still `Running` when a fresh root opens was abandoned mid-flight (its close
        // was lost) — mark it `Unknown`.
        // In a family tree only the new root's own source is over: a sibling copy's run
        // goes on beside it.
        if node.parent.is_none() {
            for (id, existing) in &mut self.nodes {
                let same_source = source.is_none_or(|s| self.sources.get(id) == Some(&s));
                if existing.status == NodeStatus::Running && same_source {
                    existing.status = NodeStatus::Unknown;
                }
            }
        }

        // Rule 2: a declared parent we never saw (its `Opened` was dropped) makes this an
        // orphan — attach it to the root rather than lose the subtree.
        let parent = match node.parent {
            Some(p) if self.nodes.contains_key(&p) => Some(p),
            _ => None,
        };
        let id = node.id;
        match parent {
            Some(p) => {
                if let Some(parent_node) = self.nodes.get_mut(&p) {
                    parent_node.children.push(id);
                }
            }
            None => match source {
                None => self.roots.push(id),
                // A family root lands at its start, after any root that began at the same
                // instant — so equal starts keep arrival order.
                Some(_) => {
                    let key = start_key(&at);
                    let pos = self.roots.partition_point(|root| {
                        self.nodes
                            .get(root)
                            .is_some_and(|n| start_key(&n.at) <= key)
                    });
                    self.roots.insert(pos, id);
                }
            },
        }
        if let Some(source) = source {
            self.sources.insert(id, source);
        }
        self.nodes.insert(
            id,
            Node {
                id,
                parent,
                kind: node.kind,
                label: node.label,
                relabel: None,
                detail: node.detail,
                at,
                children: Vec::new(),
                status: NodeStatus::Running,
                elapsed_ms: 0,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        self.evict_to_capacity();
    }

    /// Fold a `Closed`: a close for an id we never opened is ignored (rule 1); otherwise
    /// every still-open descendant is abandoned as `Unknown` (rule 3, a lost child close)
    /// and the node itself takes its terminal outcome.
    #[allow(clippy::too_many_arguments)]
    fn close(
        &mut self,
        id: u64,
        status: EngineNodeStatus,
        elapsed_ms: u64,
        out: Option<OutSize>,
        cost: Option<f64>,
        turns: Option<u32>,
        tokens: Option<u64>,
    ) {
        // Rule 1: a close for an id we never opened (its `Opened` was lost, or it is a
        // sentinel from a skew-degraded frame) is simply dropped.
        if !self.nodes.contains_key(&id) {
            return;
        }
        // Rule 3: closing a node implicitly closes any descendant still open — its own
        // `Closed` was lost, so the parent's close abandons it.
        self.cascade_unknown(id);
        if let Some(node) = self.nodes.get_mut(&id) {
            node.status = NodeStatus::from(status);
            node.elapsed_ms = elapsed_ms;
            node.out = out;
            node.cost = cost;
            node.turns = turns;
            node.tokens = tokens;
        }
    }

    /// Fold a `Relabeled`: overlay the node's live headline text. A relabel for an id we
    /// never opened is ignored (rule 1's posture — the fold drops what it cannot place),
    /// and the as-opened [`label`](Node::label) is deliberately left untouched so the
    /// replay-dedup in [`open`](Self::open) keeps comparing the same fact.
    fn relabel(&mut self, id: u64, label: String) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.relabel = Some(label);
        }
    }

    /// Rule 3: walk the subtree under `id` (not `id` itself) and mark every node still
    /// `Running` as `Unknown`. Iterative, so a deep tree never overflows the stack.
    fn cascade_unknown(&mut self, id: u64) {
        let mut stack: Vec<u64> = self
            .nodes
            .get(&id)
            .map(|node| node.children.clone())
            .unwrap_or_default();
        while let Some(child_id) = stack.pop() {
            if let Some(child) = self.nodes.get_mut(&child_id) {
                if child.status == NodeStatus::Running {
                    child.status = NodeStatus::Unknown;
                }
                stack.extend(child.children.iter().copied());
            }
        }
    }

    /// Enforce the node bound (ADR-0068): while over capacity, drop the **oldest
    /// completed root** and its whole subtree. A run at a time — a live (`Running`) root
    /// is never evicted and no subtree is half-removed, so the tree may transiently
    /// exceed the cap rather than show a partial run. Stops if no completed root exists.
    fn evict_to_capacity(&mut self) {
        while self.nodes.len() > TRACE_TREE_CAPACITY {
            let Some(pos) = self.roots.iter().position(|root| {
                self.nodes
                    .get(root)
                    .is_some_and(|node| node.status != NodeStatus::Running)
            }) else {
                // No completed root to reclaim — never evict the live run.
                break;
            };
            let root = self.roots.remove(pos);
            let mut stack = vec![root];
            while let Some(id) = stack.pop() {
                self.sources.remove(&id);
                if let Some(node) = self.nodes.remove(&id) {
                    stack.extend(node.children);
                }
            }
        }
    }
}

/// A node's start as a sortable key: [`StampTime`]'s fields, most significant first, down to
/// the millisecond. The engine type derives no `Ord`, and a family tree is the one reader that
/// orders by it.
fn start_key(at: &StampTime) -> (i32, u8, u8, u8, u8, u8, u16) {
    (
        at.year, at.month, at.day, at.hour, at.minute, at.second, at.millis,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed civil stamp for the fold tests.
    fn stamp() -> StampTime {
        StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 250,
        }
    }

    /// An `Opened` for node `id` under `parent`, a `Cmd` labelled `label`.
    fn opened(id: u64, parent: Option<u64>, label: &str) -> TraceEvent {
        TraceEvent::Opened {
            node: EngineTraceNode {
                id,
                parent,
                kind: NodeKind::Cmd,
                label: label.into(),
                detail: String::new(),
            },
            at: stamp(),
        }
    }

    /// An `Opened` for node `id` under `parent`, of an explicit `kind`.
    fn opened_kind(id: u64, parent: Option<u64>, kind: NodeKind) -> TraceEvent {
        TraceEvent::Opened {
            node: EngineTraceNode {
                id,
                parent,
                kind,
                label: "n".into(),
                detail: String::new(),
            },
            at: stamp(),
        }
    }

    /// A `Closed` for node `id`, status `Ok`, no usage.
    fn closed(id: u64) -> TraceEvent {
        TraceEvent::Closed {
            id,
            status: EngineNodeStatus::Ok,
            elapsed_ms: 1,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        }
    }

    #[test]
    fn folds_a_nested_open_close_run() {
        // The happy path: a root with two children folds into a 3-node tree, the children
        // hang under the root in open order, and each node takes its close status.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "a"));
        tree.apply(opened(3, Some(1), "b"));
        tree.apply(closed(2));
        tree.apply(closed(3));
        tree.apply(closed(1));

        assert_eq!(tree.roots(), &[1]);
        assert_eq!(tree.len(), 3);
        let root = tree.get(1).expect("root");
        assert_eq!(root.children, vec![2, 3]);
        assert_eq!(root.status, NodeStatus::Ok);
        assert_eq!(tree.get(2).expect("child a").status, NodeStatus::Ok);
    }

    /// A `Relabeled` for node `id`.
    fn relabeled(id: u64, label: &str) -> TraceEvent {
        TraceEvent::Relabeled {
            id,
            label: label.into(),
        }
    }

    #[test]
    fn a_relabel_overlays_the_label_without_touching_it() {
        // A running `times` loop relabels once per pass. The overlay lands in `relabel`,
        // the as-opened `label` is untouched (the replay-dedup in `open` compares it), the
        // node stays `Running`, and the last overlay survives the close as the settled
        // label — a `break` on pass 2 of 3 never claims the full count.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "times 3"));
        tree.apply(relabeled(2, "times 1/3"));
        tree.apply(relabeled(2, "times 2/3"));

        let loop_node = tree.get(2).expect("loop node");
        assert_eq!(
            loop_node.label, "times 3",
            "the as-opened label is immutable"
        );
        assert_eq!(loop_node.relabel.as_deref(), Some("times 2/3"));
        assert_eq!(loop_node.status, NodeStatus::Running);

        tree.apply(closed(2));
        let closed_node = tree.get(2).expect("loop node");
        assert_eq!(
            closed_node.relabel.as_deref(),
            Some("times 2/3"),
            "the last live relabel is the closed node's settled label",
        );
        assert_eq!(closed_node.status, NodeStatus::Ok);
    }

    #[test]
    fn a_relabel_for_an_unknown_id_is_ignored() {
        // Rule 1's posture: an event for an id the fold never opened (its `Opened` was
        // dropped, or the id was evicted) is silently discarded — no panic, no phantom.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(relabeled(99, "times 2/3"));

        assert_eq!(tree.len(), 1);
        assert_eq!(tree.get(1).expect("root").relabel, None);
    }

    #[test]
    fn an_orphan_opened_attaches_to_the_root() {
        // Rule 2: an `Opened` whose parent was never seen (its open was lost) becomes an
        // orphan root, so the subtree is kept rather than dropped.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        // Node 2's declared parent (99) was never opened — it is re-parented to the root.
        tree.apply(opened(2, Some(99), "orphan"));

        assert_eq!(tree.roots(), &[1, 2]);
        let orphan = tree.get(2).expect("orphan");
        assert_eq!(orphan.parent, None, "an unknown parent is re-rooted");
    }

    #[test]
    fn a_close_for_an_unknown_id_is_ignored() {
        // Rule 1: a `Closed` for an id we never opened is dropped — no panic, no phantom
        // node, the tree is untouched.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(closed(404));

        assert_eq!(tree.len(), 1);
        assert!(tree.get(404).is_none());
        assert_eq!(tree.get(1).expect("root").status, NodeStatus::Running);
    }

    #[test]
    fn closing_a_parent_cascades_open_descendants_to_unknown() {
        // Rule 3: a child's `Closed` was lost, so when its parent closes the still-open
        // descendant (and grandchild) are reconciled to `Unknown`, not left `Running`.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "child"));
        tree.apply(opened(3, Some(2), "grandchild"));
        // Close the root without ever closing 2 or 3.
        tree.apply(closed(1));

        assert_eq!(tree.get(1).expect("root").status, NodeStatus::Ok);
        assert_eq!(
            tree.get(2).expect("child").status,
            NodeStatus::Unknown,
            "an open child of a closed parent is Unknown"
        );
        assert_eq!(
            tree.get(3).expect("grandchild").status,
            NodeStatus::Unknown,
            "the cascade reaches the whole subtree"
        );
    }

    #[test]
    fn a_still_open_node_at_the_next_run_becomes_unknown() {
        // Rule 4: a node left open when the service next runs (a new root opens) is
        // abandoned to `Unknown` — its close was lost with the prior run.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "run-one"));
        tree.apply(opened(2, Some(1), "still-open"));
        // A fresh run opens a new root; the prior run's open nodes are abandoned.
        tree.apply(opened(3, None, "run-two"));

        assert_eq!(tree.get(1).expect("root one").status, NodeStatus::Unknown);
        assert_eq!(tree.get(2).expect("open child").status, NodeStatus::Unknown);
        assert_eq!(
            tree.get(3).expect("root two").status,
            NodeStatus::Running,
            "the fresh run's root stays Running"
        );
    }

    #[test]
    fn has_open_leaf_tracks_executing_command_leaves() {
        // The `Liveness` freeze query: true iff a still-Running Cmd/Tool leaf is open. A
        // container (Agent/Workflow) never counts, so the genuine silent-agent signal — a
        // `run_agent` gone quiet between tool calls — still climbs.
        let mut tree = TraceTree::default();
        assert!(!tree.has_open_leaf(), "an empty tree has no open leaf");

        // An executing command leaf → frozen.
        tree.apply(opened_kind(1, None, NodeKind::Cmd));
        assert!(tree.has_open_leaf(), "an open Cmd leaf is executing");
        tree.apply(closed(1));
        assert!(
            !tree.has_open_leaf(),
            "a closed Cmd leaf no longer executes"
        );

        // An agent container open with no leaf under it → NOT frozen (the quiet-agent signal).
        tree.apply(opened_kind(2, None, NodeKind::Agent));
        assert!(
            !tree.has_open_leaf(),
            "an open Agent between tool calls is not a leaf — its age still climbs"
        );

        // A tool call opens under the agent → frozen while it runs.
        tree.apply(opened_kind(3, Some(2), NodeKind::Tool));
        assert!(tree.has_open_leaf(), "an open Tool leaf is executing");
        // Close the tool; the agent stays open but silent → climbs again.
        tree.apply(closed(3));
        assert!(
            !tree.has_open_leaf(),
            "the agent is quiet again once its tool leaf closes"
        );
    }

    #[test]
    fn newest_is_the_greatest_retained_id() {
        // The frontier anchor (ADR-0068): ids are monotonic in open order, so `newest` is
        // the last-opened node regardless of close order or tree shape.
        let mut tree = TraceTree::default();
        assert_eq!(tree.newest(), None, "an empty tree has no newest node");
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "a"));
        tree.apply(opened(3, Some(1), "b"));
        assert_eq!(tree.newest(), Some(3), "the last-opened node");
        // Closing a node does not change which id is newest.
        tree.apply(closed(3));
        assert_eq!(tree.newest(), Some(3), "a close leaves the id retained");
    }

    #[test]
    fn peek_container_none_for_empty_and_lone_leaf() {
        // No nodes, and a single childless root, both have no container to roll leaves under.
        let mut tree = TraceTree::default();
        assert_eq!(
            tree.peek_container(),
            None,
            "an empty tree has no container"
        );
        tree.apply(opened(1, None, "lone"));
        assert_eq!(
            tree.peek_container(),
            None,
            "a lone childless leaf is not its own container"
        );
    }

    #[test]
    fn peek_container_descends_past_a_trailing_guard_to_the_agent() {
        // The finished-run fix: newest-opened is a shallow childless guard beside the agent, but
        // the container must be the deep agent (newest node *with* children), not the guard's
        // shallow parent. wf(1) → wf(2) → { agent(3) → tools 4,5, then trailing guard 6 }.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow));
        tree.apply(opened_kind(2, Some(1), NodeKind::Workflow));
        tree.apply(opened_kind(3, Some(2), NodeKind::Agent));
        tree.apply(opened(4, Some(3), "tool a"));
        tree.apply(opened(5, Some(3), "tool b"));
        tree.apply(opened(6, Some(2), "guard")); // newest-opened, childless, sibling of the agent
        for id in [4, 5, 3, 6, 2, 1] {
            tree.apply(closed(id));
        }
        assert_eq!(
            tree.peek_container(),
            Some(3),
            "the newest node with children is the agent, not the guard's parent"
        );
    }

    #[test]
    fn peek_container_falls_back_past_a_childless_newest_root() {
        // A freshly-opened childless root must not blind the anchor to the run that has content:
        // run A wf(1) → agent(2) → tool(3) (closed), then run B is a bare root(4) with nothing
        // in it yet. The anchor is A's agent.
        //
        // This replaces `peek_container_is_scoped_to_the_newest_run`, which asserted `None` here
        // ("the stale run's agent must not leak in"). That is the codified form of the bug: a
        // root is childless for the whole window between its `Opened` and its first child's, so
        // scoping the anchor to the newest root blanks the peek exactly when a run starts. The
        // previous run's tail is self-labelling (closed status, final durations) and is
        // superseded the moment B nests its first child.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow));
        tree.apply(opened_kind(2, Some(1), NodeKind::Agent));
        tree.apply(opened(3, Some(2), "tool"));
        for id in [3, 2, 1] {
            tree.apply(closed(id));
        }
        tree.apply(opened(4, None, "later lone run"));
        assert_eq!(
            tree.peek_container(),
            Some(2),
            "the newest root has no content yet; anchor on the newest run that does"
        );
        // …and once B nests, it supersedes A immediately — the anchor never mixes two runs.
        tree.apply(opened(5, Some(4), "tool in the fresh run"));
        assert_eq!(
            tree.peek_container(),
            Some(4),
            "the fresh run wins the instant it has a child"
        );
    }

    #[test]
    fn latest_run_roots_is_the_newest_root_only() {
        // The peek degrade's scoping unit: the fold reads every new root as a fresh run (rule
        // 4), so the newest root is the only one that certainly belongs to the current run —
        // never the whole retained cross-run history.
        let mut tree = TraceTree::default();
        assert_eq!(
            tree.latest_run_roots(),
            &[] as &[u64],
            "an empty tree has no latest run"
        );
        for id in 1..=3 {
            tree.apply(opened(id, None, "run"));
        }
        assert_eq!(tree.roots(), &[1, 2, 3], "three roots are retained");
        assert_eq!(tree.latest_run_roots(), &[3], "only the newest one");
    }

    #[test]
    fn evicts_whole_completed_roots_oldest_first() {
        // Pushing many small completed roots past the cap evicts whole roots (oldest
        // first) — never a partial subtree. Each root here is a 2-node run (root + child).
        let mut tree = TraceTree::default();
        let mut id = 1u64;
        let runs = TRACE_TREE_CAPACITY; // 2 nodes each ⇒ well past the cap
        for _ in 0..runs {
            let root = id;
            let child = id + 1;
            id += 2;
            tree.apply(opened(root, None, "run"));
            tree.apply(opened(child, Some(root), "step"));
            tree.apply(closed(child));
            tree.apply(closed(root));
        }

        assert!(
            tree.len() <= TRACE_TREE_CAPACITY,
            "the tree stays within the cap: {}",
            tree.len()
        );
        // Every surviving root's subtree is intact — no child id dangles at a missing node.
        for &root in tree.roots() {
            let node = tree.get(root).expect("a surviving root");
            for &child in &node.children {
                assert!(
                    tree.get(child).is_some(),
                    "a surviving root {root} points at an evicted child {child}"
                );
            }
        }
        // The oldest run (root id 1) fell off first.
        assert!(
            tree.get(1).is_none(),
            "the oldest completed root was evicted"
        );
    }

    #[test]
    fn a_single_live_run_over_cap_is_never_half_evicted() {
        // A single open run larger than the cap is not partially
        // evicted — there is no completed root to reclaim, so the tree exceeds the cap
        // transiently rather than show a half-removed live run.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        for child in 2..=(TRACE_TREE_CAPACITY as u64 + 100) {
            tree.apply(opened(child, Some(1), "step"));
        }

        assert!(
            tree.len() > TRACE_TREE_CAPACITY,
            "a live run is kept whole even over the cap"
        );
        assert_eq!(tree.roots(), &[1], "the live root survives");
        // Every child still resolves — nothing was half-evicted.
        let root = tree.get(1).expect("live root");
        assert_eq!(root.children.len(), TRACE_TREE_CAPACITY + 99);
    }

    #[test]
    fn recent_returns_the_newest_n_oldest_first() {
        // The peek window: `recent(n)` keeps the newest `n` opened nodes, returned
        // chronologically (oldest→newest) so the caller renders them top-to-bottom.
        let mut tree = TraceTree::default();
        for id in 1..=7u64 {
            tree.apply(opened(id, None, &format!("node-{id}")));
        }
        let recent = tree.recent(3);
        let labels: Vec<&str> = recent.iter().map(|n| n.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["node-5", "node-6", "node-7"],
            "the newest 3, oldest→newest"
        );

        // Fewer nodes than asked for yields all of them, still oldest→newest.
        let mut small = TraceTree::default();
        small.apply(opened(1, None, "only"));
        assert_eq!(small.recent(5).len(), 1);
        assert_eq!(small.recent(5)[0].label, "only");

        // An empty tree yields nothing.
        assert!(TraceTree::default().recent(5).is_empty());
    }

    #[test]
    fn a_reopened_id_resets_the_tree_to_the_fresh_root() {
        // The cross-restart backfill case (ADR-0068): a client seeds the tree from a
        // completed run's persisted trace (low ids `{1,2,3}`, all closed), then the daemon
        // restarts and its per-service id counter resets to 1, so the fresh live run's root
        // re-opens id 1. Reset-on-reopen clears the stale run and rebuilds from the live
        // root: exactly one root, no dangling backfilled nodes, and `newest`/`recent` track
        // the live run.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "backfilled-root"));
        tree.apply(opened(2, Some(1), "backfilled-a"));
        tree.apply(opened(3, Some(1), "backfilled-b"));
        tree.apply(closed(2));
        tree.apply(closed(3));
        tree.apply(closed(1));

        // The fresh post-restart run re-uses id 1 as its root, then opens a child (id 2).
        tree.apply(opened(1, None, "live-root"));
        tree.apply(opened(2, Some(1), "live-a"));

        assert_eq!(
            tree.roots(),
            &[1],
            "no duplicate root — the stale run was cleared"
        );
        assert_eq!(tree.len(), 2, "only the live run remains");
        assert_eq!(tree.get(1).expect("live root").label, "live-root");
        assert_eq!(tree.get(1).expect("live root").children, vec![2]);
        assert_eq!(tree.newest(), Some(2), "the frontier tracks the live run");
        let labels: Vec<&str> = tree.recent(5).iter().map(|n| n.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["live-root", "live-a"],
            "recent holds only the live run, no stale leftovers"
        );
    }

    #[test]
    fn a_smaller_reopened_run_leaves_no_high_leftovers() {
        // The other shape: a large backfilled run (ids 1..=5) is superseded by a smaller
        // post-restart run (root id 1 only). The reset drops the whole stale run, so a high
        // stale id (5) never lingers in `newest`/`recent` to pollute the frontier.
        let mut tree = TraceTree::default();
        for id in 1..=5u64 {
            let parent = (id > 1).then_some(1);
            tree.apply(opened(id, parent, &format!("stale-{id}")));
        }
        for id in 1..=5u64 {
            tree.apply(closed(id));
        }

        tree.apply(opened(1, None, "live-only"));

        assert_eq!(tree.roots(), &[1]);
        assert_eq!(tree.len(), 1, "the whole stale run was cleared");
        assert_eq!(tree.newest(), Some(1), "no high stale id lingers");
        assert_eq!(tree.recent(5).len(), 1);
        assert_eq!(tree.recent(5)[0].label, "live-only");
    }

    #[test]
    fn reopening_an_identical_node_is_a_noop() {
        // The backfill↔live overlap (a busy service's in-progress run is read from disk AND
        // streamed live): the same `Opened` reaches the tree twice. A byte-identical replay
        // is a no-op — it must NOT wipe the tree (the reset path) nor duplicate the node.
        // The wedged e2e cannot exercise this (a parked service emits nothing during the
        // attach window), so it is proven here.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "cat wedge.fifo")); // still open — a mid-run leaf

        // The overlap replays both `Opened`s verbatim.
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "cat wedge.fifo"));

        assert_eq!(tree.roots(), &[1], "still one root — no wipe, no dup root");
        assert_eq!(tree.len(), 2, "no duplicate node folded");
        assert_eq!(
            tree.get(1).expect("root").children,
            vec![2],
            "the root keeps exactly one child, not doubled"
        );
        assert_eq!(
            tree.get(2).expect("leaf").status,
            NodeStatus::Running,
            "the still-open leaf stays Running — the replay did not abandon it"
        );

        // A live close for the replayed id then settles it in place.
        tree.apply(closed(2));
        assert_eq!(tree.len(), 2, "the close did not add a sibling");
        assert_eq!(tree.get(2).expect("leaf").status, NodeStatus::Ok);
    }

    #[test]
    fn replaying_an_opened_after_a_relabel_is_still_a_noop() {
        // The hazard the overlay field exists for: a busy service's in-progress `times`
        // loop is backfilled (opened + relabels) and then replayed live (the same
        // `Opened`). Because the relabel never touches `label`, the dedup still compares
        // `times 3 == times 3` and no-ops — a relabel that overwrote `label` would compare
        // `times 2/3 != times 3` and wipe the whole tree.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "times 3"));
        tree.apply(relabeled(2, "times 2/3"));

        tree.apply(opened(1, None, "wf"));
        tree.apply(opened(2, Some(1), "times 3"));

        assert_eq!(tree.roots(), &[1], "no wipe across the overlap");
        assert_eq!(tree.len(), 2, "no duplicate loop node");
        assert_eq!(
            tree.get(2).expect("loop node").relabel.as_deref(),
            Some("times 2/3"),
            "the replayed open left the live pass counter in place",
        );
    }

    #[test]
    fn reopening_a_same_id_with_a_later_stamp_resets() {
        // The restart discriminator is the wall-clock `at`, not just the label: a same-id,
        // same-label `Opened` with a *later* stamp is a genuine re-mint (a daemon restart
        // seconds later), so it resets the stale tree rather than being treated as a replay.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "poll"));
        tree.apply(opened(2, Some(1), "child"));
        tree.apply(closed(2));
        tree.apply(closed(1));

        // Same id 1, same label "poll", but a later civil stamp → a fresh generation.
        let later = StampTime {
            second: 20,
            ..stamp()
        };
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Cmd,
                label: "poll".into(),
                detail: String::new(),
            },
            at: later,
        });

        assert_eq!(tree.roots(), &[1], "the stale run was cleared");
        assert_eq!(tree.len(), 1, "only the fresh root remains");
        assert_eq!(tree.get(1).expect("fresh root").at, later);
    }

    #[test]
    fn a_regressed_root_id_resets_the_tree_to_the_new_generation() {
        // The generation guard, on the case an id *collision* cannot see at all: the retained
        // window holds the tail of an older daemon generation (its low ids aged out of the
        // reader's window, so it starts at 115), and the fresh generation's first run opens
        // root id 2. Nothing collides — under reset-on-reopen alone the two generations would
        // simply coexist, and `newest`/`peek_container` would keep anchoring on the *older*
        // one's higher ids. A parentless `Opened` at or below the frontier is a re-minted
        // allocator, so the tree wipes and rebuilds from it.
        let mut tree = TraceTree::default();
        tree.apply(opened(115, None, "genA-wf"));
        tree.apply(opened(116, Some(115), "genA-agent"));
        tree.apply(opened(117, Some(116), "Bash cargo test -p afkd-tui"));
        tree.apply(closed(117));
        tree.apply(closed(116));
        tree.apply(closed(115));
        assert_eq!(tree.newest(), Some(117), "gen A holds the frontier");

        // Gen B's first run: a fresh root at id 2, colliding with nothing gen A holds.
        tree.apply(opened(2, None, "genB-wf"));
        tree.apply(opened(3, Some(2), "genB-agent"));

        assert_eq!(tree.roots(), &[2], "only gen B's root survives");
        assert_eq!(tree.len(), 2, "gen A's whole run was cleared");
        assert!(tree.get(115).is_none(), "no gen A node lingers");
        assert_eq!(tree.newest(), Some(3), "the frontier tracks gen B");
        assert_eq!(
            tree.peek_container(),
            Some(2),
            "the peek anchors inside gen B, not on gen A's deeper run",
        );
    }

    #[test]
    fn a_root_id_above_newest_never_resets() {
        // The guard's other side: within one generation ids strictly increase, so a legitimate
        // next run opens a root *above* the frontier and the retained history must survive
        // untouched. This is the normal-operation path — the guard may never fire on it.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "run-1"));
        tree.apply(opened(2, Some(1), "step"));
        tree.apply(closed(2));
        tree.apply(closed(1));

        tree.apply(opened(3, None, "run-2"));

        assert_eq!(tree.roots(), &[1, 3], "both runs are retained");
        assert_eq!(tree.len(), 3, "nothing was wiped");
        assert_eq!(tree.get(1).expect("the first run").children, vec![2]);
    }

    #[test]
    fn an_identical_replayed_root_below_newest_is_still_a_noop() {
        // Order inside `open` is load-bearing: the identical-replay dedup runs **before** the
        // generation guard. A busy service's in-progress run is backfilled from disk *and*
        // streamed live, so the overlap replays an earlier root (id 1) while the frontier has
        // already moved past it — which the guard, read alone, would call a regression and wipe
        // the whole tree over. The dedup wins: no wipe, no duplicate, children and closes intact.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "init-guard"));
        tree.apply(closed(1));
        tree.apply(opened(2, None, "run"));
        tree.apply(opened(3, Some(2), "step"));
        tree.apply(opened(4, Some(2), "cat wedge.fifo"));
        assert_eq!(tree.newest(), Some(4));

        // The overlap replays the init root verbatim, well below the frontier.
        tree.apply(opened(1, None, "init-guard"));

        assert_eq!(tree.roots(), &[1, 2], "no wipe — both roots stand");
        assert_eq!(tree.len(), 4, "no duplicate node folded");
        assert_eq!(
            tree.get(1).expect("the replayed root").status,
            NodeStatus::Ok,
            "the replay left the already-folded close in place",
        );
        assert_eq!(tree.get(2).expect("the run").children, vec![3, 4]);
        assert_eq!(
            tree.get(4).expect("the open leaf").status,
            NodeStatus::Running,
            "and did not abandon the still-open leaf via rule 4",
        );
    }

    #[test]
    fn a_non_root_opened_with_a_low_id_never_resets() {
        // The guard is scoped to **declared** roots (`node.parent`), not rule 2's resolved one.
        // Two low-id non-roots that must never wipe the tree: one whose declared parent is held
        // (a plain child), and one whose declared parent was lost to frame loss — rule 2 re-roots
        // that orphan, so its *resolved* parent is `None` and a guard reading the resolved field
        // would wipe the live run over it.
        let mut tree = TraceTree::default();
        tree.apply(opened(10, None, "wf"));
        tree.apply(opened(11, Some(10), "agent"));
        tree.apply(opened(12, Some(11), "Read …/crates/tui/src/tracetree.rs"));
        assert_eq!(tree.newest(), Some(12));

        // A child declaring a held parent, id below the frontier (an `in_parallel` emit race).
        tree.apply(opened(
            5,
            Some(11),
            "Bash rg -n 'generation' crates/tui/src",
        ));
        assert_eq!(tree.len(), 4, "the low-id child folded, nothing wiped");
        assert_eq!(
            tree.get(11).expect("agent").children,
            vec![12, 5],
            "it hangs under its declared parent, in open order",
        );

        // An orphan: a low id declaring a parent the tree never saw. Rule 2 re-roots it.
        tree.apply(opened(6, Some(999), "Edit …/crates/app/src/backfill.rs"));
        assert_eq!(tree.len(), 5, "the orphan folded too — still no wipe");
        assert_eq!(
            tree.roots(),
            &[10, 6],
            "the orphan is re-rooted beside the live run, not in place of it",
        );
        assert!(
            tree.get(6).expect("orphan").parent.is_none(),
            "rule 2 discarded its unknown declared parent",
        );
        assert_eq!(
            tree.get(10).expect("the live run's root").label,
            "wf",
            "the live run's own ancestors survived the orphan",
        );
    }

    #[test]
    fn a_fresh_tree_is_empty() {
        let tree = TraceTree::default();
        assert!(tree.is_empty());
        assert_eq!(tree.len(), 0);
        assert!(tree.roots().is_empty());
    }

    /// An `Opened` for `id` under `parent`, starting at `second`.`millis`.
    fn opened_at(id: u64, parent: Option<u64>, label: &str, second: u8, millis: u16) -> TraceEvent {
        TraceEvent::Opened {
            node: EngineTraceNode {
                id,
                parent,
                kind: NodeKind::Cmd,
                label: label.into(),
                detail: String::new(),
            },
            at: StampTime {
                second,
                millis,
                ..stamp()
            },
        }
    }

    /// The tree's root labels, in order.
    fn root_labels(tree: &TraceTree) -> Vec<&str> {
        tree.roots()
            .iter()
            .map(|id| tree.get(*id).expect("a root").label.as_str())
            .collect()
    }

    #[test]
    fn a_sourced_root_abandons_only_its_own_sources_open_nodes() {
        // Rule 4 in a family tree: a copy's new run is over for that copy alone.
        let mut tree = TraceTree::default();
        tree.apply_from(0, opened_at(1, None, "copy 0 run", 1, 0));
        tree.apply_from(0, opened_at(2, Some(1), "copy 0 step", 1, 10));
        tree.apply_from(1, opened_at(3, None, "copy 1 run", 2, 0));
        assert_eq!(tree.get(1).unwrap().status, NodeStatus::Running);
        assert_eq!(tree.get(2).unwrap().status, NodeStatus::Running);
        tree.apply_from(0, opened_at(4, None, "copy 0 next run", 3, 0));
        assert_eq!(tree.get(1).unwrap().status, NodeStatus::Unknown);
        assert_eq!(tree.get(2).unwrap().status, NodeStatus::Unknown);
        assert_eq!(
            tree.get(3).unwrap().status,
            NodeStatus::Running,
            "the sibling runs on"
        );
        // A plain tree keeps the rule whole.
        let mut plain = TraceTree::default();
        plain.apply(opened_at(1, None, "a", 1, 0));
        plain.apply(opened_at(2, None, "b", 2, 0));
        assert_eq!(plain.get(1).unwrap().status, NodeStatus::Unknown);
    }

    #[test]
    fn sourced_roots_take_their_place_by_start() {
        // Arrival order 1, 3, 2 by start; same-millisecond starts keep arrival order; a plain
        // tree keeps arrival order whatever the starts say.
        let mut tree = TraceTree::default();
        tree.apply_from(0, opened_at(1, None, "first", 1, 0));
        tree.apply_from(1, opened_at(2, None, "third", 3, 0));
        tree.apply_from(2, opened_at(3, None, "second", 2, 500));
        tree.apply_from(3, opened_at(4, None, "second, tie", 2, 500));
        tree.apply_from(0, opened_at(5, None, "earliest", 0, 999));
        assert_eq!(
            root_labels(&tree),
            ["earliest", "first", "second", "second, tie", "third"]
        );
        let mut plain = TraceTree::default();
        plain.apply(opened_at(1, None, "late", 9, 0));
        plain.apply(opened_at(2, None, "early", 1, 0));
        assert_eq!(root_labels(&plain), ["late", "early"]);
    }

    #[test]
    fn dropping_and_retiring_a_source_touch_only_its_nodes() {
        let mut tree = TraceTree::default();
        tree.apply_from(0, opened_at(1, None, "copy 0", 1, 0));
        tree.apply_from(0, opened_at(2, Some(1), "copy 0 step", 1, 1));
        tree.apply_from(1, opened_at(3, None, "copy 1", 2, 0));
        tree.apply_from(1, opened_at(4, Some(3), "copy 1 step", 2, 1));
        tree.retire_source(1);
        assert_eq!(tree.get(3).unwrap().status, NodeStatus::Unknown);
        assert_eq!(tree.get(4).unwrap().status, NodeStatus::Unknown);
        assert_eq!(tree.get(1).unwrap().status, NodeStatus::Running);
        assert_eq!(tree.len(), 4, "a retired copy's runs stay as history");
        tree.drop_source(0);
        assert_eq!(root_labels(&tree), ["copy 1"]);
        assert_eq!(tree.len(), 2);
        assert!(tree.get(1).is_none() && tree.get(2).is_none());
        assert!(tree.sources.keys().all(|id| tree.get(*id).is_some()));
        // Adopting stamps every node, so a later drop of that source empties the tree.
        tree.adopt(7);
        tree.drop_source(7);
        assert!(tree.is_empty() && tree.roots().is_empty() && tree.sources.is_empty());
    }
}
