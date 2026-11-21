//! A bounded, loss-tolerant per-service run tree, folded from the daemon's trace frames.
//! Trace frames are lossy under back-pressure, so the fold reconciles four gaps without
//! ever faulting:
//!
//! 1. a `Closed` for an id never opened is ignored;
//! 2. an `Opened` whose parent was never seen attaches to the root as an orphan;
//! 3. closing a node closes any still-open descendant as [`Unknown`](NodeStatus::Unknown);
//! 4. a node still open when a new root opens becomes [`Unknown`](NodeStatus::Unknown).
//!
//! It evicts a whole completed root at a time, so a run is never shown half-evicted.

use std::collections::BTreeMap;

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{
    NodeKind, NodeStatus as EngineNodeStatus, OutSize, TraceEvent, TraceNode as EngineTraceNode,
};

/// How many nodes a service's run tree retains before it evicts its oldest completed root;
/// it may be exceeded rather than half-evict a live run. The on-attach backfill walks run
/// dirs until it reaches this same bound, so a reconnecting client folds what a connected
/// one retains.
pub const TRACE_TREE_CAPACITY: usize = 2000;

/// A node's status: the engine's five plus the client-only [`Unknown`](NodeStatus::Unknown)
/// the fold assigns to a node abandoned by loss.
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
    /// The node is still open.
    Running,
    /// Abandoned by the fold (rules 3 and 4); never sent by the daemon.
    Unknown,
}

impl From<EngineNodeStatus> for NodeStatus {
    /// Maps the engine's five statuses 1:1; it cannot emit `Unknown`.
    fn from(status: EngineNodeStatus) -> Self {
        match status {
            EngineNodeStatus::Ok => Self::Ok,
            EngineNodeStatus::Failed => Self::Failed,
            EngineNodeStatus::Skipped => Self::Skipped,
            EngineNodeStatus::Killed => Self::Killed,
            EngineNodeStatus::Running => Self::Running,
        }
    }
}

/// One folded node in a run tree: its identity and pre-run facts from the `Opened`, its
/// place in the tree, and its outcome from the `Closed`.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// The node's per-service monotonic id.
    pub id: u64,
    /// The enclosing node's id, or `None` for a root, an orphan re-rooted by rule 2 included.
    pub parent: Option<u64>,
    /// Which kind of step this node represents.
    pub kind: NodeKind,
    /// The headline label as it opened. Immutable: the replay check compares it, so a
    /// mid-step relabel goes to [`relabel`](Node::relabel) instead.
    pub label: String,
    /// The live overlay on [`label`](Node::label) from a `Relabeled` event, such as a
    /// `times` loop's pass counter; `None` while it reads as it opened.
    pub relabel: Option<String>,
    /// A secondary detail shown after the label; empty when there is nothing extra.
    pub detail: String,
    /// The civil time the node opened.
    pub at: StampTime,
    /// The node's children, in the order they opened.
    pub children: Vec<u64>,
    /// The node's status, [`Running`](NodeStatus::Running) until closed or reconciled.
    pub status: NodeStatus,
    /// The engine-measured span in milliseconds; 0 until closed.
    pub elapsed_ms: u64,
    /// The node's output size, or `None` when unmeasured or unclosed.
    pub out: Option<OutSize>,
    /// The subtree's agent cost in USD, or `None`.
    pub cost: Option<f64>,
    /// The subtree's confirmed agent turn count, or `None`.
    pub turns: Option<u32>,
    /// The subtree's confirmed agent token total, or `None`.
    pub tokens: Option<u64>,
}

/// A service's folded run tree: the nodes keyed by id, and the roots in open order.
#[derive(Debug, Clone, Default)]
pub struct TraceTree {
    /// Every retained node, keyed by its per-service id.
    nodes: BTreeMap<u64, Node>,
    /// The root ids, oldest first: the eviction order. In a family tree they are ordered by
    /// start instead, so two copies' runs read by when they began.
    roots: Vec<u64>,
    /// The source slot each node of a family tree was folded from; empty for a plain tree,
    /// where every node reads as source `0`.
    sources: BTreeMap<u64, u32>,
}

