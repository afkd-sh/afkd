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
            } => {
                // Rule 1: a close for an id we never opened (its `Opened` was lost, or it is a
                // sentinel from a skew-degraded frame) is simply dropped.
                if !self.nodes.contains_key(&id) {
                    return;
                }
                // Rule 3: closing a node implicitly closes any descendant still open — its
                // own `Closed` was lost, so the parent's close abandons it — and the node
                // itself takes its terminal outcome.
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
            // Overlay the node's live headline text. A relabel for an id we never opened is
            // ignored (rule 1's posture), and the as-opened [`label`](Node::label) is
            // deliberately left untouched so the replay-dedup in [`open`](Self::open) keeps
            // comparing the same fact.
            TraceEvent::Relabeled { id, label } => {
                if let Some(node) = self.nodes.get_mut(&id) {
                    node.relabel = Some(label);
                }
            }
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

    /// The tree as one line: each root's `id label[~relabel] status`, its children nested in
    /// brackets in open order, roots in order split by ` | `.
    fn shape(tree: &TraceTree) -> String {
        fn node(tree: &TraceTree, id: u64) -> String {
            let n = tree.get(id).expect("a retained id");
            let relabel = n
                .relabel
                .as_deref()
                .map(|r| format!("~{r}"))
                .unwrap_or_default();
            let mut out = format!("{id} {}{relabel} {:?}", n.label, n.status);
            if !n.children.is_empty() {
                let kids: Vec<String> = n.children.iter().map(|&c| node(tree, c)).collect();
                out += &format!(" [{}]", kids.join(", "));
            }
            out
        }
        let roots: Vec<String> = tree.roots().iter().map(|&r| node(tree, r)).collect();
        roots.join(" | ")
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
    fn an_event_for_an_unknown_id_is_dropped() {
        // Rule 1: a relabel or a close for an id the fold never opened (its `Opened` was
        // dropped, or the id was evicted) is silently discarded — no panic, no phantom node,
        // the tree untouched.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(relabeled(99, "times 2/3"));
        tree.apply(closed(404));
        assert_eq!(shape(&tree), "1 wf Running");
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
    fn eviction_reclaims_whole_completed_roots_only() {
        // Many small completed runs past the cap evict whole roots, oldest first — never a
        // partial subtree, so no surviving root points at an evicted child.
        let mut tree = TraceTree::default();
        for run in 0..TRACE_TREE_CAPACITY as u64 {
            let (root, child) = (2 * run + 1, 2 * run + 2);
            tree.apply(opened(root, None, "run"));
            tree.apply(opened(child, Some(root), "step"));
            tree.apply(closed(child));
            tree.apply(closed(root));
        }
        assert!(
            tree.len() <= TRACE_TREE_CAPACITY,
            "within the cap: {}",
            tree.len()
        );
        assert!(
            tree.get(1).is_none(),
            "the oldest completed root went first"
        );
        for &root in tree.roots() {
            for &child in &tree.get(root).expect("a surviving root").children {
                assert!(
                    tree.get(child).is_some(),
                    "root {root} lost its child {child}"
                );
            }
        }

        // A single live run over the cap has no completed root to reclaim, so it is kept
        // whole, past the cap, rather than shown half-removed.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        for child in 2..=(TRACE_TREE_CAPACITY as u64 + 100) {
            tree.apply(opened(child, Some(1), "step"));
        }
        assert_eq!(tree.roots(), &[1], "the live root survives");
        assert_eq!(
            tree.get(1).expect("live root").children.len(),
            TRACE_TREE_CAPACITY + 99,
            "nothing was half-evicted"
        );
    }

    /// A `Closed` for each of `ids`, in order.
    fn closes(ids: impl IntoIterator<Item = u64>) -> Vec<TraceEvent> {
        ids.into_iter().map(closed).collect()
    }

    #[test]
    fn an_open_resets_the_tree_only_on_a_new_generation() {
        // A parentless `Opened` that re-uses a retained id with a later stamp, or lands at or
        // below the frontier, is a re-minted allocator (a daemon restart): the tree wipes and
        // rebuilds from it, so the frontier never anchors on a stale generation's higher ids.
        // A byte-identical replay (the backfill↔live overlap) is a no-op instead, and that
        // dedup runs **before** the generation guard. The guard reads the *declared* parent,
        // so a low-id child — or an orphan rule 2 re-roots — never wipes the live run.
        let later = StampTime {
            second: 20,
            ..stamp()
        };
        let reminted_poll = TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Cmd,
                label: "poll".into(),
                detail: String::new(),
            },
            at: later,
        };
        // (case, events in arrival order → the tree's shape).
        let cases: Vec<(&str, Vec<TraceEvent>, &str)> = vec![
            (
                "a completed backfill, then the restarted daemon re-opens id 1",
                [
                    vec![
                        opened(1, None, "backfilled-root"),
                        opened(2, Some(1), "backfilled-a"),
                        opened(3, Some(1), "backfilled-b"),
                    ],
                    closes([2, 3, 1]),
                    vec![opened(1, None, "live-root"), opened(2, Some(1), "live-a")],
                ]
                .concat(),
                "1 live-root Running [2 live-a Running]",
            ),
            (
                "a smaller re-opened run leaves no high stale id",
                [
                    (1..=5u64)
                        .map(|id| opened(id, (id > 1).then_some(1), &format!("stale-{id}")))
                        .collect(),
                    closes(1..=5),
                    vec![opened(1, None, "live-only")],
                ]
                .concat(),
                "1 live-only Running",
            ),
            (
                "an identical replay folds nothing, and the live close settles in place",
                vec![
                    opened(1, None, "wf"),
                    opened(2, Some(1), "cat wedge.fifo"),
                    opened(1, None, "wf"),
                    opened(2, Some(1), "cat wedge.fifo"),
                    closed(2),
                ],
                "1 wf Running [2 cat wedge.fifo Ok]",
            ),
            (
                "a replay after a relabel still compares the as-opened label",
                vec![
                    opened(1, None, "wf"),
                    opened(2, Some(1), "times 3"),
                    relabeled(2, "times 2/3"),
                    opened(1, None, "wf"),
                    opened(2, Some(1), "times 3"),
                ],
                "1 wf Running [2 times 3~times 2/3 Running]",
            ),
            (
                "the same id and label with a later stamp is a re-mint",
                [
                    vec![opened(1, None, "poll"), opened(2, Some(1), "child")],
                    closes([2, 1]),
                    vec![reminted_poll],
                ]
                .concat(),
                "1 poll Running",
            ),
            (
                "a root below the frontier is a new generation, colliding with nothing",
                [
                    vec![
                        opened(115, None, "genA-wf"),
                        opened(116, Some(115), "genA-agent"),
                        opened(117, Some(116), "Bash cargo test -p afkd-tui"),
                    ],
                    closes([117, 116, 115]),
                    vec![opened(2, None, "genB-wf"), opened(3, Some(2), "genB-agent")],
                ]
                .concat(),
                "2 genB-wf Running [3 genB-agent Running]",
            ),
            (
                "a root above the frontier is the next run and keeps the history",
                [
                    vec![opened(1, None, "run-1"), opened(2, Some(1), "step")],
                    closes([2, 1]),
                    vec![opened(3, None, "run-2")],
                ]
                .concat(),
                "1 run-1 Ok [2 step Ok] | 3 run-2 Running",
            ),
            (
                "an identical root replayed below the frontier is deduped before the guard",
                vec![
                    opened(1, None, "init-guard"),
                    closed(1),
                    opened(2, None, "run"),
                    opened(3, Some(2), "step"),
                    opened(4, Some(2), "cat wedge.fifo"),
                    opened(1, None, "init-guard"),
                ],
                "1 init-guard Ok | 2 run Running [3 step Running, 4 cat wedge.fifo Running]",
            ),
            (
                "a low-id child and a low-id orphan never wipe the live run",
                vec![
                    opened(10, None, "wf"),
                    opened(11, Some(10), "agent"),
                    opened(12, Some(11), "Read …/crates/tui/src/tracetree.rs"),
                    opened(5, Some(11), "Bash rg -n 'generation' crates/tui/src"),
                    opened(6, Some(999), "Edit …/crates/app/src/backfill.rs"),
                ],
                "10 wf Running [11 agent Running [12 Read …/crates/tui/src/tracetree.rs Running, \
                 5 Bash rg -n 'generation' crates/tui/src Running]] \
                 | 6 Edit …/crates/app/src/backfill.rs Running",
            ),
        ];
        for (case, events, want) in cases {
            let mut tree = TraceTree::default();
            for event in events {
                tree.apply(event);
            }
            assert_eq!(shape(&tree), want, "{case}");
        }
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

    #[test]
    fn a_sourced_tree_keeps_each_copy_apart() {
        // A family tree (one source per copy): rule 4 abandons only the opening copy's own
        // open nodes, and roots take their place by start (a same-millisecond tie keeps
        // arrival order). A plain tree keeps arrival order and rule 4 whole.
        let mut tree = TraceTree::default();
        tree.apply_from(0, opened_at(1, None, "copy 0 run", 1, 0));
        tree.apply_from(0, opened_at(2, Some(1), "copy 0 step", 1, 10));
        tree.apply_from(1, opened_at(3, None, "copy 1 run", 2, 500));
        tree.apply_from(2, opened_at(4, None, "copy 2 run", 2, 500));
        tree.apply_from(0, opened_at(5, None, "copy 0 next run", 3, 0));
        tree.apply_from(3, opened_at(6, None, "copy 3 run", 0, 999));
        assert_eq!(
            shape(&tree),
            "6 copy 3 run Running | 1 copy 0 run Unknown [2 copy 0 step Unknown] \
             | 3 copy 1 run Running | 4 copy 2 run Running | 5 copy 0 next run Running"
        );
        let mut plain = TraceTree::default();
        plain.apply(opened_at(1, None, "late", 9, 0));
        plain.apply(opened_at(2, None, "early", 1, 0));
        assert_eq!(shape(&plain), "1 late Unknown | 2 early Running");

        // Retiring a copy abandons its open nodes but keeps its runs as history; dropping one
        // removes exactly its nodes; adopting stamps every node, so a later drop empties all.
        let mut tree = TraceTree::default();
        tree.apply_from(0, opened_at(1, None, "copy 0", 1, 0));
        tree.apply_from(0, opened_at(2, Some(1), "copy 0 step", 1, 1));
        tree.apply_from(1, opened_at(3, None, "copy 1", 2, 0));
        tree.apply_from(1, opened_at(4, Some(3), "copy 1 step", 2, 1));
        tree.retire_source(1);
        assert_eq!(
            shape(&tree),
            "1 copy 0 Running [2 copy 0 step Running] | 3 copy 1 Unknown [4 copy 1 step Unknown]"
        );
        tree.drop_source(0);
        assert_eq!(shape(&tree), "3 copy 1 Unknown [4 copy 1 step Unknown]");
        assert!(tree.sources.keys().all(|id| tree.get(*id).is_some()));
        tree.adopt(7);
        tree.drop_source(7);
        assert!(tree.is_empty() && tree.roots().is_empty() && tree.sources.is_empty());
    }
}
