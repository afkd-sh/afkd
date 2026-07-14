//! **Pure** run-tree view layout (ADR-0068): a [`DashboardModel`] in the tree view
//! (plus the viewport height, passed as data) → a neutral [`TreeView`] of collapsible
//! [`TreeRow`]s the shell turns into styled terminal widgets.
//!
//! No TTY, no clock, and **no rendering-toolkit types** (the pure-core boundary the whole
//! module upholds, ADR-0025): the flatten, the collapse rollup, the
//! per-kind icon and per-status glyph maps, and the cursor-anchored viewport window are
//! plain data over a service's [`TraceTree`](crate::tracetree::TraceTree) and the
//! [`UiState`](crate::model::UiState)'s node-id collapse set + cursor, so the whole thing
//! is unit-tested without a terminal (mirroring [`crate::logview`] for the log view and
//! [`crate::layout`] for the list view). The shell maps each neutral [`TreeRow`] to a
//! styled line — the connectors/guides/chevrons/icons to glyphs, the status to a hue — so
//! the pure/effectful boundary (ADR-0025) holds exactly as it does for the list.
//!
//! The flatten is a **single** DFS pre-order walk (matching the row count the scroll
//! clamp reads to the row count the renderer produces): a **collapsed** node emits its own
//! row and **skips its subtree**, so a collapsed subtree contributes exactly one row. A
//! collapsed parent rolls the worst status in its hidden subtree up onto its own row — so
//! collapsing never buries a failure — and surfaces a **recovered** marker when its subtree
//! failed but the run itself came back green.

use std::collections::BTreeSet;

use afkd_engine::trace::NodeKind;

use crate::model::DashboardModel;
use crate::tracetree::{Node, NodeStatus, TraceTree};

/// The box-drawing connector a row draws in front of its own glyphs: `├─ ` for a
/// non-last sibling, `└─ ` for the last, and none for a root (which has no parent line
/// above it). The shell maps [`Mid`](Connector::Mid)/[`Last`](Connector::Last) to
/// [`TREE_CONNECTOR_MID`](crate::layout::TREE_CONNECTOR_MID)/[`TREE_CONNECTOR_LAST`](crate::layout::TREE_CONNECTOR_LAST).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connector {
    /// A non-last sibling (`├─ `).
    Mid,
    /// The last sibling of its parent (`└─ `).
    Last,
    /// A root row — no connector.
    None,
}

/// One flattened, renderable row of the run tree (ADR-0068): the neutral value the shell
/// maps to a styled line. It carries only **facts** — the ancestor guides, its own
/// connector, the collapse chevron, the kind, the label, the display status, and whether
/// the row is the cursor / a recovered rollup — never a rendered span or a hue (the
/// `Row.fail_count` idiom: carry the fact, the shell owns the colour).
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow {
    /// The node's per-service id — the cursor key, and the identity the model's
    /// navigation resolves a row back to (never rendered).
    pub id: u64,
    /// One entry per ancestor between the root's children and this node's parent
    /// (`guides.len() == depth - 1`): `true` draws a `│  ` continuation guide (that
    /// ancestor has a sibling still below it), `false` a blank `   ` (it was the last).
    pub guides: Vec<bool>,
    /// This node's own connector (`├─`/`└─`/none for a root).
    pub connector: Connector,
    /// `Some(collapsed)` when the node has children (so it draws a chevron); `None` for a
    /// leaf. `true` ⇒ collapsed (`⊞`), `false` ⇒ expanded (`⊟`).
    pub chevron: Option<bool>,
    /// The node's step kind — the shell maps it to an icon glyph.
    pub kind: NodeKind,
    /// The node's label: its headline, plus `· detail` when the node carries one.
    pub label: String,
    /// The **display** status: a leaf/expanded node shows its own status; a collapsed
    /// node shows the worst of its (hidden) subtree, so a failure is never buried.
    pub status: NodeStatus,
    /// Whether this row is a **recovered** rollup: a collapsed node that itself succeeded
    /// but whose hidden subtree held a failure that was retried green. The shell draws the
    /// recovered marker (`↻`) instead of the plain `status` glyph.
    pub recovered: bool,
    /// Whether this row is under the cursor (`id == tree_cursor`).
    pub selected: bool,
}