impl TraceTree {
    /// Folds one engine [`TraceEvent`], reconciling loss by the four rules. Never panics.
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
                // Rule 1.
                if !self.nodes.contains_key(&id) {
                    return;
                }
                // Rule 3: the descendants' own `Closed`s were lost.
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
            // A relabel leaves the as-opened label alone, so the replay check keeps
            // comparing the same fact.
            TraceEvent::Relabeled { id, label } => {
                if let Some(node) = self.nodes.get_mut(&id) {
                    node.relabel = Some(label);
                }
            }
            // What an agent said and why a step failed are `trace.jsonl`'s: the tree is the
            // steps themselves, and each closes with its own status.
            TraceEvent::Said { .. } | TraceEvent::Failed { .. } => {}
        }
    }

    /// Folds one event of a family tree, the runs of every copy in one tree, tagged with the
    /// copy's `source`. The ids are already remapped onto one growing space. Rule 4 abandons
    /// only the same source's open nodes, since copies run side by side, and a root takes
    /// its place by start rather than arrival.
    pub(crate) fn apply_from(&mut self, source: u32, event: TraceEvent) {
        match event {
            TraceEvent::Opened { node, at } => self.open(node, at, Some(source)),
            other => self.apply(other),
        }
    }

    /// Whether an `Opened` for `node` at `at` is an identical replay of the node already
    /// held under its id: same resolved parent, kind, label, detail and start.
    pub(crate) fn is_replay(&self, node: &EngineTraceNode, at: StampTime) -> bool {
        let Some(existing) = self.nodes.get(&node.id) else {
            return false;
        };
        // Resolve the parent as the insert will (rule 2), so a replayed orphan compares equal.
        let incoming_parent = node.parent.filter(|p| self.nodes.contains_key(p));
        existing.parent == incoming_parent
            && existing.kind == node.kind
            && existing.label == node.label
            && existing.detail == node.detail
            && existing.at == at
    }

    /// Stamps every node as folded from `source`: a family tree adopting a copy's history.
    pub(crate) fn adopt(&mut self, source: u32) {
        for &id in self.nodes.keys() {
            self.sources.insert(id, source);
        }
    }

    /// Drops every node folded from `source`: the copy's allocator was re-minted, so its old
    /// ids are about to be reused.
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

    /// Settles a retired copy's still-open nodes as [`Unknown`](NodeStatus::Unknown); its
    /// runs stay as history.
    pub(crate) fn retire_source(&mut self, source: u32) {
        for (id, node) in &mut self.nodes {
            if node.status == NodeStatus::Running && self.sources.get(id) == Some(&source) {
                node.status = NodeStatus::Unknown;
            }
        }
    }

    /// The root ids, in open order.
    #[must_use]
    pub fn roots(&self) -> &[u64] {
        &self.roots
    }

    /// A node by id, or `None` if unknown or evicted.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&Node> {
        self.nodes.get(&id)
    }

    /// The greatest retained id, or `None` when empty. Ids grow in open order and eviction
    /// never reassigns them, so this is the newest-opened node: the edge follow anchors on.
    #[must_use]
    pub fn newest(&self) -> Option<u64> {
        self.nodes.keys().next_back().copied()
    }

    /// The newest node with children, within the newest run that has any nesting: the
    /// active-branch peek's anchor. [`newest`](Self::newest) alone rests too shallow on a
    /// finished run, whose last opened node is often a childless guard beside the real
    /// container; and the newest root is childless until its first child opens, which would
    /// blank the peek the moment a run starts. A node with children implies every ancestor
    /// has children, so the anchor and its ancestors all sit in one run.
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

    /// The latest run's roots, a tail of at most one: the fold has no run boundary, and an
    /// orphan root is indistinguishable from a new run, so only the newest root surely
    /// belongs to the current run. The peek's fallback when no run has nesting.
    pub(crate) fn latest_run_roots(&self) -> &[u64] {
        &self.roots[self.roots.len().saturating_sub(1)..]
    }

    /// The newest `n` retained nodes, oldest first.
    #[must_use]
    pub fn recent(&self, n: usize) -> Vec<&Node> {
        let mut recent: Vec<&Node> = self.nodes.values().rev().take(n).collect();
        recent.reverse();
        recent
    }

    /// The number of retained nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the tree holds no nodes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Whether a command or tool leaf is open right now: the `Liveness` cell freezes its
    /// silent-age facet while it is. An agent open between tool calls does not count, so a
    /// quiet agent still reads as gone silent.
    pub(crate) fn has_open_leaf(&self) -> bool {
        self.nodes.values().any(|n| {
            n.status == NodeStatus::Running && matches!(n.kind, NodeKind::Cmd | NodeKind::Tool)
        })
    }

    /// Folds an `Opened`: rule 4 for a new root, then inserts, linked to its parent or
    /// re-rooted by rule 2, and enforces the bound.
    fn open(&mut self, node: EngineTraceNode, at: StampTime, source: Option<u32>) {
        // The backfill and the live stream overlap, so a busy run's `Opened`s can arrive
        // twice; an identical replay is a no-op. Checked before rule 4, so a replayed root
        // does not abandon siblings opened live since the backfill.
        if self.is_replay(&node, at) {
            return;
        }
        // The generation guard. The id allocator is re-minted on every boot and cold
        // reload, and within a generation ids only grow, so a root at or below the newest
        // id can only come from a fresh allocator: wipe the stale tree. A collision check
        // would miss it whenever the old generation's ids had aged out of the window.
        // Declared roots only: an orphan whose parent was lost must never wipe the tree.
        let regressed_root =
            node.parent.is_none() && self.newest().is_some_and(|newest| node.id <= newest);
        if regressed_root || self.nodes.contains_key(&node.id) {
            self.nodes.clear();
            self.roots.clear();
        }
        // Rule 4: runs are sequential, so anything still `Running` was abandoned. In a
        // family tree only the new root's own source is over.
        if node.parent.is_none() {
            for (id, existing) in &mut self.nodes {
                let same_source = source.is_none_or(|s| self.sources.get(id) == Some(&s));
                if existing.status == NodeStatus::Running && same_source {
                    existing.status = NodeStatus::Unknown;
                }
            }
        }

        // Rule 2.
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
            None => {
                if source.is_none() {
                    self.roots.push(id);
                } else {
                    // Equal starts keep arrival order.
                    let key = start_key(&at);
                    let pos = self.roots.partition_point(|root| {
                        self.nodes
                            .get(root)
                            .is_some_and(|n| start_key(&n.at) <= key)
                    });
                    self.roots.insert(pos, id);
                }
            }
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

    /// Rule 3: mark every still-`Running` node under `id`, not `id` itself, as `Unknown`.
    /// Iterative, so a deep tree never overflows the stack.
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

    /// While over capacity, drop the oldest completed root and its subtree. A live root is
    /// never evicted, so the tree may exceed the cap rather than show a partial run.
    fn evict_to_capacity(&mut self) {
        while self.nodes.len() > TRACE_TREE_CAPACITY {
            let Some(pos) = self.roots.iter().position(|root| {
                self.nodes
                    .get(root)
                    .is_some_and(|node| node.status != NodeStatus::Running)
            }) else {
                // Never evict the live run.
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

/// A node's start as a sortable key; [`StampTime`] derives no `Ord`.
fn start_key(at: &StampTime) -> (i32, u8, u8, u8, u8, u8, u16) {
    (
        at.year, at.month, at.day, at.hour, at.minute, at.second, at.millis,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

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
                let _ = write!(out, " [{}]", kids.join(", "));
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
    fn what_an_agent_said_and_why_a_step_failed_change_no_node() {
        // The tree is the steps and what each closed as: an agent's text and a failure, of a
        // node held, of one never opened, and of the run, add no node and touch none, a
        // `Call` node drawn as any other.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "wf"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Call));
        tree.apply(opened_kind(3, Some(2), NodeKind::Cmd));
        let before = shape(&tree);
        for event in [
            TraceEvent::Said {
                parent: Some(2),
                text: "Looks fine — 問題なし ✓\nsecond line".into(),
            },
            TraceEvent::Said {
                parent: Some(404),
                text: "said under a node never opened".into(),
            },
            TraceEvent::Said {
                parent: None,
                text: String::new(),
            },
            TraceEvent::Failed {
                id: Some(3),
                error: "exit status 1".into(),
            },
            TraceEvent::Failed {
                id: Some(404),
                error: "unknown".into(),
            },
            TraceEvent::Failed {
                id: None,
                error: "the run's own".into(),
            },
        ] {
            tree.apply(event);
            assert_eq!(shape(&tree), before);
        }
        assert_eq!(tree.len(), 3);
        assert_eq!(tree.get(2).expect("call").kind, NodeKind::Call);
        assert_eq!(tree.get(3).expect("cmd").status, NodeStatus::Running);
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