/// The neutral run-tree view (ADR-0068): a title bar, the visible window of rows, and a
/// footer of tree-view keys. The shell pins the title/footer and renders the rows
/// between them (mirroring [`LogView`](crate::logview::LogView)).
#[derive(Debug, Clone, PartialEq)]
pub struct TreeView {
    /// The title-bar text: `afkd › service · state`.
    pub title: String,
    /// The visible rows (the window `[top, top+viewport)` over the flattened tree).
    pub rows: Vec<TreeRow>,
    /// The footer of tree-view keybindings.
    pub footer: String,
}

/// Flatten `tree` into its renderable row sequence (ADR-0068), honouring the node-id
/// `collapsed` set and marking the `cursor` row. **One** DFS pre-order walk over
/// [`roots`](TraceTree::roots), iterative (an explicit stack, so a deep run never
/// overflows) — a collapsed node (in `collapsed` **and** with children) emits its own row
/// and skips its subtree, so the collapsed subtree is exactly one row. The row count this
/// produces is the single source of truth both the scroll clamp and the renderer read.
pub fn flatten(tree: &TraceTree, collapsed: &BTreeSet<u64>, cursor: Option<u64>) -> Vec<TreeRow> {
    // A pending node: its id, its own connector, and the ancestor guides above it.
    struct Frame {
        id: u64,
        connector: Connector,
        guides: Vec<bool>,
    }
    let mut out = Vec::new();
    // Seed the roots in reverse so the stack pops them oldest-first (open order).
    let mut stack: Vec<Frame> = tree
        .roots()
        .iter()
        .rev()
        .map(|&id| Frame {
            id,
            connector: Connector::None,
            guides: Vec::new(),
        })
        .collect();
    while let Some(frame) = stack.pop() {
        let Some(node) = tree.get(frame.id) else {
            continue;
        };
        let has_children = !node.children.is_empty();
        let is_collapsed = has_children && collapsed.contains(&frame.id);
        let (status, recovered) = display_status(tree, node, is_collapsed);
        let label = if node.detail.is_empty() {
            node.label.clone()
        } else {
            format!("{} · {}", node.label, node.detail)
        };
        out.push(TreeRow {
            id: frame.id,
            guides: frame.guides.clone(),
            connector: frame.connector,
            chevron: has_children.then_some(is_collapsed),
            kind: node.kind,
            label,
            status,
            recovered,
            selected: cursor == Some(frame.id),
        });
        if is_collapsed {
            continue;
        }
        // A child's guides are this node's guides plus, for every non-root, a bit for
        // *this* node's level: `true` (draw `│`) when this node has a sibling below it
        // (a `Mid` connector), `false` (blank) when it was the last (`Last`). A root
        // contributes no guide (its own connector is `None`).
        let mut child_guides = frame.guides.clone();
        if !matches!(frame.connector, Connector::None) {
            child_guides.push(matches!(frame.connector, Connector::Mid));
        }
        let n = node.children.len();
        // Push children in reverse so they pop in open order (the leftmost first).
        for (i, &child) in node.children.iter().enumerate().rev() {
            let connector = if i + 1 == n {
                Connector::Last
            } else {
                Connector::Mid
            };
            stack.push(Frame {
                id: child,
                connector,
                guides: child_guides.clone(),
            });
        }
    }
    out
}

/// The display status + recovered flag for a row. A leaf or expanded node shows its own
/// status (never recovered). A **collapsed** node rolls its whole hidden subtree up: if
/// the subtree held a failure but the node itself came back `Ok`, it reads recovered
/// (`↻`); otherwise it shows the worst of its own status and the subtree's, so a hidden
/// `✗` surfaces on the collapsed parent (ADR-0068).
fn display_status(tree: &TraceTree, node: &Node, is_collapsed: bool) -> (NodeStatus, bool) {
    if !is_collapsed {
        return (node.status, false);
    }
    let (worst_descendant, any_failed) = subtree_worst(tree, node);
    if any_failed && node.status == NodeStatus::Ok {
        (NodeStatus::Ok, true)
    } else {
        (worst(node.status, worst_descendant), false)
    }
}

/// Walk the whole subtree under `node` (regardless of inner collapse) and return the worst
/// descendant status plus whether any descendant failed (`Failed`/`Killed`). Iterative, so
/// a deep subtree never overflows the stack. An empty subtree returns `(Ok, false)`.
fn subtree_worst(tree: &TraceTree, node: &Node) -> (NodeStatus, bool) {
    let mut worst_status = NodeStatus::Ok;
    let mut any_failed = false;
    let mut stack: Vec<u64> = node.children.clone();
    while let Some(id) = stack.pop() {
        if let Some(child) = tree.get(id) {
            worst_status = worst(worst_status, child.status);
            if matches!(child.status, NodeStatus::Failed | NodeStatus::Killed) {
                any_failed = true;
            }
            stack.extend(child.children.iter().copied());
        }
    }
    (worst_status, any_failed)
}

/// The more severe of two statuses, by the rollup severity ladder
/// `Failed > Killed > Unknown > Running > Skipped > Ok` (ADR-0068): a collapsed parent
/// surfaces the loudest thing in its subtree.
fn worst(a: NodeStatus, b: NodeStatus) -> NodeStatus {
    if severity(a) >= severity(b) {
        a
    } else {
        b
    }
}

/// The rollup severity of a status (higher = louder). See [`worst`].
fn severity(status: NodeStatus) -> u8 {
    match status {
        NodeStatus::Ok => 0,
        NodeStatus::Skipped => 1,
        NodeStatus::Running => 2,
        NodeStatus::Unknown => 3,
        NodeStatus::Killed => 4,
        NodeStatus::Failed => 5,
    }
}

/// The cursor-anchored viewport window (ADR-0068): the new `top` so `cursor_row` sits
/// inside `[top, top+viewport)`, clamped to `[0, total - viewport]`. **Pure** — used both
/// when the cursor moves (a keypress) and on read (so a tree growing below or inserting
/// rows above the cursor keeps it visible with no keypress), the log view's clamp-on-read
/// discipline in node-cursor flavour.
pub fn window(total: usize, cursor_row: usize, viewport: usize, prev_top: usize) -> usize {
    let viewport = viewport.max(1);
    let mut top = prev_top;
    if cursor_row < top {
        top = cursor_row;
    } else if cursor_row >= top + viewport {
        top = cursor_row + 1 - viewport;
    }
    top.min(total.saturating_sub(viewport))
}

/// Lay the run-tree view out into a neutral [`TreeView`] (ADR-0068). `viewport` is the
/// visible body height (rows) the window is sliced to. Returns `None` when the model is
/// not in the tree view or the service is unknown. The visible window is re-clamped here
/// (clamp-on-read), so a tree that grew below the cursor — or inserted rows above it —
/// keeps the cursor on screen without a keypress.
pub fn tree_view(model: &DashboardModel, viewport: usize) -> Option<TreeView> {
    let card = model.tree_card()?;
    let rows = model.tree_rows();
    let total = rows.len();
    let viewport = viewport.max(1);
    // The cursor's row (each row carries `selected == id == cursor`); the top of the tree
    // when the cursor is gone (fell out of the visible set).
    let cursor_row = rows.iter().position(|r| r.selected).unwrap_or(0);
    let top = window(total, cursor_row, viewport, model.tree_scroll_top());
    let visible = rows[top..(top + viewport).min(total)].to_vec();
    let title = format!("afkd › {} · {}", card.name, card.badge.label());
    Some(TreeView {
        title,
        rows: visible,
        footer: footer(),
    })
}

/// The run-tree footer legend (ADR-0068): every key bracketed so
/// [`legend_spans`](crate::shell) whitens it, joined by the load-bearing two spaces.
pub(crate) fn footer() -> String {
    "[esc] back  [j/k] move  [enter] toggle  [h/l] collapse/expand  [E/A] expand/collapse all  \
     [g/G] top/bot  [?] help  [q] quit"
        .to_string()
}

/// The icon glyph for a node kind (ADR-0068). Pure (the shell owns only the hue); the
/// metadata-rail card may refine the table.
pub fn kind_glyph(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Workflow => "wf",
        NodeKind::Agent => "🤖",
        NodeKind::Cmd => "⚙",
        NodeKind::Tool => "🔧",
        NodeKind::Sandbox => "⬢",
        NodeKind::Worktree => "🌿",
        NodeKind::Guard => "⊘",
        NodeKind::Parallel => "∥",
        NodeKind::Repeat => "⟳",
        NodeKind::Sleep => "⏱",
        NodeKind::Fs => "✎",
        NodeKind::Lifecycle => "⚑",
    }
}

/// The status glyph for a row (ADR-0068): the named set `✓ ✗ ⋯ ⊘` plus the derived
/// recovered marker `↻`. A `Killed` folds into the failure `✗` (a kill is a non-success);
/// `Running`/`Unknown` both read `⋯` (no known terminal outcome — never a false `✓`/`✗`).
/// The shell's `status_style` owns the hue on top of this.
pub fn status_glyph(status: NodeStatus, recovered: bool) -> &'static str {
    if recovered {
        return "↻";
    }
    match status {
        NodeStatus::Ok => "✓",
        NodeStatus::Failed | NodeStatus::Killed => "✗",
        NodeStatus::Skipped => "⊘",
        NodeStatus::Running | NodeStatus::Unknown => "⋯",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::logclock::StampTime;
    use afkd_engine::trace::{
        NodeStatus as EngineNodeStatus, OutSize, TraceEvent, TraceNode as EngineTraceNode,
    };

    /// A fixed civil stamp for the fold.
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

    /// A `Closed` for node `id` with `status`.
    fn closed(id: u64, status: EngineNodeStatus) -> TraceEvent {
        TraceEvent::Closed {
            id,
            status,
            elapsed_ms: 1,
            out: Some(OutSize::Bytes(0)),
            cost: None,
            turns: None,
            tokens: None,
        }
    }

    /// A folded three-level tree: root `1` → child `2` → grandchild `3`, all `Ok`.
    fn chain() -> TraceTree {
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "root"));
        tree.apply(opened(2, Some(1), "child"));
        tree.apply(opened(3, Some(2), "grandchild"));
        tree.apply(closed(3, EngineNodeStatus::Ok));
        tree.apply(closed(2, EngineNodeStatus::Ok));
        tree.apply(closed(1, EngineNodeStatus::Ok));
        tree
    }

    fn none() -> BTreeSet<u64> {
        BTreeSet::new()
    }

    #[test]
    fn flatten_walks_pre_order_with_connectors_and_guides() {
        // A root with two children, the first of which has a child. Pre-order:
        // root, a, a1, b. Connectors: root None, a Mid (b follows), a1 Last, b Last.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "root"));
        tree.apply(opened(2, Some(1), "a"));
        tree.apply(opened(3, Some(2), "a1"));
        tree.apply(opened(4, Some(1), "b"));
        let rows = flatten(&tree, &none(), None);
        let ids: Vec<u64> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4], "pre-order over open order");
        assert_eq!(rows[0].connector, Connector::None);
        assert_eq!(rows[0].guides, Vec::<bool>::new());
        assert_eq!(rows[1].connector, Connector::Mid, "a has sibling b below");
        assert_eq!(rows[1].guides, Vec::<bool>::new());
        // a1 sits under a (which is Mid), so its guide continues a's `│`.
        assert_eq!(rows[2].connector, Connector::Last);
        assert_eq!(
            rows[2].guides,
            vec![true],
            "a still has a sibling → guide bar"
        );
        assert_eq!(rows[3].connector, Connector::Last, "b is the last child");
    }

    #[test]
    fn flatten_marks_the_chevron_only_on_parents() {
        let tree = chain();
        let rows = flatten(&tree, &none(), None);
        assert_eq!(rows[0].chevron, Some(false), "root expanded");
        assert_eq!(rows[1].chevron, Some(false), "child expanded");
        assert_eq!(rows[2].chevron, None, "leaf has no chevron");
    }

    #[test]
    fn a_collapsed_subtree_is_exactly_one_row() {
        // Collapsing the root of a 3-node chain yields a single row for the subtree.
        let tree = chain();
        let mut collapsed = none();
        collapsed.insert(1);
        let rows = flatten(&tree, &collapsed, None);
        assert_eq!(rows.len(), 1, "the whole subtree folds to one row");
        assert_eq!(rows[0].id, 1);
        assert_eq!(
            rows[0].chevron,
            Some(true),
            "the folded root reads collapsed"
        );
    }

    #[test]
    fn the_cursor_row_is_selected() {
        let tree = chain();
        let rows = flatten(&tree, &none(), Some(2));
        assert!(rows.iter().filter(|r| r.selected).count() == 1);
        assert!(rows.iter().find(|r| r.id == 2).unwrap().selected);
    }

    #[test]
    fn a_collapsed_parent_surfaces_a_hidden_failure() {
        // A collapsed `Ok` parent over a `Failed` descendant reads `Failed` (its
        // status is not `Ok`, so the worst-of rollup wins — the `✗` is never buried). Here
        // the parent itself is still `Running` (its own close not seen) with a failed child.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "root"));
        tree.apply(opened(2, Some(1), "step"));
        tree.apply(closed(2, EngineNodeStatus::Failed));
        let mut collapsed = none();
        collapsed.insert(1);
        let rows = flatten(&tree, &collapsed, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, NodeStatus::Failed);
        assert!(!rows[0].recovered);
        assert_eq!(status_glyph(rows[0].status, rows[0].recovered), "✗");
    }

    #[test]
    fn a_collapsed_parent_that_recovered_reads_the_recovered_marker() {
        // A collapsed `Ok` parent whose subtree failed then retried green reads
        // recovered (`↻`), not a false `✓` and not a stale `✗`.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "root"));
        tree.apply(opened(2, Some(1), "attempt-1"));
        tree.apply(closed(2, EngineNodeStatus::Failed));
        tree.apply(opened(3, Some(1), "attempt-2"));
        tree.apply(closed(3, EngineNodeStatus::Ok));
        tree.apply(closed(1, EngineNodeStatus::Ok));

        let mut collapsed = none();
        collapsed.insert(1);
        let rows = flatten(&tree, &collapsed, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, NodeStatus::Ok);
        assert!(
            rows[0].recovered,
            "the subtree failed but the run came back green"
        );
        assert_eq!(status_glyph(rows[0].status, rows[0].recovered), "↻");

        // Expanded, the same parent shows its own `Ok` (`✓`), never recovered.
        let rows = flatten(&tree, &none(), None);
        let root = rows.iter().find(|r| r.id == 1).unwrap();
        assert_eq!(root.status, NodeStatus::Ok);
        assert!(!root.recovered);
        assert_eq!(status_glyph(root.status, root.recovered), "✓");
    }

    #[test]
    fn label_appends_the_detail() {
        let mut tree = TraceTree::default();
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Agent,
                label: "builder".into(),
                detail: "20-plan-build.md".into(),
            },
            at: stamp(),
        });
        let rows = flatten(&tree, &none(), None);
        assert_eq!(rows[0].label, "builder · 20-plan-build.md");
    }

    #[test]
    fn window_keeps_the_cursor_on_screen() {
        // Below the viewport the top follows the cursor down; above it, up; and it
        // clamps to `[0, total - viewport]`.
        assert_eq!(window(100, 0, 10, 0), 0, "at the top");
        assert_eq!(
            window(100, 15, 10, 0),
            6,
            "cursor past the window pulls top down"
        );
        assert_eq!(
            window(100, 3, 10, 6),
            3,
            "cursor above the window pulls top up"
        );
        assert_eq!(window(100, 99, 10, 0), 90, "clamped to the last page");
        // Growing `total` below a visible cursor leaves the window put.
        assert_eq!(
            window(200, 5, 10, 0),
            0,
            "growth below the cursor is invisible"
        );
    }

    #[test]
    fn every_kind_and_status_maps_to_a_single_width_glyph() {
        // Each kind icon and status glyph is non-empty (the render never blanks a row).
        for kind in [
            NodeKind::Workflow,
            NodeKind::Agent,
            NodeKind::Cmd,
            NodeKind::Tool,
            NodeKind::Sandbox,
            NodeKind::Worktree,
            NodeKind::Guard,
            NodeKind::Parallel,
            NodeKind::Repeat,
            NodeKind::Sleep,
            NodeKind::Fs,
            NodeKind::Lifecycle,
        ] {
            assert!(!kind_glyph(kind).is_empty());
        }
        assert_eq!(status_glyph(NodeStatus::Ok, false), "✓");
        assert_eq!(status_glyph(NodeStatus::Failed, false), "✗");
        assert_eq!(status_glyph(NodeStatus::Killed, false), "✗");
        assert_eq!(status_glyph(NodeStatus::Skipped, false), "⊘");
        assert_eq!(status_glyph(NodeStatus::Running, false), "⋯");
        assert_eq!(status_glyph(NodeStatus::Unknown, false), "⋯");
        assert_eq!(
            status_glyph(NodeStatus::Ok, true),
            "↻",
            "recovered overrides"
        );
    }

    #[test]
    fn footer_names_the_tree_keys_bracketed() {
        // The footer lists each tree key inside `[…]` so `legend_spans` whitens it.
        let f = footer();
        for needle in [
            "[esc] back",
            "[j/k] move",
            "[enter] toggle",
            "[h/l] collapse/expand",
            "[E/A] expand/collapse all",
            "[g/G] top/bot",
            "[?] help",
            "[q] quit",
        ] {
            assert!(f.contains(needle), "footer names {needle:?}: {f}");
        }
        // The two-space hint join is load-bearing (`footer_tokens` splits on it).
        assert!(f.contains("  "), "hints are two-space joined: {f}");
    }
}
