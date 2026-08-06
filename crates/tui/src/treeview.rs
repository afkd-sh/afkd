//! **Pure** run-tree view layout (ADR-0068): a [`DashboardModel`] in the tree view
//! (plus the viewport height, passed as data) → a neutral [`TreeView`] of collapsible
//! [`TreeRow`]s the shell turns into styled terminal widgets.
//!
//! No TTY and **no rendering-toolkit types** (the pure-core boundary the whole
//! module upholds, ADR-0025): the flatten, the collapse rollup, the
//! per-kind icon and per-status glyph maps, the OUT/TOOK/ST metadata rail (ADR-0068), and
//! the cursor-anchored viewport window are plain data over a service's
//! [`TraceTree`](crate::tracetree::TraceTree) and the
//! [`UiState`](crate::model::UiState)'s node-id collapse override map + cursor, so the whole thing
//! is unit-tested without a terminal (mirroring [`crate::logview`] for the log view and
//! [`crate::layout`] for the list view). The civil `now` the *ticking* TOOK of a running
//! node is measured against is threaded in as **data** (like `now: Instant` for the list),
//! never read from a live clock here. The shell maps each neutral [`TreeRow`] to a
//! styled line — the connectors/guides/chevrons/icons to glyphs, the status to a hue — so
//! the pure/effectful boundary (ADR-0025) holds exactly as it does for the list.
//!
//! The flatten is a **single** DFS pre-order walk (matching the row count the scroll
//! clamp reads to the row count the renderer produces): a **collapsed** node emits its own
//! row and **skips its subtree**, so a collapsed subtree contributes exactly one row. A
//! collapsed parent rolls the worst status in its hidden subtree up onto its own row — so
//! collapsing never buries a failure — and surfaces a **recovered** marker when its subtree
//! failed but the run itself came back green.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, OutSize};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::keys::{act, Keys};
use crate::layout::{
    PEEK_INDENT_W, TREE_BODY_BAR, TREE_CHEVRON_COLLAPSED, TREE_CHEVRON_EXPANDED,
    TREE_CONNECTOR_LAST, TREE_CONNECTOR_MID, TREE_GUIDE_BAR_GLYPH, TREE_GUIDE_W,
};
use crate::legend::{Hint, HELP_LABEL};
use crate::logring::LogRing;
use crate::model::{DashboardModel, Pane};
use crate::scrollbar::{scrollbar, Scrollbar};
use crate::tracetree::{Node, NodeStatus, TraceTree};

/// The rail's fixed cell widths (ADR-0068): the format `{out:>7}  {took:>6}  {st:1}` is
/// **18** rendered cells (7 + 2 + 6 + 2 + 1).
const RAIL_OUT_W: usize = 7;
const RAIL_TOOK_W: usize = 6;
const RAIL_ST_W: usize = 1;
/// The two-space gap between adjacent rail cells — also reserved between a maximally
/// truncated label's `…` and the rail's leading cell, so a shed label never butts the rail.
pub(crate) const RAIL_GAP: usize = 2;

/// The minimum pane width at which the full rail (`OUT` + `TOOK` + `ST`) shows — the
/// 18-cell rail plus a useful label. Below it `OUT` is shed first (the narrow-pane policy,
/// ADR-0068: shed `OUT`, then `TOOK`, never `ST`).
const TREE_RAIL_SHOW_OUT: usize = 64;
/// The minimum pane width at which `TOOK` still shows (below it only `ST` remains): the
/// 9-cell `TOOK`+`ST` rail plus a minimal label. `ST` is never shed.
const TREE_RAIL_SHOW_TOOK: usize = 44;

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

/// One ancestor **guide column** above a row: whether it draws a `│` continuation, and how
/// many cells wide it is. The width is per-surface, because the two surfaces nest differently:
///
/// - The **run tree** ([`flatten`]) emits [`Guide::fixed`] — every column is
///   [`TREE_GUIDE_W`] cells, matching a connector's width, so a child's elbow descends from
///   its parent's chevron.
/// - The service-view **peek** ([`active_branch_peek`]) draws no box-drawing at all: every
///   column is a uniform [`Guide::pad`] of [`PEEK_INDENT_W`] cells, so a row simply sits two
///   spaces right of its parent.
///
/// A width-0 column renders as nothing at all — not a space. `bar` is ignored at width 0;
/// no caller produces one today, so no `│` is swallowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guide {
    /// `true` draws a `│` continuation (that ancestor has a sibling still below it), `false`
    /// a blank.
    pub bar: bool,
    /// The column's display width in cells.
    pub width: usize,
}

impl Guide {
    /// The run tree's fixed [`TREE_GUIDE_W`]-cell column — one connector's width. The
    /// **only** constructor [`flatten`] calls, which is what keeps the run view's geometry
    /// byte-identical while the peek indents on its own [`PEEK_INDENT_W`] rule.
    pub fn fixed(bar: bool) -> Guide {
        Guide {
            bar,
            width: TREE_GUIDE_W,
        }
    }

    /// A pure padding column of `width` cells, drawing no bar — the peek's uniform indent
    /// column ([`PEEK_INDENT_W`] cells), the only shape [`active_branch_peek`] emits.
    pub fn pad(width: usize) -> Guide {
        Guide { bar: false, width }
    }
}

/// One flattened, renderable row of the run tree (ADR-0068): the neutral value the shell
/// maps to a styled line. It carries only **facts** — the ancestor guides, its own
/// connector, the collapse chevron, the kind, the label, the display status, and whether
/// the row is the cursor / a recovered rollup — never a rendered span or a hue (the neutral
/// `Row`/`Badge` idiom: carry the fact, the shell owns the colour via `status_style`).
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow {
    /// The node's per-service id — the cursor key, and the identity the model's
    /// navigation resolves a row back to (never rendered).
    pub id: u64,
    /// One column per ancestor between the root's children and this node's parent
    /// (`guides.len() == depth - 1` — a root contributes none, since it draws no connector):
    /// a `│  ` continuation guide when that ancestor has a sibling still below it, else a
    /// blank `   `. Every column [`flatten`] emits is a fixed [`Guide::fixed`]
    /// ([`TREE_GUIDE_W`] cells) — the **run tree** stays on fixed columns because `gutter`
    /// draws a chevron between an ancestor's connector and its icon. The peek's
    /// [`PeekLine::guides`] follow a different, uniform [`PEEK_INDENT_W`] rule.
    pub guides: Vec<Guide>,
    /// This node's own connector (`├─`/`└─`/none for a root).
    pub connector: Connector,
    /// `Some(collapsed)` when the node has children (so it draws a chevron); `None` for a
    /// leaf. `true` ⇒ collapsed (`⊞`), `false` ⇒ expanded (`⊟`).
    pub chevron: Option<bool>,
    /// The node's step kind — the shell maps it to an icon glyph.
    pub kind: NodeKind,
    /// The node's label: its headline, plus a space then its `detail` when the node carries one.
    /// [`tree_view`] rewrites this to the **width-budgeted** (possibly `…`-elided) label,
    /// so the shell renders it verbatim into the label region without re-measuring.
    pub label: String,
    /// The subtree's agent cost in USD (from the `Closed`), or `None` — the raw fact the
    /// `OUT` cell renders `$x.xx` from on a `Workflow`/`Agent` row.
    pub cost: Option<f64>,
    /// The node's output size (from the `Closed`), or `None` — the raw fact the `OUT` cell
    /// renders `N ln` / `+N −N` from on a `Cmd`/`Tool`/`Fs` row.
    pub out: Option<OutSize>,
    /// The engine-measured span the node took, in milliseconds (0 until closed) — the raw
    /// fact a **closed** node's `TOOK` cell renders.
    pub elapsed_ms: u64,
    /// The civil time the node opened — the anchor a **running** node's *ticking* `TOOK`
    /// (`now − at`) is measured against.
    pub at: StampTime,
    /// The rendered `OUT` cell (right-justified to [`RAIL_OUT_W`], or empty when the narrow
    /// pane shed the column), filled by [`tree_view`]. The shell styles it dim.
    pub out_cell: String,
    /// The rendered `TOOK` cell (right-justified to [`RAIL_TOOK_W`], or empty when shed),
    /// filled by [`tree_view`]. The shell styles it dim.
    pub took_cell: String,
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

/// How many of a leaf's body lines show before the `… N more` elision (ADR-0068). The full
/// output stays readable in the log view (jumped to with `o`).
pub(crate) const BODY_ELIDE: usize = 5;

/// One row of a **leaf** node's own output, rendered indented beneath its node row
/// (ADR-0068). Carries only facts — the parent leaf's continuation guides and the body
/// content; the shell draws the dim `▏` bar + text, the `tree_view` pass budget-truncates.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BodyRow {
    /// The leaf node this output belongs to — the ring filter key and the `o`/`enter`
    /// jump-to-log anchor.
    pub node: u64,
    /// The leaf's continuation guides (its ancestors' `│`/blank columns plus its own
    /// level), so the body's `▏` bar lands at the leaf's content depth — never in a
    /// gutter `│` column.
    pub guides: Vec<Guide>,
    /// The body content: one output line, or the elision tail.
    pub kind: BodyKind,
}

/// A body row's content (ADR-0068): one of the leaf's output lines (width-budgeted by
/// [`tree_view`]) or the `… N more` elision row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BodyKind {
    /// One output line of the leaf.
    Line(String),
    /// `N` output lines beyond the shown first [`BODY_ELIDE`] were elided.
    More(usize),
}

/// A visible run-tree row (ADR-0068): a node row, or one of a leaf's own body rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TreeVisibleRow {
    /// A flattened tree node row.
    Node(TreeRow),
    /// One body row beneath an expanded/failed leaf.
    Body(BodyRow),
}

/// The neutral run-tree view (ADR-0068): a title bar and the visible window of rows. The
/// shell renders it as the **tree pane** of the combined run view (ADR-0071) — a fixed
/// `Tree` pane title over the rows + scrollbar; the split's single focus-aware footer is
/// owned by the shell ([`split_footer`]), not this pane.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TreeView {
    /// The title-bar text: `afkd › service · state`. Retained on the neutral view (and
    /// validated by the builder tests' scroll math), but the split pane renders a fixed
    /// `Tree` label — the header row already names the service.
    pub title: String,
    /// The visible rows (the window `[top, top+viewport)` over the interleaved
    /// node-plus-body walk).
    pub rows: Vec<TreeVisibleRow>,
    /// The scrollbar geometry for the body chunk (ADR-0027), driven by the *same*
    /// [`scrollbar`] helper the log view uses over the tree's own `total`/`viewport`/`top`.
    /// `None` when the whole tree fits (no scrollbar drawn). Under follow mode `top` is the
    /// frontier anchor, so the thumb rides the growing edge.
    pub scrollbar: Option<Scrollbar>,
}

/// Interleave each leaf's own output as indented body rows beneath its node row (ADR-0068).
/// A **leaf** (`Cmd`/`Tool`, no children) shows a body when it `Failed`/`Killed`
/// (auto-expand) **or** its id is in `expanded`; the body is the first [`BODY_ELIDE`]
/// lines the `log` ring holds for that node, then a `… N more` row when more remain.
/// An evicted node's lines are simply absent from the filtered walk, so it shows nothing —
/// never another node's lines. This is the one walk `tree_view` slices and the shell
/// renders, so the clamp count and the render count are equal by construction.
pub(crate) fn with_bodies(
    node_rows: Vec<TreeRow>,
    log: &LogRing,
    expanded: &BTreeSet<u64>,
) -> Vec<TreeVisibleRow> {
    let mut out = Vec::new();
    for row in node_rows {
        let is_leaf = row.chevron.is_none() && matches!(row.kind, NodeKind::Cmd | NodeKind::Tool);
        let shown = is_leaf
            && (matches!(row.status, NodeStatus::Failed | NodeStatus::Killed)
                || expanded.contains(&row.id));
        let node = row.id;
        let guides = body_guides(&row);
        out.push(TreeVisibleRow::Node(row));
        if !shown {
            continue;
        }
        // A node's own body lines: the ring entries tagged with its id, via the shared
        // [`node_entries`](LogRing::node_entries) filter the scoped log pane also folds
        // (ADR-0071). Drop-oldest eviction means an aged-out node's lines are gone from the
        // walk — no side index to desync.
        let lines: Vec<&str> = log.node_entries(node).map(|e| e.text.as_str()).collect();
        for text in lines.iter().take(BODY_ELIDE) {
            out.push(TreeVisibleRow::Body(BodyRow {
                node,
                guides: guides.clone(),
                kind: BodyKind::Line((*text).to_string()),
            }));
        }
        let rest = lines.len().saturating_sub(BODY_ELIDE);
        if rest > 0 {
            out.push(TreeVisibleRow::Body(BodyRow {
                node,
                guides: guides.clone(),
                kind: BodyKind::More(rest),
            }));
        }
    }
    out
}

/// The continuation guides for a leaf's body rows (ADR-0068): the leaf's own guides plus,
/// for a non-root, a bit for its level — a `│` continuation when it has a sibling below it,
/// else a blank. The **same rule** [`flatten`] uses for a node's children, so a body indents
/// exactly where a child would, and its `▏` bar sits one column past the leaf's own `│`.
fn body_guides(row: &TreeRow) -> Vec<Guide> {
    let mut g = row.guides.clone();
    if !matches!(row.connector, Connector::None) {
        g.push(Guide::fixed(matches!(row.connector, Connector::Mid)));
    }
    g
}

/// The body row's gutter (ADR-0068): the leaf's continuation guides then the `▏ ` body bar.
pub(crate) fn body_gutter(guides: &[Guide]) -> String {
    let mut s = String::new();
    push_guides(&mut s, guides);
    s.push_str(TREE_BODY_BAR);
    s
}

/// Draw the ancestor guide columns into `s` — the **one** place a [`Guide`] becomes cells,
/// shared by [`body_gutter`] and [`connector_prefix`] so the body indent and the row indent
/// cannot drift. Each column is its continuation glyph (or a space) padded out to its own
/// `width`; a width-0 column draws nothing at all (see [`Guide`]).
fn push_guides(s: &mut String, guides: &[Guide]) {
    for g in guides {
        if g.width == 0 {
            continue;
        }
        s.push(if g.bar { TREE_GUIDE_BAR_GLYPH } else { ' ' });
        s.extend(std::iter::repeat_n(' ', g.width - 1));
    }
}

/// The rendered text of a `… N more` elision row (ADR-0068).
pub(crate) fn more_text(n: usize) -> String {
    format!("… {n} more")
}

/// Whether a node kind is **collapsed by default** in the run tree (ADR-0068 amendment).
/// An `Agent`'s tool-call subtree is deep detail you opt into, so an agent lands folded; the
/// `sandbox ▸ workflow ▸ agent` skeleton (every other kind) lands expanded. This is the
/// per-kind default the [`overrides`](is_row_collapsed) map inverts: absent from the map, a
/// node reads this default; present, it reads the user's stored choice.
pub(crate) fn collapse_default(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Agent)
}

/// Whether `node`'s subtree holds a failure — a light iterative walk that early-returns on
/// the first `Failed`/`Killed` descendant (ADR-0068 amendment). Cheaper than
/// [`subtree_worst`], which also computes the worst status; here only the *presence* of a
/// failure matters (it auto-expands a default-collapsed agent so a `✗` is never hidden).
fn subtree_has_failure(tree: &TraceTree, node: &Node) -> bool {
    let mut stack: Vec<u64> = node.children.clone();
    while let Some(id) = stack.pop() {
        if let Some(child) = tree.get(id) {
            if matches!(child.status, NodeStatus::Failed | NodeStatus::Killed) {
                return true;
            }
            stack.extend(child.children.iter().copied());
        }
    }
    false
}

/// Whether `node`'s row renders **collapsed** (ADR-0068 amendment). Precedence:
/// `override > failing-subtree > per-kind default`. A leaf (no children) never collapses. An
/// explicit user [`override`](overrides) (`id → collapsed?`) wins in either direction. Absent
/// an override a node reads its [`collapse_default`], except a default-collapsed agent whose
/// subtree failed auto-expands so the `✗` is reachable — the `&&` short-circuits so the
/// failure walk runs *only* for the sole default-collapsed kind (Agent), never for an
/// already-expanded kind.
pub(crate) fn is_row_collapsed(
    tree: &TraceTree,
    node: &Node,
    overrides: &BTreeMap<u64, bool>,
) -> bool {
    if node.children.is_empty() {
        return false;
    }
    match overrides.get(&node.id) {
        Some(&collapsed) => collapsed,
        None => collapse_default(node.kind) && !subtree_has_failure(tree, node),
    }
}

/// Flatten `tree` into its renderable row sequence (ADR-0068), honouring the per-kind
/// collapse default + user `overrides` (see [`is_row_collapsed`]) and marking the `cursor`
/// row. **One** DFS pre-order walk over [`roots`](TraceTree::roots), iterative (an explicit
/// stack, so a deep run never overflows) — a collapsed node (with children) emits its own row
/// and skips its subtree, so the collapsed subtree is exactly one row. The row count this
/// produces is the single source of truth both the scroll clamp and the renderer read.
pub fn flatten(
    tree: &TraceTree,
    overrides: &BTreeMap<u64, bool>,
    cursor: Option<u64>,
) -> Vec<TreeRow> {
    // A pending node: its id, its own connector, and the ancestor guides above it.
    struct Frame {
        id: u64,
        connector: Connector,
        guides: Vec<Guide>,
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
        let is_collapsed = is_row_collapsed(tree, node, overrides);
        let (status, recovered) = display_status(tree, node, is_collapsed);
        let label = node_line(node);
        out.push(TreeRow {
            id: frame.id,
            guides: frame.guides.clone(),
            connector: frame.connector,
            chevron: has_children.then_some(is_collapsed),
            kind: node.kind,
            label,
            cost: node.cost,
            out: node.out,
            elapsed_ms: node.elapsed_ms,
            at: node.at,
            // The display cells are filled per-visible-row by `tree_view` (which knows the
            // pane width); `flatten` carries only the raw facts.
            out_cell: String::new(),
            took_cell: String::new(),
            status,
            recovered,
            selected: cursor == Some(frame.id),
        });
        if is_collapsed {
            continue;
        }
        // A child's guides are this node's guides plus, for every non-root, a column for
        // *this* node's level: a bar (draw `│`) when this node has a sibling below it
        // (a `Mid` connector), a blank when it was the last (`Last`). A root
        // contributes no guide (its own connector is `None`).
        //
        // Every column is a **fixed** [`Guide::fixed`], and a root gets no slot — the run
        // view deliberately does *not* widen columns by the parent's icon the way the peek
        // does. [`gutter`] draws a 2-cell chevron between an ancestor's connector and its
        // icon, so a child's elbow here descends from the parent's *chevron*, a clean
        // `│`→`└` join; widening would move it into the blank between chevron and icon.
        let mut child_guides = frame.guides.clone();
        if !matches!(frame.connector, Connector::None) {
            child_guides.push(Guide::fixed(matches!(frame.connector, Connector::Mid)));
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

/// The expand-reveal viewport anchor (ADR-0068): the new `top` that pulls a just-expanded
/// `node_row` to the top of the viewport so the subtree it revealed shows below it, clamped
/// to `[0, total - viewport]`. **Pure**, and reads the same `total` (the full nodes+bodies
/// walk length) [`window`] and the renderer read, so the clamp==render invariant holds
/// exactly. Because the toggled node was on screen before the toggle, `node_row >= prev_top`,
/// so this only ever scrolls *down* — never up — to bring children into view; it therefore
/// needs no `prev_top`.
///
/// Follow mode (run-tree) composes with this by routing its frontier anchor through the
/// *same* helper: while following, [`DashboardModel::tree_scroll_top`] passes the frontier
/// row as `node_row`; an expand/collapse while frozen re-anchors on the toggled node via
/// this one rule, so the two never fight — one scroll-anchor rule, not two.
pub fn reveal(total: usize, node_row: usize, viewport: usize) -> usize {
    let viewport = viewport.max(1);
    node_row.min(total.saturating_sub(viewport))
}

/// Lay the run-tree view out into a neutral [`TreeView`] (ADR-0068). `viewport` is the
/// visible body height (rows) the window is sliced to; `now` is the client's civil clock
/// (threaded as data, so the core stays a deterministic fold) a running node's *ticking*
/// TOOK is measured against; `pane_w` is the render width the rail is laid out to. Returns
/// `None` when the model is not in the tree view or the service is unknown. The visible
/// window is re-clamped here (clamp-on-read), so a tree that grew below the cursor — or
/// inserted rows above it — keeps the cursor on screen without a keypress.
///
/// Per visible row it fills the fixed-width OUT/TOOK cells (honouring the narrow-pane shed
/// policy) and budget-truncates the label so the rail can right-flush without the label
/// ever overwriting it — the deepest rows (the widest gutters, the smallest budgets) elide
/// first (ADR-0068). The rail's internal cell widths are uniform across rows, so `ST` lands
/// on one fixed screen column at every depth.
pub(crate) fn tree_view(
    model: &DashboardModel,
    viewport: usize,
    now: StampTime,
    pane_w: usize,
) -> Option<TreeView> {
    let card = model.tree_card()?;
    let rows = model.tree_rows();
    let total = rows.len();
    let viewport = viewport.max(1);
    // The cursor's row — the node row carrying `selected` (a body row is never the cursor);
    // the top of the tree when the cursor is gone (fell out of the visible set).
    let cursor_row = rows
        .iter()
        .position(|r| matches!(r, TreeVisibleRow::Node(n) if n.selected))
        .unwrap_or(0);
    // While **following**, anchor on the frontier the getter already resolved (`reveal` on
    // the growing edge) — the one place the render stops chasing the cursor. Otherwise
    // window on the cursor, the clamp-on-read discipline for a hand-scrolled tree.
    let top = if model.ui.tree_scroll().is_following() {
        model.tree_scroll_top()
    } else {
        window(total, cursor_row, viewport, model.tree_scroll_top())
    };
    let mut visible = rows[top..(top + viewport).min(total)].to_vec();
    let (show_out, show_took) = tree_columns(pane_w);
    for vrow in &mut visible {
        match vrow {
            TreeVisibleRow::Node(row) => {
                row.out_cell = if show_out {
                    format!("{:>RAIL_OUT_W$}", out_content(&*row))
                } else {
                    String::new()
                };
                row.took_cell = if show_took {
                    format!("{:>RAIL_TOOK_W$}", took_content(&*row, now))
                } else {
                    String::new()
                };
                // The label's remaining room is the pane minus the drawn gutter minus the
                // rail (right-flushed) minus a `RAIL_GAP` so a shed label's `…` never butts
                // the rail. Both the budget here and the shell's drawn gutter read the one
                // `gutter(row)` string, so the two can never drift.
                let rail_w = rail_width(&row.out_cell, &row.took_cell);
                let gutter_w = UnicodeWidthStr::width(gutter(row).as_str());
                let budget = pane_w.saturating_sub(gutter_w + rail_w + RAIL_GAP).max(1);
                row.label = truncate_width(&row.label, budget);
            }
            // A body row carries no rail; its text budget is the pane minus its gutter (the
            // continuation guides + `▏ ` bar), width-truncated with a trailing `…`.
            TreeVisibleRow::Body(body) => {
                let gutter_w = UnicodeWidthStr::width(body_gutter(&body.guides).as_str());
                let budget = pane_w.saturating_sub(gutter_w).max(1);
                if let BodyKind::Line(text) = &mut body.kind {
                    *text = truncate_width(text, budget);
                }
            }
        }
    }
    let title = format!("afkd › {} · {}", card.name, card.badge.label());
    // The scrollbar rides the *already-computed* `total`/`viewport`/`top` — no recount, so
    // the clamp count and the thumb's track are the one number (the single-walk invariant).
    let scrollbar = scrollbar(total, viewport, top);
    Some(TreeView {
        title,
        rows: visible,
        scrollbar,
    })
}

/// Render a **completed** run's tree offline to plain text lines (the `afkd trace`
/// read-back, ADR-0068 decision 5): flatten `tree` under the **default** collapse policy
/// (an empty override map — so the output is byte-identical to a fresh `afkd top` open:
/// agents fold, a failing agent auto-expands), fill each row's OUT/TOOK cells at `pane_w`,
/// and assemble each node row to one `String`. It is the text counterpart of the shell's
/// span assembler (`tree_row_line`): it reuses the very same [`flatten`], [`gutter`],
/// [`out_content`]/[`took_content`], [`rail_width`], [`truncate_width`], and
/// [`status_glyph`] helpers — only the final row → text join is new, because the shell's
/// assembler emits styled spans and a text surface needs plain bytes.
///
/// `now` is the civil clock a still-**open** node's ticking TOOK measures against. A
/// completed run has all nodes closed (TOOK reads `elapsed_ms`), so it is immaterial there;
/// the offline reader passes the file's max `at` so a truncated/killed file's leftover
/// `Running`/`Unknown` node reads ~`0.0s`, not a bogus multi-year span.
///
/// **No body rows.** A leaf's own output text lives in the live log ring, which
/// `trace.jsonl` never persists — so the offline tree is the node rows only (nesting +
/// OUT/TOOK/ST), never a leaf's body lines.
pub fn render_offline(tree: &TraceTree, pane_w: usize, now: StampTime) -> Vec<String> {
    let rows = flatten(tree, &BTreeMap::new(), None);
    rows.iter()
        .map(|row| offline_row(row, pane_w, now))
        .collect()
}

/// Assemble one flattened [`TreeRow`] into a plain-text line for [`render_offline`], the
/// thin [`TreeRow`] wrapper over the shared [`rail_line`] layout: the [`gutter`], the
/// width-budgeted label, a pad, then the right-flushed rail cells. Its layout is
/// byte-identical to the shell's `tree_row_line` and to the service-view [`peek_row_line`]
/// because all three share `rail_line`.
fn offline_row(row: &TreeRow, pane_w: usize, now: StampTime) -> String {
    rail_line(&gutter(row), &row.label, row, row.recovered, pane_w, now)
}

/// The shared full-width line layout for a rail-bearing row ([`TreeRow`] or [`PeekLine`]):
/// the `gutter`, the width-budgeted `label` (sheds to `…` first, with a reserved [`RAIL_GAP`]
/// so its `…` never butts the rail), a pad, then the right-flushed rail cells (`OUT`/`TOOK` —
/// empty when the narrow pane shed them via [`tree_columns`] — and the always-present `ST`
/// glyph) joined by [`RAIL_GAP`] gaps. The label budget and pad read the same [`rail_width`]
/// the shell does, so the rail's `ST` lands on the fixed rightmost column at `pane_w` — the
/// single layout the offline text dump, the styled tree view, and the activity peek all
/// reuse, so they cannot drift.
fn rail_line<R: RailNode>(
    gutter: &str,
    label: &str,
    node: &R,
    recovered: bool,
    pane_w: usize,
    now: StampTime,
) -> String {
    let (show_out, show_took) = tree_columns(pane_w);
    let out_cell = if show_out {
        format!("{:>RAIL_OUT_W$}", out_content(node))
    } else {
        String::new()
    };
    let took_cell = if show_took {
        format!("{:>RAIL_TOOK_W$}", took_content(node, now))
    } else {
        String::new()
    };
    let rail_w = rail_width(&out_cell, &took_cell);
    let gutter_w = UnicodeWidthStr::width(gutter);
    // Reserve a `RAIL_GAP` so a maximally truncated label's `…` keeps its gap before the rail.
    let budget = pane_w.saturating_sub(gutter_w + rail_w + RAIL_GAP).max(1);
    let label = truncate_width(label, budget);
    let label_w = UnicodeWidthStr::width(label.as_str());
    let pad = pane_w.saturating_sub(gutter_w + label_w + rail_w);
    // The present rail cells, in OUT ▸ TOOK ▸ ST order, joined by the two-space gap — the
    // same layout `rail_width` measured, so `ST` lands on the fixed right column.
    let mut cells: Vec<String> = Vec::new();
    if !out_cell.is_empty() {
        cells.push(out_cell);
    }
    if !took_cell.is_empty() {
        cells.push(took_cell);
    }
    cells.push(status_glyph(node.status(), recovered).to_string());
    format!(
        "{gutter}{label}{}{}",
        " ".repeat(pad),
        cells.join(&" ".repeat(RAIL_GAP))
    )
}

/// Which rail columns show at `pane_w` (ADR-0068 narrow-pane policy): `OUT` is shed first,
/// then `TOOK`; `ST` is never shed (status is the last thing given up). Returns
/// `(show_out, show_took)`.
pub(crate) fn tree_columns(pane_w: usize) -> (bool, bool) {
    (pane_w >= TREE_RAIL_SHOW_OUT, pane_w >= TREE_RAIL_SHOW_TOOK)
}

/// The rendered width of the rail given its present cells: the non-empty OUT/TOOK cells
/// plus the always-present ST cell, joined by [`RAIL_GAP`] gaps. Uniform across rows at a
/// given `pane_w`, so `ST` lands on one screen column.
fn rail_width(out_cell: &str, took_cell: &str) -> usize {
    let mut widths: Vec<usize> = Vec::new();
    if !out_cell.is_empty() {
        widths.push(UnicodeWidthStr::width(out_cell));
    }
    if !took_cell.is_empty() {
        widths.push(UnicodeWidthStr::width(took_cell));
    }
    widths.push(RAIL_ST_W);
    widths.iter().sum::<usize>() + RAIL_GAP * (widths.len() - 1)
}

/// The minimal per-node facts the OUT/TOOK/ST rail reads (ADR-0068), abstracted over the
/// **two** surfaces that draw it: a run-tree [`TreeRow`] and a service-view [`PeekLine`]. The
/// shared [`out_content`]/[`took_content`] read the node through this trait so a single rail
/// impl serves both — the two can never drift into a parallel rail.
pub(crate) trait RailNode {
    /// The node's step kind (drives the OUT cell's cost/size/diff branch).
    fn kind(&self) -> NodeKind;
    /// The node's display status (gates the OUT/TOOK cells and the ST glyph).
    fn status(&self) -> NodeStatus;
    /// The subtree agent cost in USD, or `None` (the `$x.xx` OUT source).
    fn cost(&self) -> Option<f64>;
    /// The node's output size, or `None` (the `N ln`/`+N −N` OUT source).
    fn out(&self) -> Option<OutSize>;
    /// The engine-measured span in milliseconds (a closed node's TOOK).
    fn elapsed_ms(&self) -> u64;
    /// The civil time the node opened (a running node's ticking TOOK anchor).
    fn at(&self) -> StampTime;
}

impl RailNode for TreeRow {
    fn kind(&self) -> NodeKind {
        self.kind
    }
    fn status(&self) -> NodeStatus {
        self.status
    }
    fn cost(&self) -> Option<f64> {
        self.cost
    }
    fn out(&self) -> Option<OutSize> {
        self.out
    }
    fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }
    fn at(&self) -> StampTime {
        self.at
    }
}

/// The `OUT` cell **content** for a row (unpadded, ADR-0068). A cell is *ongoing* or a *real
/// value* — there is no "not applicable → dash" third state. A running node has no known
/// output yet (blank); a skipped or `Unknown` node never measured one (blank). Otherwise the
/// closed value by kind — and *"nothing happened" is a number*: `Workflow`/`Agent` show
/// `$x.xx` cost (blank when the cost is unknown, but a real `Some(0.0)` is `$0.00`),
/// `Cmd`/`Tool` show `N ln`/`N B` and `0 ln` when they ran silent, an `Fs` edit shows its
/// `+N −N` diff (a U+2212 minus, matching the mock). A kind with no OUT metric of its own
/// (a `Sleep`, a container) is blank — never a misleading `0 ln`.
pub(crate) fn out_content<R: RailNode>(row: &R) -> String {
    if matches!(
        row.status(),
        NodeStatus::Running | NodeStatus::Skipped | NodeStatus::Unknown
    ) {
        return String::new();
    }
    match row.kind() {
        NodeKind::Workflow | NodeKind::Agent => {
            row.cost().map(|c| format!("${c:.2}")).unwrap_or_default()
        }
        NodeKind::Cmd | NodeKind::Tool => match row.out() {
            Some(OutSize::Lines(n)) => format!("{n} ln"),
            Some(OutSize::Bytes(n)) => format!("{n} B"),
            _ => "0 ln".to_string(),
        },
        NodeKind::Fs => match row.out() {
            Some(OutSize::Diff { added, removed }) => format!("+{added} −{removed}"),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// The `TOOK` cell **content** for a row (unpadded, ADR-0068). A **running** node ticks: its
/// span is `now − at` (never negative — [`civil_delta_ms`] saturates), so a redraw advances
/// it. A **skipped** or **`Unknown`** node never ran, so it is blank (not a false `0.0s`).
/// Every other *closed* node took real wall time — including a `Sleep`, an `Fs` edit, and the
/// containers — so it shows its engine-measured `elapsed_ms` (incl. `0.0s`); the old
/// per-kind dash masked those durations.
pub(crate) fn took_content<R: RailNode>(row: &R, now: StampTime) -> String {
    match row.status() {
        NodeStatus::Running => format_took(Duration::from_millis(civil_delta_ms(now, row.at()))),
        NodeStatus::Skipped | NodeStatus::Unknown => String::new(),
        _ => format_took(Duration::from_millis(row.elapsed_ms())),
    }
}

/// The rail's duration formatter (ADR-0068). Its **sub-minute** band stays deliberately its
/// own: `{:.1}s` one-decimal tool precision (`0.0s`, `47.2s`), distinct from the other three
/// (`logview::format_elapsed` clock-form `MM:SS`, `layout::format_elapsed` integer `{secs}s`,
/// `narrate::format_duration` two-decimal). Its **composite** (≥ 60s) tiers, however, share the
/// one canonical `Xm Ys` shape via [`crate::layout::format_two_units`] — space, no zero-pad,
/// trailing-zero dropped — so a `1m 1s` here is byte-identical to the `Last Activity` cell's.
/// Under an hour → `{m}m {s}s` (`2m 4s`, `12m 22s`, `10m`); an hour or more → `{h}h {m}m`
/// (`1h 5m`, `1h`), the minimal tier that keeps the `:>6` column from overflowing on a
/// multi-hour run.
pub(crate) fn format_took(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else if secs < 3600 {
        crate::layout::format_two_units(secs / 60, 'm', secs % 60, 's')
    } else {
        crate::layout::format_two_units(secs / 3600, 'h', (secs % 3600) / 60, 'm')
    }
}

/// Milliseconds from `at` to `now` on the civil calendar, saturating at 0 so a running
/// node's ticking TOOK is never negative (ADR-0068). Both stamps are read as **local**
/// civil time: for the common same-host `afkd top` over the UDS `now` (the client's clock)
/// and `at` (the daemon's) are one clock, so the estimate is exact; a remote TCP daemon or
/// a DST boundary can perturb a *running* node's live estimate, which is acceptable for a
/// live estimate (a closed node always uses the authoritative `elapsed_ms`).
pub(crate) fn civil_delta_ms(now: StampTime, at: StampTime) -> u64 {
    (epoch_ms(now) - epoch_ms(at)).max(0) as u64
}

/// Milliseconds since the civil epoch for a [`StampTime`] (local, zone-naive — the delta
/// of two same-zone stamps is what [`civil_delta_ms`] needs).
fn epoch_ms(t: StampTime) -> i64 {
    days_from_civil(t.year as i64, t.month as i64, t.day as i64) * 86_400_000
        + t.hour as i64 * 3_600_000
        + t.minute as i64 * 60_000
        + t.second as i64 * 1_000
        + t.millis as i64
}

/// Days since 1970-01-01 for a civil `y-m-d` (Howard Hinnant's `days_from_civil`), so a
/// stamp is reduced to a single integer for the saturating delta. Valid across the whole
/// proleptic Gregorian range.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The guides-then-connector prefix a row draws before its chevron/glyph — the ancestor
/// `│  `/`   ` guide columns followed by this node's own `├─`/`└─` connector (nothing for a
/// root). Extracted from [`gutter`] as the **single** connector implementation, so the
/// service-view peek ([`active_branch_peek`]) reuses it rather than reimplementing the indent —
/// it passes [`Connector::None`] on every row, which reduces this to the guide columns alone.
pub(crate) fn connector_prefix(guides: &[Guide], connector: Connector) -> String {
    let mut s = String::new();
    push_guides(&mut s, guides);
    s.push_str(match connector {
        Connector::Mid => TREE_CONNECTOR_MID,
        Connector::Last => TREE_CONNECTOR_LAST,
        Connector::None => "",
    });
    s
}

/// The row's gutter — the guides + connector + chevron + kind icon + trailing space the
/// shell draws *before* the label.
pub(crate) fn gutter(row: &TreeRow) -> String {
    let mut s = connector_prefix(&row.guides, row.connector);
    if let Some(collapsed) = row.chevron {
        s.push_str(if collapsed {
            TREE_CHEVRON_COLLAPSED
        } else {
            TREE_CHEVRON_EXPANDED
        });
        s.push(' ');
    }
    s.push_str(kind_glyph(row.kind));
    s.push(' ');
    s
}

/// Display-width-aware truncation to `budget` cells, eliding with a trailing `…` (U+2026)
/// when the string overruns (ADR-0068). Returns the string unchanged when it fits; floors
/// `budget` to 1. This is the shared truncation helper the tree needs and the codebase
/// otherwise lacks (the list gets truncation for free from the render toolkit's fixed-width
/// column constraint, which clips *without* an ellipsis). **Deliberately the opposite of the
/// log view**, which
/// wraps and never elides (`logview` pins that for the *log* surface); both stay true to
/// their own surface — a tree row is one node on one row, so a long command must elide, and
/// a log line must wrap so no character is ever lost.
pub(crate) fn truncate_width(s: &str, budget: usize) -> String {
    if UnicodeWidthStr::width(s) <= budget {
        return s.to_string();
    }
    let budget = budget.max(1);
    // One cell is reserved for the ellipsis.
    let target = budget - 1;
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > target {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// The **tree pane's** own nav-key hints for the combined run-view footer (ADR-0071):
/// cursor move, the collapse toggle, directional collapse/expand, bulk fold, top/frontier,
/// and the `f follow ●/○` indicator (only `f` whitens; the live `●`/`○` glyph stays in the
/// label, free to change with the follow state). The shared `Tab`/back/help/quit tail is
/// appended by [`split_footer`] — these are only the keys that drive the *focused* tree pane.
pub(crate) fn tree_nav_hints(following: bool, keys: Keys<'_>) -> Vec<Hint> {
    let follow = if following {
        "follow ●"
    } else {
        "follow ○"
    };
    [
        keys.hint_pair(act::TREE_DOWN, act::TREE_UP, "move"),
        keys.hint(act::TREE_TOGGLE, "toggle"),
        keys.hint_pair(act::TREE_COLLAPSE, act::TREE_EXPAND, "collapse/expand"),
        keys.hint_pair(act::TREE_FIRST, act::TREE_FRONTIER, "top/frontier"),
        keys.hint(act::TREE_FOLLOW, follow),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The combined run-view footer (ADR-0071): the **focused** pane's nav-key hints
/// ([`Pane::Tree`] → [`tree_nav_hints`], [`Pane::Log`] → [`crate::logview::log_nav_hints`])
/// then `Tab switch`, the `z` zoom toggle, and the shared `o/Esc back · ? help · q quit` tail.
/// One focus-aware footer for the split (the panes render no footer of their own). `following`
/// is the **focused** pane's own follow state. `maximized` (slice B) relabels the zoom key
/// `z split` and appends a bare `maximized` indicator; split mode advertises `z zoom`. The
/// `z` label change mirrors the `f follow ●/○` state-in-label pattern, and the bare
/// `maximized` word sidesteps the glyph-family single-source rule (like the `(esc)`
/// affordance). Bracket-free and `NO_COLOR`-safe — keys whiten structurally via the [`Hint`]
/// enum.
///
/// Two [`Hint::Break`] markers cut it into the categories the shell's column grid lays out
/// ([`crate::legend::grid_rows`]): the focused pane's nav keys · `switch`/`zoom`/`scope` ·
/// the globals. The `maximized` tag stays the trailing `Bare` it is, and rides the grid's
/// header row.
pub(crate) fn split_footer(
    focus: Pane,
    following: bool,
    maximized: bool,
    keys: Keys<'_>,
) -> Vec<Hint> {
    let mut hints = match focus {
        Pane::Tree => tree_nav_hints(following, keys),
        Pane::Log => crate::logview::log_nav_hints(following, keys),
    };
    // Category seams (`Hint::Break`) for the shell's column grid: navigate the focused pane ·
    // the frame · the daemon. The nav category is five hints, so it spills into a second
    // column beside itself.
    hints.push(Hint::Break);
    hints.extend(keys.hint(act::RUN_FOCUS_NEXT, "switch"));
    // The zoom key's label carries the mode (mirrors `f follow ●/○`): `zoom` when split, `split`
    // when maximized (the key that undoes it).
    hints.extend(keys.hint(act::RUN_ZOOM, if maximized { "split" } else { "zoom" }));
    // The cross-pane `s` scopes the log pane to the tree cursor's node / back to the whole
    // service (ADR-0071 slice C). Stateless here — the *current* scope lives in the log pane's
    // title (`Log · <node>` vs `Log · all`), like the `f`/`z` state-in-label pattern's sibling.
    hints.extend(keys.hint(act::RUN_SCOPE, "scope"));
    hints.push(Hint::Break);
    hints.extend(
        [
            keys.hint_all(act::RUN_BACK, "back"),
            keys.hint(act::HELP, HELP_LABEL),
            keys.hint(act::QUIT, "quit"),
        ]
        .into_iter()
        .flatten(),
    );
    // A trailing bare `· maximized` status tag when a pane is zoomed (glued to `q quit`; it
    // carries its own connector spacing, like the filter `(esc)` affordance).
    if maximized {
        hints.push(Hint::bare(" · maximized"));
    }
    hints
}

/// The text after the kind glyph for one node: its label, or `label detail` when the node
/// carries a detail. Shared by the run-tree render ([`flatten`]) and the service-view peek
/// (`model::refresh_peek`) so the two surfaces cannot drift. Each caller prepends
/// [`kind_glyph`] itself (the tree row carries `kind` separately; the peek stringifies it).
///
/// The headline is the node's live [`relabel`](Node::relabel) when it carries one (a
/// `times` loop's pass counter, `times 2/3`), else the label it opened with — so both
/// surfaces track a running loop through this one seam.
pub fn node_line(node: &Node) -> String {
    let label = node.relabel.as_deref().unwrap_or(&node.label);
    let composed = if node.detail.is_empty() {
        label.to_string()
    } else {
        format!("{label} {}", node.detail)
    };
    sanitize_label(&composed)
}

/// Flatten a composed node label to a single logical line so the two surfaces render
/// identically. The tree render puts the label in a ratatui `Span` (which collapses an embedded
/// `\n` inline) while the peek puts it in a table `Cell` (which honours the `\n` but clips to the
/// one-row height) — same raw string, different output. Folding here, upstream of every
/// [`truncate_width`] call on both surfaces, kills the drift and lets the width budget and `…`
/// land on the final text. Each whitespace-or-control char folds to a single space and
/// consecutive such chars collapse to one, so a continuation line's indentation doesn't leave a
/// long gap; single spaces inside the command are preserved.
fn sanitize_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    // Trim the single trailing fold, if any; leading was never emitted.
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// The service-view activity peek's per-line render datum (ADR-0068/ADR-0070): the untruncated
/// `{kind_glyph} {node_line}` label plus the per-node facts the shared OUT/TOOK/ST rail reads.
/// Built by [`PeekLine::from_node`] so both the label formatting and the rail cells come from
/// the same helpers the run tree uses — the peek and the tree can never drift into two rails.
#[derive(Debug, Clone, PartialEq)]
pub struct PeekLine {
    /// The untruncated peek label: the kind glyph then the shared `label detail`
    /// ([`node_line`]). [`peek_row_line`] budget-truncates it so the right-flushed rail
    /// lands after it.
    pub label: String,
    /// The node's kind — the [`RailNode`] fact the OUT cell's branch reads.
    kind: NodeKind,
    /// The node's status — the ST glyph, and the gate on the OUT/TOOK cells. `pub` so the
    /// layout layer can key the peek's ST hue off it ([`shell::peek_row_spans`]), reusing the
    /// tree's `status_cell`/`status_style` rather than a second colour map.
    pub status: NodeStatus,
    /// The subtree agent cost (a root/agent/container carries one; a leaf does not).
    cost: Option<f64>,
    /// The node's output size, or `None`.
    out: Option<OutSize>,
    /// The engine-measured span in milliseconds (0 until closed).
    elapsed_ms: u64,
    /// The civil time the node opened — a running node's ticking TOOK anchor.
    at: StampTime,
    /// The ancestor indent columns above this peek row — the same fact a [`TreeRow`] carries,
    /// drawn by the shared [`connector_prefix`] so the peek nests without a second rail.
    /// Empty for a depth-0 (flat/not-yet-nested) row.
    ///
    /// **One column per ancestor, the root included** (`guides.len() == depth`, *not* the
    /// tree's `depth - 1`), every one a uniform [`Guide::pad`] of [`PEEK_INDENT_W`] cells: a
    /// row sits exactly two spaces right of its parent, at any depth and any icon width.
    pub guides: Vec<Guide>,
    /// Always [`Connector::None`] — the peek **indents**, it draws no box-drawing. Its
    /// ancestor chain is linear and its one leaf level is glyph-distinguished, so `├─`/`└─`
    /// carried no information while costing the label its columns. The field stays (rather
    /// than the peek forking its own prefix builder) so [`connector_prefix`] is shared with
    /// the run tree verbatim.
    pub connector: Connector,
}

impl PeekLine {
    /// Build a [`PeekLine`] from a folded [`Node`], with no depth (a flat depth-0 row): the
    /// label is the kind glyph + the shared [`node_line`] (byte-identical to the tree), and the
    /// rail facts are read straight off the node. The parity guard compares this label to the
    /// tree's, so the label formatting stays shared.
    pub fn from_node(node: &Node) -> PeekLine {
        Self::from_node_at(node, Vec::new(), Connector::None)
    }

    /// Build a [`PeekLine`] from a folded [`Node`] at a known depth in the active-branch
    /// mini-tree — the same label/rail construction as [`from_node`], carrying the `guides`
    /// and `connector` the shell draws to nest the row.
    ///
    /// The label is `{kind_glyph} {node_line}` — the indent then the icon, with **nothing
    /// between them** (no chevron, unlike the run tree's [`gutter`]), so the kind glyph is
    /// what distinguishes the rows the flat indent no longer connects.
    pub(crate) fn from_node_at(node: &Node, guides: Vec<Guide>, connector: Connector) -> PeekLine {
        PeekLine {
            label: format!("{} {}", kind_glyph(node.kind), node_line(node)),
            kind: node.kind,
            status: node.status,
            cost: node.cost,
            out: node.out,
            elapsed_ms: node.elapsed_ms,
            at: node.at,
            guides,
            connector,
        }
    }
}

impl RailNode for PeekLine {
    fn kind(&self) -> NodeKind {
        self.kind
    }
    fn status(&self) -> NodeStatus {
        self.status
    }
    fn cost(&self) -> Option<f64> {
        self.cost
    }
    fn out(&self) -> Option<OutSize> {
        self.out
    }
    fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }
    fn at(&self) -> StampTime {
        self.at
    }
}

/// The service-view peek's **active-branch** selector (the card's hierarchy peek): instead of
/// the flat newest-N nodes, render the branch from the run's root down to the innermost active
/// container, then that container's newest `max_leaves` children as the rolling leaf level —
/// each row carrying the `guides`/`connector` the shell nests it with, so the peek reads as a
/// scoped slice of the run tree rather than a flat list.
///
/// The active branch is a *linear* chain (each ancestor the only node shown at its level) plus
/// one sibling group of leaves, so a row's indent is fully determined by its index — there is
/// no cross-sibling `│` continuation to track, and no connector worth drawing (see
/// [`PeekLine::connector`]). Every level is a flat [`PEEK_INDENT_W`] pad, which spends the
/// peek's scarce width on the label rather than on box-drawing. The **full** path renders, root to
/// innermost container — one row per ancestor, no elision — so the height is bounded at
/// `depth + PEEK_LINES` rows (the ancestor depth is small by construction; the rolling leaf
/// level is the only true explosion axis and keeps its `max_leaves` cap). An empty tree yields
/// `vec![]` (the `empty` placeholder); a not-yet-nested run (leaves at top level) degrades to
/// [`TraceTree::latest_run_roots`] at depth 0 — never one row per remembered fire, since the
/// tree unions a service's whole retained history. `O(depth + leaf window)` — no worse than the old
/// `recent()`, so the heartbeat/in-band cadence is unchanged.
///
/// The container is anchored on the **newest node with children**
/// ([`TraceTree::peek_container`]), not the newest-*opened* node: on a finished run the last
/// node to open is often a shallow childless guard beside the interesting container, so
/// rolling its siblings would rest one level too shallow (the agent's tool leaves would
/// vanish). Descending to the newest container keeps the live growing edge (the streaming
/// agent is still the newest container) while giving a finished run the same nested shape —
/// and, when the newest fire is still a bare root, keeps the last fire that has content on
/// screen instead of blanking to one row (see [`TraceTree::peek_container`]).
pub(crate) fn active_branch_peek(tree: &TraceTree, max_leaves: usize) -> Vec<PeekLine> {
    // The rolling leaf group + the innermost container. Anchor on the newest node *with
    // children* ([`TraceTree::peek_container`]) so a finished run descends past a trailing
    // childless guard to the real container (the agent) and rolls its tool leaves — reading
    // like its live self. No container means *nothing* retained has children, i.e. every root is
    // a childless single-node step → roll [`TraceTree::latest_run_roots`] (the depth-0 degrade
    // case), with no ancestor path. Deliberately not `tree.roots()`: a tree unions all of a
    // service's fires, so rolling every root paints one bare row per remembered fire, not a run.
    let (container, rolling_group): (Option<u64>, &[u64]) = match tree.peek_container() {
        Some(c) => (
            Some(c),
            tree.get(c).map(|n| n.children.as_slice()).unwrap_or(&[]),
        ),
        None => (None, tree.latest_run_roots()),
    };

    // The ancestor path, root first: walk `parent` pointers up from the container.
    let mut path: Vec<u64> = Vec::new();
    let mut cur = container;
    while let Some(id) = cur {
        path.push(id);
        cur = tree.get(id).and_then(|n| n.parent);
    }
    path.reverse();

    // The indent columns, one per ancestor in `path` — computed **once** here and sliced per
    // row, so the ancestor rows and the rolling leaves cannot drift into two different
    // indents. Every column is the same `PEEK_INDENT_W` pad, the root's included: no bar (the
    // ancestor chain is linear, so there is no cross-sibling continuation to carry) and no
    // connector width (see [`PeekLine::connector`] — the peek draws no box-drawing at all).
    let columns: Vec<Guide> = vec![Guide::pad(PEEK_INDENT_W); path.len()];

    let mut out: Vec<PeekLine> = Vec::new();
    // Ancestor rows: the full chain, root first, one row per ancestor (no elision), each
    // indented by the columns of the ancestors above it.
    for (i, &id) in path.iter().enumerate() {
        let guides = columns[..i].to_vec();
        if let Some(node) = tree.get(id) {
            out.push(PeekLine::from_node_at(node, guides, Connector::None));
        }
    }

    // The rolling leaf level: the newest `max_leaves` children off the tail of the group,
    // preserving open order. A leaf hangs off the innermost container, so it carries the full
    // `columns` set — every ancestor above it, root included.
    let level = path.len();
    let start = rolling_group.len().saturating_sub(max_leaves);
    let window = &rolling_group[start..];
    for &id in window {
        let Some(node) = tree.get(id) else { continue };
        let guides = if level == 0 {
            Vec::new()
        } else {
            columns.clone()
        };
        out.push(PeekLine::from_node_at(node, guides, Connector::None));
    }
    out
}

/// The full-width service-view peek line (ADR-0068/ADR-0070): the finished `String` the
/// shell overpaints into the row's full-content-width rect. A thin wrapper over the shared
/// [`rail_line`], so the peek's `gutter` + width-budgeted label + right-flushed OUT/TOOK/ST
/// rail land on exactly the same columns as the run tree (`ST` on the rightmost content
/// column at `pane_w`, `OUT`/`TOOK` shed via [`tree_columns`], the label sheds to `…`
/// first) — the same layout, not a parallel rail. A peek is never a recovered rollup, so
/// `recovered = false`.
///
/// `now` is the client's civil clock a **running** node's ticking TOOK measures against;
/// `None` (before the shell's first `draw_list` has stamped a clock) anchors it on the node's
/// own `at`, so a still-open node reads ~`0.0s` for at most one frame rather than a bogus span.
pub(crate) fn peek_row_line(
    line: &PeekLine,
    now: Option<StampTime>,
    pane_w: usize,
    gutter: &str,
) -> String {
    rail_line(
        gutter,
        &line.label,
        line,
        false,
        pane_w,
        now.unwrap_or(line.at),
    )
}

/// The icon glyph for a node kind (ADR-0068). Pure (the shell owns only the hue).
///
/// Every glyph is *alignment-safe*: its `unicode_width` measurement equals what a
/// terminal paints, so the right-flushed rail (OUT/TOOK/ST) lands on one column on
/// every row. The genuine width-2 emoji (`🤖 🔧 🌿 🚀 🔒 🌀`) already paint 2; every width-1
/// symbol carries a trailing VS15 (`\u{fe0e}`) forcing *text* presentation, so an
/// emoji-presentation-default terminal paints 1 (measured) instead of 2.
pub fn kind_glyph(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Workflow => "🚀",
        NodeKind::Agent => "🤖",
        NodeKind::Cmd => "⚙\u{fe0e}",
        NodeKind::Tool => "🔧",
        NodeKind::Sandbox => "🔒",
        NodeKind::Worktree => "🌿",
        NodeKind::Guard => "⊘\u{fe0e}",
        NodeKind::Parallel => "∥\u{fe0e}",
        NodeKind::Repeat => "🌀",
        NodeKind::Sleep => "⏱\u{fe0e}",
        NodeKind::Fs => "✎\u{fe0e}",
        NodeKind::Lifecycle => "⚑\u{fe0e}",
    }
}

/// The display column `icon` starts at on a rendered line — the peek's geometry, measured off
/// the rendered string rather than recomputed. Shared by the treeview and layout tests so both
/// surfaces read the rule (**level *n*'s icon starts [`PEEK_INDENT_W`]`* n` cells past the
/// root's**) one way, each relative to its own outer gutter.
#[cfg(test)]
pub(crate) fn icon_col(line: &str, icon: &str) -> usize {
    let at = line.find(icon).expect("the row draws its kind icon");
    UnicodeWidthStr::width(&line[..at])
}

/// The status glyph for a row (ADR-0068): the named set `✓ ✗ ⋯ ⊘` plus the derived
/// recovered marker `↻`. A `Killed` folds into the failure `✗` (a kill is a non-success);
/// `Running`/`Unknown` both read `⋯` (no known terminal outcome — never a false `✓`/`✗`).
/// The shell's `status_style` owns the hue on top of this.
///
/// Each glyph carries a trailing VS15 (`\u{fe0e}`): it sits *in* the `ST` cell, so an
/// emoji-presentation terminal painting `✓`/`✗` 2 columns wide would over-fill the rail
/// and shift it. VS15 forces text presentation (painted 1 == measured 1, alignment-safe).
pub(crate) fn status_glyph(status: NodeStatus, recovered: bool) -> &'static str {
    if recovered {
        return "↻\u{fe0e}";
    }
    match status {
        NodeStatus::Ok => "✓\u{fe0e}",
        NodeStatus::Failed | NodeStatus::Killed => "✗\u{fe0e}",
        NodeStatus::Skipped => "⊘\u{fe0e}",
        NodeStatus::Running | NodeStatus::Unknown => "⋯\u{fe0e}",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testkit::{assert_no_literal_key_survives, keymap_of, stock, total_rebind};
    use crate::model::PEEK_LINES;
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

    fn none() -> BTreeMap<u64, bool> {
        BTreeMap::new()
    }

    /// An empty **body-expanded** set (the [`with_bodies`] arg — a distinct concern from the
    /// collapse [`none`] map).
    fn no_bodies() -> BTreeSet<u64> {
        BTreeSet::new()
    }

    /// An `Opened` for node `id` under `parent` of an explicit `kind`, labelled `label`.
    fn opened_kind(id: u64, parent: Option<u64>, kind: NodeKind, label: &str) -> TraceEvent {
        TraceEvent::Opened {
            node: EngineTraceNode {
                id,
                parent,
                kind,
                label: label.into(),
                detail: String::new(),
            },
            at: stamp(),
        }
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
        assert_eq!(rows[0].guides, Vec::<Guide>::new());
        assert_eq!(rows[1].connector, Connector::Mid, "a has sibling b below");
        assert_eq!(rows[1].guides, Vec::<Guide>::new());
        // a1 sits under a (which is Mid), so its guide continues a's `│`.
        assert_eq!(rows[2].connector, Connector::Last);
        assert_eq!(
            rows[2].guides,
            vec![Guide::fixed(true)],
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
        collapsed.insert(1, true);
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
        // An explicit override collapses this `Cmd` root even though its subtree failed —
        // override wins over the failure auto-expand (precedence `override > failure`).
        let mut collapsed = none();
        collapsed.insert(1, true);
        let rows = flatten(&tree, &collapsed, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, NodeStatus::Failed);
        assert!(!rows[0].recovered);
        assert_eq!(status_glyph(rows[0].status, rows[0].recovered), "✗\u{fe0e}");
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
        collapsed.insert(1, true);
        let rows = flatten(&tree, &collapsed, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, NodeStatus::Ok);
        assert!(
            rows[0].recovered,
            "the subtree failed but the run came back green"
        );
        assert_eq!(status_glyph(rows[0].status, rows[0].recovered), "↻\u{fe0e}");

        // Expanded, the same parent shows its own `Ok` (`✓`), never recovered.
        let rows = flatten(&tree, &none(), None);
        let root = rows.iter().find(|r| r.id == 1).unwrap();
        assert_eq!(root.status, NodeStatus::Ok);
        assert!(!root.recovered);
        assert_eq!(status_glyph(root.status, root.recovered), "✓\u{fe0e}");
    }

    #[test]
    fn an_agent_collapses_by_default() {
        // An `Agent` with a tool child lands collapsed under an empty override map — the
        // agent row reads collapsed and its child is hidden (one row for the subtree).
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Agent, "builder"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Tool, "Bash"));
        let rows = flatten(&tree, &none(), None);
        assert_eq!(rows.len(), 1, "the agent's tool subtree is hidden");
        assert_eq!(rows[0].id, 1);
        assert_eq!(rows[0].chevron, Some(true), "the agent reads collapsed");
    }

    #[test]
    fn the_sandbox_workflow_agent_skeleton_is_expanded_by_default() {
        // `Sandbox ▸ Workflow ▸ Agent ▸ Tool` under an empty map shows the sandbox and
        // workflow expanded (chevron `false`) and the agent present but collapsed — the tool
        // child is hidden, so the skeleton is exactly the three container rows + the agent.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Sandbox, "sandbox"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Workflow, "wf"));
        tree.apply(opened_kind(3, Some(2), NodeKind::Agent, "agent"));
        tree.apply(opened_kind(4, Some(3), NodeKind::Tool, "Bash"));
        let rows = flatten(&tree, &none(), None);
        let ids: Vec<u64> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 2, 3], "sandbox, workflow, agent — no tool row");
        assert_eq!(rows[0].chevron, Some(false), "sandbox expanded");
        assert_eq!(rows[1].chevron, Some(false), "workflow expanded");
        assert_eq!(rows[2].chevron, Some(true), "agent collapsed");
    }

    #[test]
    fn a_failing_agent_auto_expands_and_an_override_collapses_it() {
        // An agent whose subtree failed auto-expands under an empty map (find the `✗`
        // fast), and an explicit override collapses it anyway — the collapsed agent still
        // rolls the failure up onto its own row (`✗` never buried).
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Agent, "builder"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Tool, "Bash"));
        tree.apply(closed(2, EngineNodeStatus::Failed));
        // Empty map: the failing agent auto-expands, so its failed child row is present.
        let rows = flatten(&tree, &none(), None);
        assert_eq!(rows.len(), 2, "the failing agent is auto-expanded");
        assert_eq!(rows[0].chevron, Some(false), "agent expanded to show the ✗");
        assert_eq!(rows[1].id, 2);
        assert_eq!(rows[1].status, NodeStatus::Failed);
        // Override wins over the failure: collapse the agent, and the `✗` rolls up.
        let mut collapsed = none();
        collapsed.insert(1, true);
        let rows = flatten(&tree, &collapsed, None);
        assert_eq!(rows.len(), 1, "the override folds the failing agent");
        assert_eq!(rows[0].chevron, Some(true));
        assert_eq!(rows[0].status, NodeStatus::Failed, "the ✗ is rolled up");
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
        assert_eq!(rows[0].label, "builder 20-plan-build.md");
    }

    #[test]
    fn node_line_composes_label_and_detail() {
        // The shared helper the tree render and the peek both route through: `label detail`
        // when a detail is present, a bare `label` when it is empty.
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
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 2,
                parent: None,
                kind: NodeKind::Guard,
                label: "test -f blocked".into(),
                detail: String::new(),
            },
            at: stamp(),
        });
        assert_eq!(node_line(tree.get(1).unwrap()), "builder 20-plan-build.md");
        assert_eq!(node_line(tree.get(2).unwrap()), "test -f blocked");
    }

    #[test]
    fn node_line_prefers_the_live_relabel() {
        // A running `times` loop: the node opened `times 3` and has since been relabelled
        // to the pass it is on, so both surfaces read the live counter. A node with no
        // relabel still reads its as-opened label, and a relabelled node with a detail
        // still composes `label detail` off the overlay.
        let mut tree = TraceTree::default();
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Repeat,
                label: "times 3".into(),
                detail: String::new(),
            },
            at: stamp(),
        });
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 2,
                parent: None,
                kind: NodeKind::Agent,
                label: "builder".into(),
                detail: "20-plan-build.md".into(),
            },
            at: stamp(),
        });
        assert_eq!(node_line(tree.get(1).unwrap()), "times 3", "no relabel yet");

        tree.apply(TraceEvent::Relabeled {
            id: 1,
            label: "times 2/3".into(),
        });
        tree.apply(TraceEvent::Relabeled {
            id: 2,
            label: "builder (retry)".into(),
        });
        assert_eq!(node_line(tree.get(1).unwrap()), "times 2/3");
        assert_eq!(
            node_line(tree.get(2).unwrap()),
            "builder (retry) 20-plan-build.md",
            "the detail still rides behind the overlaid label",
        );
        // The tree row is built from the same helper, so it reads the live counter too.
        let rows = flatten(&tree, &none(), None);
        assert_eq!(rows[0].label, "times 2/3");
    }

    #[test]
    fn node_line_flattens_embedded_newlines() {
        // A multi-line shell command: the continuation line's leading indentation must collapse
        // to a single space (no long gap), while single spaces inside the command survive.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "d=/x; \\\n    git -C $d fetch --quiet"));
        assert_eq!(
            node_line(tree.get(1).unwrap()),
            "d=/x; \\ git -C $d fetch --quiet",
            "\\n + indentation collapses to one space; interior single spaces kept"
        );
        assert!(!node_line(tree.get(1).unwrap()).contains('\n'));
    }

    #[test]
    fn peek_and_tree_agree_on_multiline_label() {
        // The card's required shared test: from one tree with a `\n`-containing label, the tree
        // row label and the peek label body must be byte-identical single lines. The peek
        // prepends its own kind glyph, so strip that before comparing.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "a=1; \\\n\tb=2; echo $a $b"));
        let node = tree.get(1).unwrap();

        let tree_label = flatten(&tree, &none(), None)[0].label.clone();
        let peek = PeekLine::from_node(node);
        let glyph_prefix = format!("{} ", kind_glyph(node.kind));
        let peek_body = peek.label.strip_prefix(&glyph_prefix).unwrap();

        assert_eq!(tree_label, peek_body, "peek == tree for a multi-line label");
        assert!(
            !tree_label.contains('\n'),
            "the shared label is single-line"
        );
        assert_eq!(tree_label, "a=1; \\ b=2; echo $a $b");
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
    fn reveal_anchors_the_node_toward_the_top() {
        // The expanded node is pulled to the top of the viewport so its revealed subtree
        // shows below it; near the end it clamps to the last page, node still visible
        //; a tree shorter than the viewport pins to the top.
        assert_eq!(reveal(20, 8, 5), 8, "mid-tree: node goes to the top");
        assert_eq!(
            reveal(20, 18, 5),
            15,
            "near the end: clamped to `total - viewport`, node still on screen"
        );
        assert_eq!(reveal(3, 0, 5), 0, "tree shorter than the viewport");
        // A zero viewport is treated as one row (mirrors `window`).
        assert_eq!(reveal(20, 8, 0), 8, "zero viewport clamps to one");
    }

    /// The rail is right-flushed by `unicode_width`, so it lands on one column only if
    /// every glyph's *measured* width equals what the terminal *paints*. A glyph is
    /// alignment-safe iff it is one of:
    ///   - all-ASCII (painted 1:1 — a structural branch no kind glyph exercises today);
    ///   - a genuine width-2 emoji (measured 2 == painted 2, e.g. `🤖 🔧 🌿 🚀`);
    ///   - a width-1 symbol forced to *text* presentation with a trailing VS15
    ///     (`\u{fe0e}`), so an emoji-presentation-default terminal paints 1, not 2.
    ///
    /// This structurally forbids a bare width-1 non-ASCII glyph — the exact class that
    /// misaligns the rail — so re-introducing an un-suffixed `✎`/`⚙`/`✓` fails here.
    fn assert_alignment_safe(g: &str) {
        let w = UnicodeWidthStr::width(g);
        let ascii = g.is_ascii();
        let wide_emoji = w == 2;
        let text_forced = g.ends_with('\u{fe0e}') && w == 1;
        assert!(
            ascii || wide_emoji || text_forced,
            "glyph {g:?} (measured width {w}) is not alignment-safe: it must be ASCII, a \
             width-2 emoji, or a width-1 symbol suffixed with VS15 (text presentation)",
        );
        assert!(!g.is_empty(), "the render never blanks a row: {g:?}");
    }

    #[test]
    fn every_tree_glyph_is_alignment_safe() {
        // Enforce measured == painted for every kind icon and status glyph, using the
        // same `UnicodeWidthStr::width` the renderer's pad math reads.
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
            assert_alignment_safe(kind_glyph(kind));
        }
        for status in [
            NodeStatus::Ok,
            NodeStatus::Failed,
            NodeStatus::Killed,
            NodeStatus::Skipped,
            NodeStatus::Running,
            NodeStatus::Unknown,
        ] {
            assert_alignment_safe(status_glyph(status, false));
        }
        assert_alignment_safe(status_glyph(NodeStatus::Ok, true)); // recovered `↻`

        // Pin the three ADR-0068 swap targets so a silent future re-swap trips here: the
        // Sandbox lock, the Workflow rocket and the Repeat cyclone are all genuine width-2
        // emoji (no text form to select — VS15 would be inert), all proven alignment-safe
        // above. The bare literals also reject a re-added variation selector — the VS15 that
        // painted `Repeat` dim inside the gutter before this swap.
        assert_eq!(kind_glyph(NodeKind::Sandbox), "🔒");
        assert_eq!(kind_glyph(NodeKind::Workflow), "🚀");
        assert_eq!(kind_glyph(NodeKind::Repeat), "🌀");
    }

    #[test]
    fn split_footer_names_the_focused_panes_keys_unbracketed() {
        let tree = crate::legend::render_text(&split_footer(Pane::Tree, false, false, stock()));
        for needle in [
            "j/k move",
            "Enter toggle",
            "h/l collapse/expand",
            "g/G top/frontier",
            "f follow",
            "Tab switch",
            "z zoom",
            // ADR-0071 slice C: the cross-pane log-scope key, stateless in the footer (the live
            // scope lives in the log pane's title).
            "s scope",
            "o/Esc back",
            "? help",
            "q quit",
        ] {
            assert!(
                tree.contains(needle),
                "tree footer names {needle:?}: {tree}"
            );
        }
        // Half-page paging is gone from the tree — it is a short, navigable surface; the key
        // survives only on the long, scrollable log pane below.
        assert!(
            !tree.contains("Ctrl+U/D"),
            "tree footer drops the half-page key: {tree}"
        );
        // The log-focus footer names the log nav keys (scroll/page) + the same shared tail.
        let log = crate::legend::render_text(&split_footer(Pane::Log, false, false, stock()));
        for needle in [
            "scroll",
            // Half-page paging stays on the log pane — long, scrollable output is where it pays.
            "Ctrl+U/D ½page",
            "PgUp/PgDn page",
            "Tab switch",
            "z zoom",
            "s scope",
            "o/Esc back",
            "q quit",
        ] {
            assert!(log.contains(needle), "log footer names {needle:?}: {log}");
        }
        // Neither carries the other pane's distinctive nav vocab (focus-appropriate).
        assert!(
            !tree.contains("scroll"),
            "tree footer omits log nav: {tree}"
        );
        assert!(
            !log.contains("collapse/expand"),
            "log footer omits tree nav: {log}"
        );
        for f in [&tree, &log] {
            assert!(!f.contains('['), "no bracket survives: {f}");
            // The two-space hint join is load-bearing (`legend::wrap_hints` breaks on it).
            assert!(f.contains("  "), "hints are two-space joined: {f}");
        }
        // Drift guard: both focus footers' named/modifier keys stay canonical Title-case, in
        // both the split and maximized modes.
        for focus in [Pane::Tree, Pane::Log] {
            for following in [false, true] {
                for maximized in [false, true] {
                    crate::legend::assert_canonical_key_glyphs(&split_footer(
                        focus,
                        following,
                        maximized,
                        stock(),
                    ));
                }
            }
        }
    }

    #[test]
    fn the_split_footer_marks_its_category_seams() {
        // The run view cuts the same way the list arm does: navigate the focused pane · the
        // frame · the daemon. The seams are what the shell's column grid lays out, so they are
        // asserted on the pure footer, per focus and per zoom state.
        let categories = |footer: &[Hint]| -> Vec<String> {
            footer
                .split(|h| matches!(h, Hint::Break))
                .map(crate::legend::render_text)
                .collect()
        };
        assert_eq!(
            categories(&split_footer(Pane::Tree, false, false, stock())),
            [
                "j/k move  Enter toggle  h/l collapse/expand  g/G top/frontier  f follow ○",
                "Tab switch  z zoom  s scope",
                "o/Esc back  ? help  q quit",
            ]
        );
        // The zoomed log focus: the nav category tracks the focused pane, `z` names the key
        // that undoes the zoom, and the `maximized` tag stays glued to the last global.
        assert_eq!(
            categories(&split_footer(Pane::Log, true, true, stock())),
            [
                "k/j or ↑↓ scroll  Ctrl+U/D ½page  PgUp/PgDn page  g/G top/bot  f follow ●",
                "Tab switch  z split  s scope",
                "o/Esc back  ? help  q quit · maximized",
            ]
        );
    }

    #[test]
    fn a_rebound_tree_key_shows_in_the_split_footer() {
        // Rebinding the tree toggle and the cross-pane back key moves
        // both footer glyphs — the toggle cell and the multi-spelling back cell, which
        // teaches every bound alternative.
        let keymap = keymap_of("keys { output { back w esc\ntree { toggle v } } }");
        let footer = crate::legend::render_text(&split_footer(
            Pane::Tree,
            false,
            false,
            Keys::from(&keymap),
        ));
        assert!(
            footer.contains("v toggle") && footer.contains("w/Esc back"),
            "the bound keys are shown: {footer}"
        );
        assert!(
            !footer.contains("Enter toggle") && !footer.contains("o/Esc back"),
            "no stale glyph survives: {footer}"
        );
    }

    #[test]
    fn no_split_footer_glyph_survives_a_total_rebind() {
        // Over the whole branch matrix — both panes × follow × zoom —
        // no key character in the footer may still be a hardcoded default.
        let keymap = total_rebind();
        let keys = Keys::from(&keymap);
        for focus in [Pane::Tree, Pane::Log] {
            for following in [false, true] {
                for maximized in [false, true] {
                    assert_no_literal_key_survives(&split_footer(
                        focus, following, maximized, keys,
                    ));
                }
            }
        }
    }

    #[test]
    fn split_footer_advertises_zoom_when_split_and_split_plus_maximized_when_maximized() {
        // AC (ADR-0071 slice B): the footer reflects the mode. Split advertises `z zoom` and no
        // `maximized` marker; maximized relabels the key `z split` and appends the bare
        // `maximized` indicator. Proven for both focuses (the zoom hint is focus-independent).
        for focus in [Pane::Tree, Pane::Log] {
            let split = crate::legend::render_text(&split_footer(focus, false, false, stock()));
            assert!(split.contains("z zoom"), "split advertises zoom: {split}");
            assert!(
                !split.contains("maximized"),
                "split has no maximized marker: {split}"
            );
            let maxed = crate::legend::render_text(&split_footer(focus, false, true, stock()));
            assert!(
                maxed.contains("z split"),
                "maximized advertises the back-to-split key: {maxed}"
            );
            assert!(
                maxed.contains("maximized"),
                "maximized names the mode: {maxed}"
            );
            assert!(
                !maxed.contains("z zoom"),
                "maximized drops the zoom label: {maxed}"
            );
        }
    }

    #[test]
    fn split_footer_shows_the_focused_panes_follow_indicator() {
        assert!(
            split_footer(Pane::Tree, true, false, stock()).contains(&Hint::key("f", "follow ●")),
            "tree engaged"
        );
        assert!(
            split_footer(Pane::Tree, false, false, stock()).contains(&Hint::key("f", "follow ○")),
            "tree disengaged"
        );
        assert!(
            split_footer(Pane::Log, true, false, stock()).contains(&Hint::key("f", "follow ●")),
            "log engaged"
        );
        assert!(
            split_footer(Pane::Log, false, false, stock()).contains(&Hint::key("f", "follow ○")),
            "log disengaged"
        );
    }

    #[test]
    fn render_offline_emits_one_text_row_per_node_with_the_rail() {
        // The offline read-back (ADR-0068 decision 5): a folded chain renders one plain-text
        // line per node, each carrying its kind icon, label, and the right-flushed ST glyph —
        // the same layout the shell's span assembler draws, in text.
        let tree = chain();
        let lines = render_offline(&tree, 100, stamp());
        assert_eq!(lines.len(), 3, "root + child + grandchild: {lines:?}");
        assert!(lines[0].contains("root"), "{}", lines[0]);
        assert!(lines[2].contains("grandchild"), "{}", lines[2]);
        for line in &lines {
            assert!(line.ends_with("✓\u{fe0e}"), "ST is flush-right: {line:?}");
            assert!(line.contains("0.0s"), "closed TOOK shows: {line:?}");
        }
    }

    #[test]
    fn render_offline_uses_the_default_collapse_policy() {
        // Byte-identical to a fresh `afkd top` open: an agent folds by default, so its tool
        // child is hidden — the offline dump is not a fully-expanded variant.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "wf"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Agent, "builder"));
        tree.apply(opened_kind(3, Some(2), NodeKind::Tool, "Bash"));
        let lines = render_offline(&tree, 100, stamp());
        assert_eq!(lines.len(), 2, "the agent's tool subtree folds: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("builder")));
        assert!(!lines.iter().any(|l| l.contains("Bash")), "{lines:?}");
    }

    #[test]
    fn rail_line_reserves_a_gap_between_a_truncated_label_and_the_rail() {
        // A label that would reach the right-flushed rail keeps >= RAIL_GAP whitespace before
        // the rail's first cell — never the butting `…1393 ln`.
        let pane_w = 70; // wide enough that OUT + TOOK + ST all show (>= TREE_RAIL_SHOW_OUT)
        let mut r = row(NodeKind::Cmd, NodeStatus::Ok);
        r.out = Some(OutSize::Lines(1393)); // the card's `1393 ln` — a full 7-wide OUT cell
        r.elapsed_ms = 500; // `0.5s`
        let gutter = gutter(&r);
        let gutter_w = UnicodeWidthStr::width(gutter.as_str());
        let out_cell = format!("{:>RAIL_OUT_W$}", out_content(&r));
        let took_cell = format!("{:>RAIL_TOOK_W$}", took_content(&r, stamp()));
        let rail_w = rail_width(&out_cell, &took_cell);
        // The *old* budget: what a label had to reach to butt the rail before this fix.
        let old_budget = pane_w - gutter_w - rail_w;
        for extra in [0usize, 6] {
            r.label = "R".repeat(old_budget + extra);
            let line = rail_line(&gutter, &r.label, &r, false, pane_w, stamp());
            assert_eq!(
                UnicodeWidthStr::width(line.as_str()),
                pane_w,
                "still right-flushed to the fixed rail column: {line:?}"
            );
            let ell = line.find('…').expect("label truncated to an `…`");
            let after = &line[ell + '…'.len_utf8()..];
            let spaces = after.chars().take_while(|c| *c == ' ').count();
            assert!(
                spaces >= RAIL_GAP,
                "≥{RAIL_GAP} spaces between the `…` and the rail (extra={extra}): {line:?}"
            );
            assert!(
                !line.contains("…1393 ln"),
                "never butts the rail (extra={extra}): {line:?}"
            );
            assert!(
                line.contains("1393 ln"),
                "the OUT cell still renders: {line:?}"
            );
        }
    }

    // --- The OUT / TOOK / ST metadata rail (ADR-0068) ---

    /// A bare `TreeRow` of `kind`/`status` at depth 0, no rail facts — the pure rail
    /// helpers read only `kind`/`status`/`cost`/`out`/`elapsed_ms`/`at`, so a test tweaks
    /// exactly the field it exercises.
    fn row(kind: NodeKind, status: NodeStatus) -> TreeRow {
        TreeRow {
            id: 1,
            guides: Vec::new(),
            connector: Connector::None,
            chevron: None,
            kind,
            label: String::new(),
            cost: None,
            out: None,
            elapsed_ms: 0,
            at: stamp(),
            out_cell: String::new(),
            took_cell: String::new(),
            status,
            recovered: false,
            selected: false,
        }
    }

    /// `stamp()` plus `secs` seconds — a civil "now" for the ticking-TOOK tests.
    fn plus_secs(secs: u32) -> StampTime {
        let s = stamp();
        StampTime {
            second: s.second + (secs % 60) as u8,
            minute: s.minute + (secs / 60) as u8,
            ..s
        }
    }

    #[test]
    fn out_cell_reads_cost_size_or_diff_by_kind() {
        // One assertion per kind — cost on Workflow/Agent, `N ln` on Cmd/Tool, `+N −N`
        // on an Fs edit. Where the closed value is unknown or the kind has no size at all the
        // cell is blank; a silent Cmd is a real `0 ln`, never a dash.
        let mut wf = row(NodeKind::Workflow, NodeStatus::Ok);
        wf.cost = Some(0.73);
        assert_eq!(out_content(&wf), "$0.73");

        let mut agent = row(NodeKind::Agent, NodeStatus::Ok);
        agent.cost = Some(3.234);
        assert_eq!(out_content(&agent), "$3.23", "cost rounds to two decimals");

        let mut cmd = row(NodeKind::Cmd, NodeStatus::Ok);
        cmd.out = Some(OutSize::Lines(16));
        assert_eq!(out_content(&cmd), "16 ln");

        let mut fs = row(NodeKind::Fs, NodeStatus::Ok);
        fs.out = Some(OutSize::Diff {
            added: 1,
            removed: 1,
        });
        assert_eq!(
            out_content(&fs),
            "+1 −1",
            "a U+2212 minus, matching the mock"
        );

        // A kind with no rail size of its own is blank.
        assert_eq!(out_content(&row(NodeKind::Sandbox, NodeStatus::Ok)), "");
        // An unknown cost is blank; a genuine `Some(0.0)` would be `$0.00`.
        assert_eq!(out_content(&row(NodeKind::Agent, NodeStatus::Ok)), "");
        // A silent Cmd ran and printed nothing → a real `0 ln`.
        assert_eq!(out_content(&row(NodeKind::Cmd, NodeStatus::Ok)), "0 ln");
        // A non-edit Fs verb (no diff) has no OUT metric → blank.
        assert_eq!(out_content(&row(NodeKind::Fs, NodeStatus::Ok)), "");
    }

    #[test]
    fn no_rail_cell_ever_renders_a_dash() {
        // For every kind × status, neither rail cell renders a U+2500 `─`. The dash is
        // gone from the rail entirely — a cell is ongoing, a real value, or blank.
        let kinds = [
            NodeKind::Workflow,
            NodeKind::Agent,
            NodeKind::Cmd,
            NodeKind::Tool,
            NodeKind::Fs,
            NodeKind::Sandbox,
            NodeKind::Worktree,
            NodeKind::Guard,
            NodeKind::Parallel,
            NodeKind::Repeat,
            NodeKind::Sleep,
            NodeKind::Lifecycle,
        ];
        let statuses = [
            NodeStatus::Ok,
            NodeStatus::Failed,
            NodeStatus::Killed,
            NodeStatus::Skipped,
            NodeStatus::Running,
            NodeStatus::Unknown,
        ];
        for kind in kinds {
            for status in statuses {
                let mut r = row(kind, status);
                r.cost = Some(1.5);
                r.out = Some(OutSize::Lines(3));
                r.elapsed_ms = 1_500;
                assert!(
                    !out_content(&r).contains('─'),
                    "OUT dashed for {kind:?}/{status:?}"
                );
                assert!(
                    !took_content(&r, plus_secs(5)).contains('─'),
                    "TOOK dashed for {kind:?}/{status:?}"
                );
            }
        }
    }

    #[test]
    fn a_sleep_shows_its_real_duration() {
        // A closed Sleep's duration *is* the point of the node — it
        // reads its measured span, never the old `─`.
        let mut sleep = row(NodeKind::Sleep, NodeStatus::Ok);
        sleep.elapsed_ms = 5_000;
        assert_eq!(took_content(&sleep, stamp()), "5.0s");
        assert_ne!(took_content(&sleep, stamp()), "─");
    }

    #[test]
    fn a_closed_edit_shows_a_real_took() {
        // A closed Fs edit reads its real duration — a sub-second edit is `0.3s`, a
        // zero-span one is `0.0s` (incl. zero), never `─`.
        let mut edit = row(NodeKind::Fs, NodeStatus::Ok);
        edit.elapsed_ms = 300;
        assert_eq!(took_content(&edit, stamp()), "0.3s");
        assert_ne!(took_content(&edit, stamp()), "─");

        edit.elapsed_ms = 0;
        assert_eq!(took_content(&edit, stamp()), "0.0s");
    }

    #[test]
    fn an_out_less_kind_is_blank_not_a_dash_or_zero() {
        // A kind with no OUT metric of its own (a Sleep, a container) is blank — not a
        // dash, and not a misleading `0 ln` that would imply it emitted output.
        assert_eq!(out_content(&row(NodeKind::Sleep, NodeStatus::Ok)), "");
        assert_eq!(out_content(&row(NodeKind::Sandbox, NodeStatus::Ok)), "");
    }

    #[test]
    fn a_skipped_node_is_blank_not_a_false_zero() {
        // A `⊘` guard branch never ran, so both cells are blank — the
        // status gate keeps it off the new `0 ln`/`format_took(0)` closed defaults.
        let skipped = row(NodeKind::Cmd, NodeStatus::Skipped);
        assert_eq!(out_content(&skipped), "");
        assert_eq!(took_content(&skipped, stamp()), "");
    }

    #[test]
    fn a_running_node_ticks_took_and_hides_out() {
        // A Running Cmd (no `out` yet) shows an empty OUT and a *ticking* TOOK driven
        // by `now − at`, and never a fabricated line count.
        let running = row(NodeKind::Cmd, NodeStatus::Running);
        assert_eq!(out_content(&running), "", "a running node has no OUT yet");
        assert_eq!(took_content(&running, plus_secs(5)), "5.0s");
        assert_eq!(
            took_content(&running, plus_secs(65)),
            "1m 5s",
            "the ticking TOOK is elapsed-driven, not a frozen value"
        );
        // No fabricated `ln` leaks into the OUT while running.
        assert!(!out_content(&running).contains("ln"));
    }

    #[test]
    fn an_unknown_node_is_blank_not_a_false_zero() {
        // A loss-abandoned `Unknown` node never closed, so it is blank — distinct from a
        // closed-zero cell (`0 ln`/`0.0s`), and no longer the old `─`.
        let unknown = row(NodeKind::Cmd, NodeStatus::Unknown);
        assert_eq!(out_content(&unknown), "");
        assert_eq!(took_content(&unknown, stamp()), "");
        assert_ne!(out_content(&unknown), "0 ln");
        assert_ne!(took_content(&unknown, stamp()), "0.0s");
    }

    #[test]
    fn a_closed_node_shows_its_measured_took() {
        // A closed Cmd shows its engine-measured span (never the ticking `now − at`).
        let mut cmd = row(NodeKind::Cmd, NodeStatus::Ok);
        cmd.elapsed_ms = 47_200;
        assert_eq!(took_content(&cmd, plus_secs(9999)), "47.2s");
    }

    #[test]
    fn format_took_switches_shape_at_a_minute_and_an_hour() {
        // Under a minute → one decimal; under an hour → the shared `Xm Ys` composite (space, no
        // pad, dropped trailing zero); an hour or more → `Xh Ym` — the three tiers.
        assert_eq!(format_took(Duration::from_millis(0)), "0.0s");
        assert_eq!(format_took(Duration::from_millis(47_200)), "47.2s");
        assert_eq!(format_took(Duration::from_secs(124)), "2m 4s");
        assert_eq!(format_took(Duration::from_secs(742)), "12m 22s");
        assert_eq!(
            format_took(Duration::from_secs(600)),
            "10m",
            "whole minute drops the 0s"
        );
        assert_eq!(
            format_took(Duration::from_secs(3_600)),
            "1h",
            "whole hour drops the 0m"
        );
        assert_eq!(format_took(Duration::from_secs(3_900)), "1h 5m");
    }

    #[test]
    fn format_took_and_format_elapsed_agree_on_the_composite_form() {
        // The TOOK column and the `Last Activity` cell route their ≥ 60s tiers
        // through the one shared `format_two_units` renderer, so for any duration in
        // `[60s, 24h)` — where both pick the same two units — they are byte-identical. Covers
        // whole-minute/hour (drop-zero), m+s, h+m, and the ≥ 10-minute 7-char case.
        for secs in [
            60, 61, 120, 600, 742, 1_000, 3_600, 3_661, 5_000, 40_000, 86_399,
        ] {
            let d = Duration::from_secs(secs);
            assert_eq!(
                format_took(d),
                crate::layout::format_elapsed(d),
                "TOOK and Last Activity must agree at {secs}s"
            );
        }
    }

    #[test]
    fn civil_delta_saturates_and_crosses_a_day_boundary() {
        // The delta is exact within a day and saturates to 0 when `now` precedes `at` (a
        // remote clock skew) rather than showing a negative TOOK.
        assert_eq!(civil_delta_ms(plus_secs(5), stamp()), 5_000);
        assert_eq!(civil_delta_ms(stamp(), plus_secs(5)), 0, "never negative");
        // Cross midnight: 2026-07-14 09:30:15.250 → 2026-07-15 09:30:15.250 is exactly a day.
        let next_day = StampTime { day: 15, ..stamp() };
        assert_eq!(civil_delta_ms(next_day, stamp()), 86_400_000);
    }

    #[test]
    fn tree_columns_sheds_out_then_took_never_st() {
        // At three widths OUT sheds first, then TOOK; ST is never a column here (it is
        // always drawn). 80 → both, 54 → TOOK only, 34 → neither.
        assert_eq!(tree_columns(80), (true, true));
        assert_eq!(tree_columns(54), (false, true));
        assert_eq!(tree_columns(34), (false, false));
    }

    #[test]
    fn truncate_width_elides_and_never_wraps() {
        // A string wider than the budget elides with a single trailing `…`
        // and fits the budget; a string that fits is returned verbatim; the result never
        // contains a newline (one node, one row — the deliberate opposite of the log view).
        let s = "cargo update --workspace";
        let out = truncate_width(s, 10);
        assert!(out.ends_with('…'), "elided with an ellipsis: {out:?}");
        assert!(
            UnicodeWidthStr::width(out.as_str()) <= 10,
            "fits the budget"
        );
        assert!(!out.contains('\n'), "never wraps");
        assert_eq!(truncate_width(s, 100), s, "a fitting label is verbatim");
        // Budget floors to 1: the ellipsis alone.
        assert_eq!(truncate_width(s, 0), "…");
    }

    // --- The service-view activity-peek rail (ADR-0068/ADR-0070) ---

    /// A bare `PeekLine` of `kind`/`status` with no rail facts — a test tweaks exactly the
    /// field it exercises (the peek's twin of the tree's [`row`] helper).
    fn peek_line(kind: NodeKind, status: NodeStatus) -> PeekLine {
        PeekLine {
            label: String::new(),
            kind,
            status,
            cost: None,
            out: None,
            elapsed_ms: 0,
            at: stamp(),
            guides: Vec::new(),
            connector: Connector::None,
        }
    }

    #[test]
    fn peek_row_line_at_a_wide_width_joins_the_shared_tree_cells() {
        // AC "rail drawn from the tree's shared helpers, not a parallel impl": at a comfortable
        // full width the finished peek line is right-flushed and its rail segment is the tree's
        // fixed-width OUT/TOOK/ST cells joined by the rail gap, so the two surfaces cannot drift.
        let mut line = peek_line(NodeKind::Cmd, NodeStatus::Ok);
        line.out = Some(OutSize::Lines(16));
        line.elapsed_ms = 1_200;
        let out = format!("{:>RAIL_OUT_W$}", out_content(&line));
        let took = format!("{:>RAIL_TOOK_W$}", took_content(&line, stamp()));
        let gap = " ".repeat(RAIL_GAP);
        let expected_rail = format!("{out}{gap}{took}{gap}{}", status_glyph(line.status, false));
        let pane_w = 80;
        let out_line = peek_row_line(&line, Some(stamp()), pane_w, "▏ ");
        assert!(
            out_line.ends_with(&expected_rail),
            "the rail segment is the shared fixed-width cells joined by the gap: {out_line:?}"
        );
        assert_eq!(
            UnicodeWidthStr::width(out_line.as_str()),
            pane_w,
            "the line spans the full pane width (right-flushed)"
        );
        assert!(
            out_line.contains("16 ln") && out_line.contains("1.2s"),
            "result + duration + output all show: {out_line:?}"
        );
    }

    #[test]
    fn peek_row_line_sheds_out_then_took_but_never_st() {
        // AC "OUT shed first, then TOOK, never ST" — now the tree's own shed via `tree_columns`
        // (no parallel peek shed). As the pane narrows OUT drops (below 64), then TOOK (below
        // 44), but the result glyph always remains as the rightmost cell.
        let mut line = peek_line(NodeKind::Cmd, NodeStatus::Ok);
        line.out = Some(OutSize::Lines(16));
        line.elapsed_ms = 1_200;
        let wide = peek_row_line(&line, Some(stamp()), 80, "▏ ");
        assert!(
            wide.contains("16 ln") && wide.contains("1.2s") && wide.ends_with("✓\u{fe0e}"),
            "wide: all three cells: {wide:?}"
        );
        let mid = peek_row_line(&line, Some(stamp()), 50, "▏ ");
        assert!(!mid.contains("16 ln"), "OUT sheds first: {mid:?}");
        assert!(
            mid.contains("1.2s") && mid.ends_with("✓\u{fe0e}"),
            "TOOK + ST remain: {mid:?}"
        );
        let tiny = peek_row_line(&line, Some(stamp()), 30, "▏ ");
        assert!(
            !tiny.contains("16 ln") && !tiny.contains("1.2s"),
            "OUT and TOOK both shed: {tiny:?}"
        );
        assert!(tiny.ends_with("✓\u{fe0e}"), "ST is never shed: {tiny:?}");
    }

    #[test]
    fn peek_row_line_falls_back_to_the_node_at_when_no_clock_stamped() {
        // Before the shell's first `draw_list` stamps a civil clock (`now: None`), a running
        // node's ticking TOOK anchors on its own `at`, reading ~0.0s — never a bogus span.
        let running = peek_line(NodeKind::Cmd, NodeStatus::Running);
        let line = peek_row_line(&running, None, 80, "▏ ");
        assert!(
            line.contains("0.0s"),
            "cold-start TOOK reads ~0.0s: {line:?}"
        );
    }

    #[test]
    fn peek_row_line_shares_the_tree_rail_line_layout() {
        // AC "column-aligned like the full run tree, not a parallel impl": a peek line and a
        // tree row with identical facts + gutter produce byte-identical layout, because both
        // route through the shared `rail_line` (the structural no-fork guarantee).
        let mut pl = peek_line(NodeKind::Cmd, NodeStatus::Ok);
        pl.label = "⚙ cargo test".into();
        pl.out = Some(OutSize::Lines(16));
        pl.elapsed_ms = 1_200;
        let mut tr = row(NodeKind::Cmd, NodeStatus::Ok);
        tr.label = "⚙ cargo test".into();
        tr.out = Some(OutSize::Lines(16));
        tr.elapsed_ms = 1_200;
        let g = "▏ ";
        assert_eq!(
            peek_row_line(&pl, Some(stamp()), 80, g),
            rail_line(g, &tr.label, &tr, false, 80, stamp()),
            "the peek reuses the shared rail_line layout, aligned with the tree"
        );
    }

    #[test]
    fn peek_line_from_node_carries_the_label_and_the_rail_facts() {
        // `from_node` composes the same `<glyph> <label> <detail>` the tree does, and its rail
        // facts flow through the shared helpers exactly as a tree row would render them.
        let mut tree = TraceTree::default();
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Tool,
                label: "Bash".into(),
                detail: "cargo test".into(),
            },
            at: stamp(),
        });
        tree.apply(TraceEvent::Closed {
            id: 1,
            status: EngineNodeStatus::Ok,
            elapsed_ms: 1_200,
            out: Some(OutSize::Lines(16)),
            cost: None,
            turns: None,
            tokens: None,
        });
        let pl = PeekLine::from_node(tree.get(1).unwrap());
        assert_eq!(
            pl.label,
            format!("{} Bash cargo test", kind_glyph(NodeKind::Tool))
        );
        assert_eq!(out_content(&pl), "16 ln");
        assert_eq!(took_content(&pl, stamp()), "1.2s");
        assert_eq!(status_glyph(pl.status, false), "✓\u{fe0e}");
        // A flat (no-depth) `from_node` carries no mini-tree facts — it renders at depth 0.
        assert_eq!(pl.guides, Vec::<Guide>::new());
        assert_eq!(pl.connector, Connector::None);
    }

    // --- The active-branch (hierarchy) peek selector (the card) ---

    /// The `(label, guides, connector)` shape of a peek line — the facts the shell nests it
    /// with, so a test reads the whole mini-tree row at once.
    fn peek_shape(pl: &PeekLine) -> (&str, Vec<Guide>, Connector) {
        (pl.label.as_str(), pl.guides.clone(), pl.connector)
    }

    /// The peek's bar-less indent columns, spelled by width — the shape
    /// [`active_branch_peek`] emits (a linear ancestor chain draws no continuation bar), which
    /// is uniformly `PEEK_INDENT_W` per level.
    fn pads(widths: &[usize]) -> Vec<Guide> {
        widths.iter().copied().map(Guide::pad).collect()
    }

    #[test]
    fn active_branch_peek_empty_tree_is_empty() {
        // AC "empty → placeholder": no nodes ⇒ no peek lines (the layout then draws `empty`).
        assert!(active_branch_peek(&TraceTree::default(), PEEK_LINES).is_empty());
    }

    #[test]
    fn active_branch_peek_nests_ancestors_and_leaves() {
        // AC "leaf under agent under wf renders indented, not flat": the peek is the ancestor
        // path (wf, agent) then the leaves, each carrying the two-cell indent columns that nest
        // it — never a flat depth-0 list, and never any box-drawing.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "wf foo"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Agent, "agent whatever"));
        tree.apply(opened_kind(3, Some(2), NodeKind::Cmd, "bash x"));
        tree.apply(opened_kind(4, Some(2), NodeKind::Cmd, "bash y"));
        tree.apply(opened_kind(5, Some(2), NodeKind::Fs, "edit z"));

        let peek = active_branch_peek(&tree, PEEK_LINES);
        let g = kind_glyph;
        assert_eq!(
            peek.iter().map(peek_shape).collect::<Vec<_>>(),
            vec![
                // Ancestors: the root sits flush, the agent one 2-cell column in.
                (
                    format!("{} wf foo", g(NodeKind::Workflow)).as_str(),
                    vec![],
                    Connector::None,
                ),
                (
                    format!("{} agent whatever", g(NodeKind::Agent)).as_str(),
                    pads(&[2]),
                    Connector::None,
                ),
                // Leaves under agent: one 2-cell column per ancestor (root + agent), no
                // connector — the kind glyph is what tells the rows apart.
                (
                    format!("{} bash x", g(NodeKind::Cmd)).as_str(),
                    pads(&[2, 2]),
                    Connector::None,
                ),
                (
                    format!("{} bash y", g(NodeKind::Cmd)).as_str(),
                    pads(&[2, 2]),
                    Connector::None,
                ),
                (
                    format!("{} edit z", g(NodeKind::Fs)).as_str(),
                    pads(&[2, 2]),
                    Connector::None,
                ),
            ]
        );
    }

    #[test]
    fn active_branch_peek_rolls_innermost_keeps_ancestors() {
        // AC "innermost ≤ 5, rolling to newest; ancestors always show": a container with >5
        // children shows the wf ancestor + exactly the newest 5 leaves; opening one more rolls
        // the window (new newest in, previous oldest-of-5 out).
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "wf"));
        for id in 2..=8 {
            tree.apply(opened(id, Some(1), &format!("leaf {id}")));
        }
        let labels =
            |peek: &[PeekLine]| -> Vec<String> { peek.iter().map(|p| p.label.clone()).collect() };
        let g = kind_glyph;
        let cmd = |n: u64| format!("{} leaf {n}", g(NodeKind::Cmd));

        let peek = active_branch_peek(&tree, PEEK_LINES);
        // Ancestor row + the newest 5 (ids 4..=8); ids 2,3 rolled off.
        assert_eq!(
            labels(&peek),
            vec![
                format!("{} wf", g(NodeKind::Workflow)),
                cmd(4),
                cmd(5),
                cmd(6),
                cmd(7),
                cmd(8),
            ]
        );
        assert_eq!(
            peek.len(),
            1 + PEEK_LINES,
            "ancestor is never counted against the 5"
        );

        // Open one more leaf: the window rolls — id 9 in, id 4 out; ancestor unchanged.
        tree.apply(opened(9, Some(1), "leaf 9"));
        let rolled = active_branch_peek(&tree, PEEK_LINES);
        assert_eq!(
            labels(&rolled),
            vec![
                format!("{} wf", g(NodeKind::Workflow)),
                cmd(5),
                cmd(6),
                cmd(7),
                cmd(8),
                cmd(9),
            ]
        );
    }

    #[test]
    fn active_branch_peek_shows_full_deep_ancestor_path() {
        // AC "deep run shows every ancestor, no `…` at any depth": a 6-deep container chain
        // renders whole (root, a2..a6) — one row per ancestor, each 2 cells in — then
        // the leaf, for `depth + PEEK_LINES` rows (here 6 + 1). No row is elided.
        let mut tree = TraceTree::default();
        // A 6-deep container chain 1→2→3→4→5→6, then a leaf 7 under 6.
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "root"));
        for id in 2..=6 {
            tree.apply(opened_kind(
                id,
                Some(id - 1),
                NodeKind::Agent,
                &format!("a{id}"),
            ));
        }
        tree.apply(opened(7, Some(6), "leaf"));

        let peek = active_branch_peek(&tree, PEEK_LINES);
        let g = kind_glyph;
        // Container of leaf 7 is node 6; the full path [1,2,3,4,5,6] renders — no `…` anywhere —
        // then leaf 7 at level 6. One 2-cell column per ancestor above the row, whatever those
        // ancestors' icons measure; the leaf carries all six.
        assert_eq!(
            peek.iter().map(peek_shape).collect::<Vec<_>>(),
            vec![
                (
                    format!("{} root", g(NodeKind::Workflow)).as_str(),
                    vec![],
                    Connector::None,
                ),
                (
                    format!("{} a2", g(NodeKind::Agent)).as_str(),
                    pads(&[2]),
                    Connector::None,
                ),
                (
                    format!("{} a3", g(NodeKind::Agent)).as_str(),
                    pads(&[2; 2]),
                    Connector::None,
                ),
                (
                    format!("{} a4", g(NodeKind::Agent)).as_str(),
                    pads(&[2; 3]),
                    Connector::None,
                ),
                (
                    format!("{} a5", g(NodeKind::Agent)).as_str(),
                    pads(&[2; 4]),
                    Connector::None,
                ),
                (
                    format!("{} a6", g(NodeKind::Agent)).as_str(),
                    pads(&[2; 5]),
                    Connector::None,
                ),
                (
                    format!("{} leaf", g(NodeKind::Cmd)).as_str(),
                    pads(&[2; 6]),
                    Connector::None,
                ),
            ]
        );
        assert_eq!(
            peek.len(),
            6 + 1,
            "full depth (6 ancestors) + the single leaf — no elision"
        );
    }

    #[test]
    fn active_branch_peek_flat_roots_degrade_to_the_newest_root() {
        // The degrade is scoped to [`TraceTree::latest_run_roots`]: with nothing nested anywhere,
        // only the newest root rolls, at depth 0 (no connector, no guides). The fixture is the
        // real flat shape — a three-step `run` block fired twice, whose every top-level step is a
        // root of its own (ids 1..=3, then 4..=6) — so the two fires' steps interleave in `roots`
        // exactly as a re-fired service's do.
        //
        // The trade is recorded on `latest_run_roots` — the flat run loses its earlier steps
        // rather than risk showing another fire's.
        let mut tree = TraceTree::default();
        let steps = ["echo step-one", "сверка расписаний", "touch 夜間.marker"];
        for fire in 0..2u64 {
            for (i, label) in steps.iter().enumerate() {
                tree.apply(opened(fire * 3 + i as u64 + 1, None, label));
                tree.apply(closed(fire * 3 + i as u64 + 1, EngineNodeStatus::Ok));
            }
        }
        assert_eq!(tree.roots(), &[1, 2, 3, 4, 5, 6], "six top-level steps");
        assert_eq!(
            active_branch_peek(&tree, PEEK_LINES)
                .iter()
                .map(peek_shape)
                .collect::<Vec<_>>(),
            vec![(
                format!("{} touch 夜間.marker", kind_glyph(NodeKind::Cmd)).as_str(),
                vec![],
                Connector::None,
            )],
            "only the newest root, at depth 0 — never a row per remembered fire"
        );
    }

    #[test]
    fn active_branch_peek_childless_newest_root_shows_the_latest_content_fire() {
        // A restarted service retains several fires and has
        // just opened a bare sandbox container with nothing in it yet. The peek must show the
        // latest fire that *has* content — ancestors nested, tool leaves rolling — not one bare
        // row per remembered fire.
        let mut tree = two_finished_fires();
        tree.apply(opened_kind(21, None, NodeKind::Sandbox, "noodles::sandbox"));

        assert_eq!(
            tree.peek_container(),
            Some(13),
            "the **second** fire's agent (13), not the first's (3) — the fires must not mix"
        );
        let (single, _) = selfdev_commit_tree(false);
        assert_eq!(
            peek_block(&active_branch_peek(&tree, PEEK_LINES)),
            peek_block(&active_branch_peek(&single, PEEK_LINES)),
            "history present or not, the peek renders exactly one fire's branch"
        );
        assert!(
            active_branch_peek(&tree, PEEK_LINES)
                .iter()
                .all(|pl| !pl.label.contains("sandbox")),
            "the empty fresh root has nothing to show and does not take the screen"
        );
    }

    #[test]
    fn active_branch_peek_idle_closed_last_fire_shows_its_tail() {
        // An idle service whose last fire is fully closed shows that fire's tail — the
        // agent and its tool leaves — not a list of one container per fire.
        let tree = two_finished_fires();
        assert_eq!(
            tree.peek_container(),
            Some(13),
            "the newest fire's agent anchors the branch"
        );
        let (single, _) = selfdev_commit_tree(false);
        assert_eq!(
            peek_block(&active_branch_peek(&tree, PEEK_LINES)),
            peek_block(&active_branch_peek(&single, PEEK_LINES)),
            "the closed fire's tail, identical to that fire peeked alone"
        );
    }

    #[test]
    fn active_branch_peek_after_a_generation_wipe_shows_the_live_branch() {
        // The re-mint case, and the one an id *collision* cannot see: the tree already holds the
        // tail of an older daemon generation (two finished fires based at 100 and 110, ids
        // 101..120 — a long-lived generation's *high* ids) when the daemon restarts and the fresh
        // fire opens at id 1. Nothing collides, so before `TraceTree::open`'s generation guard no
        // reset fired at all here: `peek_container` anchored on the old generation's agent (113,
        // the greatest id with children) and the screen showed yesterday's run while today's fire
        // streamed. The guard wipes on the regressed root, so the peek renders the **live**
        // branch — identical to that fire peeked with no history at all.
        let mut tree = TraceTree::default();
        selfdev_commit_fire(&mut tree, 100, false);
        selfdev_commit_fire(&mut tree, 110, false);
        assert_eq!(
            tree.peek_container(),
            Some(113),
            "the old generation's agent anchors the peek while it is all the tree has"
        );

        selfdev_commit_fire(&mut tree, 0, true);
        assert_eq!(
            tree.roots(),
            &[1],
            "the regressed root wiped the old generation — one live run remains"
        );
        assert_eq!(
            tree.peek_container(),
            Some(3),
            "the live fire's own agent, not the older generation's higher id"
        );
        let (live_alone, _) = selfdev_commit_tree(true);
        assert_eq!(
            peek_block(&active_branch_peek(&tree, PEEK_LINES)),
            peek_block(&active_branch_peek(&live_alone, PEEK_LINES)),
            "the ancestor chain and rolling leaves, not a degraded single row"
        );
    }

    #[test]
    fn active_branch_peek_live_fire_after_prior_fires_is_unchanged() {
        // The common path — a live fire, agent open, tools streaming — is byte-identical
        // with two fires of history retained behind it. The fix must not touch the growing edge.
        let mut tree = two_finished_fires();
        selfdev_commit_fire(&mut tree, 20, true);
        let (live_alone, _) = selfdev_commit_tree(true);
        assert_eq!(
            peek_block(&active_branch_peek(&tree, PEEK_LINES)),
            peek_block(&active_branch_peek(&live_alone, PEEK_LINES)),
            "a mid-fire peek reads the same with or without retained history"
        );
        assert_eq!(
            tree.peek_container(),
            Some(23),
            "the live fire's own agent, not a retained one"
        );
    }

    /// Fold one realistic selfdev **fire** into `tree`, using ids `base + 1 ..= base + 10`:
    /// `wf task → wf commit → { agent(builder) → six tool leaves, then a trailing childless
    /// guard sibling of the agent }`. Returns the agent's six tool-leaf labels
    /// (glyph-prefixed) in open order.
    ///
    /// `base` exists so a tree can hold several fires: ids are per-service monotonic and
    /// [`TraceTree::open`] wipes the tree when a re-opened id looks different, so each fire must
    /// sit in its own id range. Fires are then told apart by **id**
    /// ([`TraceTree::peek_container`]), not by relabelled fixtures.
    fn selfdev_commit_fire(tree: &mut TraceTree, base: u64, live: bool) -> Vec<String> {
        let g = kind_glyph;
        let tools = [
            ("Bash", "cat …/00-conventions.md"),
            ("Read", "…/crates/tui/src/layout.rs"),
            ("Edit", "…/crates/tui/src/model.rs"),
            ("Bash", "cargo test -p tui"),
            ("Read", "…/crates/tui/src/treeview.rs"),
            ("Edit", "…/crates/tui/src/tracetree.rs"),
        ];
        tree.apply(opened_kind(
            base + 1,
            None,
            NodeKind::Workflow,
            "wf selfdev_task",
        ));
        tree.apply(opened_kind(
            base + 2,
            Some(base + 1),
            NodeKind::Workflow,
            "wf selfdev_commit",
        ));
        tree.apply(opened_kind(
            base + 3,
            Some(base + 2),
            NodeKind::Agent,
            "selfdev_builder prompt_file=docs/agents/40-commit.md",
        ));
        let mut leaf_labels = Vec::new();
        for (i, (tool, arg)) in tools.iter().enumerate() {
            let id = base + 4 + i as u64;
            let label = format!("{tool} {arg}");
            tree.apply(opened(id, Some(base + 3), &label));
            leaf_labels.push(format!("{} {label}", g(NodeKind::Cmd)));
        }
        if live {
            // Growing edge: the tools stay open (the last one is the streaming call), no guard.
            return leaf_labels;
        }
        // Finished: close the tools + the agent, then the trailing guard opens and closes last.
        for id in base + 4..=base + 9 {
            tree.apply(closed(id, EngineNodeStatus::Ok));
        }
        tree.apply(closed(base + 3, EngineNodeStatus::Ok));
        tree.apply(opened_kind(
            base + 10,
            Some(base + 2),
            NodeKind::Guard,
            "test -f $AFKD_SCRATCH_DIR/commit.blocked",
        ));
        tree.apply(closed(base + 10, EngineNodeStatus::Ok));
        tree.apply(closed(base + 2, EngineNodeStatus::Ok));
        tree.apply(closed(base + 1, EngineNodeStatus::Ok));
        leaf_labels
    }

    /// A single-fire [`selfdev_commit_fire`] tree, based at id 0 — the one-run shape.
    fn selfdev_commit_tree(live: bool) -> (TraceTree, Vec<String>) {
        let mut tree = TraceTree::default();
        let leaves = selfdev_commit_fire(&mut tree, 0, live);
        (tree, leaves)
    }

    /// Two finished selfdev fires (ids 1..=10 and 11..=20) — the retained cross-fire history a
    /// restarted service accumulates, whose second fire's agent (id 13) is the peek's answer.
    fn two_finished_fires() -> TraceTree {
        let mut tree = TraceTree::default();
        selfdev_commit_fire(&mut tree, 0, false);
        selfdev_commit_fire(&mut tree, 10, false);
        tree
    }

    #[test]
    fn active_branch_peek_finished_run_descends_into_agent() {
        // A finished multi-phase run whose deepest phase is an agent shows the agent with
        // its newest ≤5 tool leaves indented under it — *not* the agent sitting beside the
        // trailing guard. The old anchor (newest-opened = the guard) rolled `[agent, guard]`
        // one level too shallow; the new anchor descends to the agent as container.
        let (tree, leaves) = selfdev_commit_tree(false);
        let peek = active_branch_peek(&tree, PEEK_LINES);
        let labels: Vec<String> = peek.iter().map(|p| p.label.clone()).collect();
        let g = kind_glyph;

        // Ancestor path [wf task, wf commit, agent] then the agent's newest 5 tools (drop the
        // oldest of 6); the guard is absent entirely.
        assert_eq!(
            labels,
            vec![
                format!("{} wf selfdev_task", g(NodeKind::Workflow)),
                format!("{} wf selfdev_commit", g(NodeKind::Workflow)),
                format!(
                    "{} selfdev_builder prompt_file=docs/agents/40-commit.md",
                    g(NodeKind::Agent)
                ),
                leaves[1].clone(),
                leaves[2].clone(),
                leaves[3].clone(),
                leaves[4].clone(),
                leaves[5].clone(),
            ]
        );
        assert!(
            !labels.iter().any(|l| l.contains("commit.blocked")),
            "the trailing guard must not appear — the peek descends past it into the agent"
        );
        // The leaf rows nest under the agent: one 2-cell column per ancestor (wf, wf, agent),
        // and no connector on any of them.
        for row in &peek[3..] {
            assert_eq!(row.guides, pads(&[2; 3]), "leaves sit three levels deep");
            assert_eq!(row.connector, Connector::None);
        }
    }

    #[test]
    fn active_branch_peek_live_and_finished_agree_on_agent_leaves() {
        // The same fixture, peeked live (agent open, tools streaming)
        // and after it finishes (tools+agent closed, trailing guard opened+closed), must surface
        // the *same* agent-tool leaf window — proving the finished run reads like its live self
        // and the growing edge did not regress. One shared fixture, not two hand-written strings.
        let (live_tree, _) = selfdev_commit_tree(true);
        let (finished_tree, _) = selfdev_commit_tree(false);

        let shapes = |t: &TraceTree| -> Vec<(String, Vec<Guide>, Connector)> {
            active_branch_peek(t, PEEK_LINES)
                .iter()
                .map(|p| {
                    let (l, g, c) = peek_shape(p);
                    (l.to_string(), g, c)
                })
                .collect()
        };
        assert_eq!(
            shapes(&live_tree),
            shapes(&finished_tree),
            "live and finished peeks read the same agent + rolling tool leaves"
        );
    }

    #[test]
    fn active_branch_peek_finished_bare_guard_shows_container_children() {
        // A completed run whose deepest container legitimately has no tool children (a wf
        // whose last phase is a bare guard) still shows that container's children — no worse
        // than today. wf(1) → guard(2), closed. Container = wf; rolling = [guard].
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "wf selfdev_task"));
        tree.apply(opened_kind(
            2,
            Some(1),
            NodeKind::Guard,
            "test -f $AFKD_SCRATCH_DIR/task.blocked",
        ));
        tree.apply(closed(2, EngineNodeStatus::Ok));
        tree.apply(closed(1, EngineNodeStatus::Ok));

        let peek = active_branch_peek(&tree, PEEK_LINES);
        assert_eq!(
            peek.iter().map(peek_shape).collect::<Vec<_>>(),
            vec![
                (
                    format!("{} wf selfdev_task", kind_glyph(NodeKind::Workflow)).as_str(),
                    vec![],
                    Connector::None,
                ),
                (
                    format!(
                        "{} test -f $AFKD_SCRATCH_DIR/task.blocked",
                        kind_glyph(NodeKind::Guard)
                    )
                    .as_str(),
                    // One level under the 🚀 root: two cells in, no connector.
                    pads(&[2]),
                    Connector::None,
                ),
            ]
        );
    }

    /// The peek rendered the way the shell draws it — the service `▏ ` body bar, the shared
    /// [`connector_prefix`], then the row's own `{icon} {label}` — one block, so an
    /// off-by-one at *any* depth shows up as a diff of the whole shape.
    fn peek_block(peek: &[PeekLine]) -> String {
        peek.iter()
            .map(|pl| {
                format!(
                    "{TREE_BODY_BAR}{}{}",
                    connector_prefix(&pl.guides, pl.connector),
                    pl.label
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The peek's indent rule, asserted over consecutive rendered rows of a *linear* ancestor
    /// chain: each row's icon starts exactly [`PEEK_INDENT_W`] cells right of the row above it.
    /// States the rule rather than transcribing columns, so it holds at every depth — and, over
    /// chains of differing glyph width, pins that the step is *not* icon-aware any more.
    fn assert_icons_step_two_per_level(lines: &[&str], icons: &[&str]) {
        for (i, pair) in lines.windows(2).enumerate() {
            assert_eq!(
                icon_col(pair[1], icons[i + 1]) - icon_col(pair[0], icons[i]),
                PEEK_INDENT_W,
                "row {} must sit one indent right of the row above it:\n{}\n{}",
                i + 1,
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn peek_indents_two_cells_per_level_regardless_of_icon_width() {
        // The peek indents `PEEK_INDENT_W` per level and draws no box-drawing at all.
        // Three chains whose icons measure differently — all-width-2 🔒 → 🚀 → 🚀 → ⚙, mixed
        // 🔒 → ⊘ → 🚀 → 🔧, and a width-1 ⊘ root (which the old icon-aware columns collapsed to
        // a zero-width slot) — must step by the *same* number of columns. That is what proves
        // the indent no longer widens by its ancestor's glyph. (What the reclaimed cells buy the
        // label is measured in `peek_rail_st_holds_one_column_across_mixed_icon_widths`.)
        let chain = |steps: &[(NodeKind, &str)]| -> Vec<PeekLine> {
            let mut tree = TraceTree::default();
            for (i, (kind, label)) in steps.iter().enumerate() {
                let id = i as u64 + 1;
                tree.apply(opened_kind(id, (id > 1).then_some(id - 1), *kind, label));
            }
            active_branch_peek(&tree, PEEK_LINES)
        };
        let icons = |steps: &[(NodeKind, &str)]| -> Vec<&'static str> {
            steps.iter().map(|(k, _)| kind_glyph(*k)).collect()
        };

        let wide = [
            (NodeKind::Sandbox, "selfdev_sandbox"),
            (NodeKind::Workflow, "selfdev_task"),
            (NodeKind::Workflow, "selfdev_commit"),
            (NodeKind::Cmd, "git commit"),
        ];
        let mixed = [
            (NodeKind::Sandbox, "selfdev_sandbox"),
            (NodeKind::Guard, "test -d .git"),
            (NodeKind::Workflow, "selfdev_task"),
            (NodeKind::Tool, "Bash cargo test"),
        ];
        let narrow = [
            (NodeKind::Guard, "test -d .git"),
            (NodeKind::Workflow, "selfdev_task"),
            (NodeKind::Cmd, "cargo test"),
        ];

        assert_eq!(
            peek_block(&chain(&wide)),
            "▏ 🔒 selfdev_sandbox\n\
             ▏   🚀 selfdev_task\n\
             ▏     🚀 selfdev_commit\n\
             ▏       ⚙\u{fe0e} git commit",
            "a width-2 chain steps two cells a level"
        );
        assert_eq!(
            peek_block(&chain(&mixed)),
            "▏ 🔒 selfdev_sandbox\n\
             ▏   ⊘\u{fe0e} test -d .git\n\
             ▏     🚀 selfdev_task\n\
             ▏       🔧 Bash cargo test",
            "mixed icon widths step exactly as the width-2 chain does"
        );
        assert_eq!(
            peek_block(&chain(&narrow)),
            "▏ ⊘\u{fe0e} test -d .git\n\
             ▏   🚀 selfdev_task\n\
             ▏     ⚙\u{fe0e} cargo test",
            "a width-1 root indents its children like any other"
        );

        for steps in [&wide[..], &mixed[..], &narrow[..]] {
            let block = peek_block(&chain(steps));
            assert!(
                !block.contains(['├', '└', '─', '│']),
                "no box-drawing survives anywhere in the peek:\n{block}"
            );
            let lines: Vec<&str> = block.lines().collect();
            assert_icons_step_two_per_level(&lines, &icons(steps));
        }
    }

    #[test]
    fn peek_guides_carry_one_column_per_ancestor_including_the_root() {
        // The invariant the `PeekLine::guides` doc now states — `guides.len() == depth`,
        // the root included (the run tree's `depth - 1` does *not* hold here). Locked over the
        // deep 6-ancestor fixture so the doc and the builder cannot drift.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "root"));
        for id in 2..=6 {
            tree.apply(opened_kind(
                id,
                Some(id - 1),
                NodeKind::Agent,
                &format!("a{id}"),
            ));
        }
        tree.apply(opened(7, Some(6), "leaf"));

        let peek = active_branch_peek(&tree, PEEK_LINES);
        for (depth, pl) in peek.iter().enumerate() {
            assert_eq!(
                pl.guides.len(),
                depth,
                "row at depth {depth} carries one column per ancestor, root included: {pl:?}"
            );
        }
        // The leaf sits at the container's depth, not one past it.
        assert_eq!(peek.last().unwrap().guides.len(), 6);
    }

    #[test]
    fn peek_rail_st_holds_one_column_across_mixed_icon_widths() {
        // The OUT/TOOK/ST rail is right-flushed, so the
        // gutter's width is spent out of the *label*, never out of `ST`'s column. Mixed icon
        // widths + a long unicode label at the deepest row is the shape that would break it —
        // and the shape that shows the flat indent handing those cells back.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Sandbox, "selfdev_sandbox"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Workflow, "selfdev_task"));
        tree.apply(opened_kind(3, Some(2), NodeKind::Agent, "selfdev_builder"));
        tree.apply(opened_kind(
            4,
            Some(3),
            NodeKind::Tool,
            "Bash grep -R 'активная ветвь 🌿' crates | sort -u | head -40",
        ));
        tree.apply(closed(4, EngineNodeStatus::Ok));

        let pane_w = 80;
        let lines: Vec<String> = active_branch_peek(&tree, PEEK_LINES)
            .iter()
            .map(|pl| {
                let gutter = format!(
                    "{TREE_BODY_BAR}{}",
                    connector_prefix(&pl.guides, pl.connector)
                );
                peek_row_line(pl, Some(stamp()), pane_w, &gutter)
            })
            .collect();
        assert_eq!(lines.len(), 4, "three ancestors then the tool leaf");
        for line in &lines {
            assert_eq!(
                UnicodeWidthStr::width(line.as_str()),
                pane_w,
                "every peek row fills the pane exactly, so ST lands on the last column: {line:?}"
            );
        }
        // The deepest row's label shed to `…` rather than pushing the rail off its column.
        assert!(
            lines[3].contains('…'),
            "the long deep label elides: {:?}",
            lines[3]
        );
        assert!(
            lines[3].contains("активная"),
            "unicode survives the elision: {:?}",
            lines[3]
        );

        // The reclaimed cells land in the label. Render the *same* deepest row through the
        // gutter the old icon-aware mini-tree drew (the 🔒 root's 1-cell icon pad, then a
        // connector width plus each width-2 ancestor's advance, then its own `└─`) — 6 cells
        // wider than the flat indent — and the very same `rail_line` shows strictly less of the
        // command, with `ST` on the identical column either way.
        let deepest = &active_branch_peek(&tree, PEEK_LINES)[3];
        let flat_gutter = format!(
            "{TREE_BODY_BAR}{}",
            connector_prefix(&deepest.guides, deepest.connector)
        );
        let boxed_gutter = format!(
            "{TREE_BODY_BAR}{}",
            connector_prefix(&pads(&[1, 4, 4]), Connector::Last)
        );
        assert_eq!(
            UnicodeWidthStr::width(boxed_gutter.as_str())
                - UnicodeWidthStr::width(flat_gutter.as_str()),
            3 * PEEK_INDENT_W,
            "the flat indent is six cells narrower at depth 3"
        );
        let boxed = peek_row_line(deepest, Some(stamp()), pane_w, &boxed_gutter);
        // The label is what sits between the gutter and the `…` the budget elides at.
        let label_w = |line: &str, gutter: &str| -> usize {
            let rest = line
                .strip_prefix(gutter)
                .expect("the row leads with its gutter");
            let cut = rest.find('…').expect("the long label elides");
            UnicodeWidthStr::width(&rest[..cut])
        };
        assert!(
            label_w(&lines[3], &flat_gutter) > label_w(&boxed, &boxed_gutter),
            "the flat indent hands its cells to the label:\n{:?}\n{boxed:?}",
            lines[3]
        );
        assert_eq!(
            UnicodeWidthStr::width(boxed.as_str()),
            pane_w,
            "either gutter, ST still lands on the last column: {boxed:?}"
        );
    }

    #[test]
    fn a_times_loop_reads_the_cyclone_on_every_surface() {
        // `Repeat`'s icon is a bare width-2 emoji, so a `times` row must read `🌀 times 1/3` on all
        // three surfaces that share [`kind_glyph`] — the run tree's [`gutter`], the service-view
        // activity peek, and `afkd trace`'s [`render_offline`] dump — with the rail still flush
        // beside its width-2 (`🚀`/`🤖`) and text-forced width-1 (`⚙︎`) siblings.
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Workflow, "selfdev_task"));
        tree.apply(opened_kind(
            2,
            Some(1),
            NodeKind::Cmd,
            "cargo test --locked --workspace",
        ));
        tree.apply(closed(2, EngineNodeStatus::Ok));
        tree.apply(opened_kind(3, Some(1), NodeKind::Agent, "selfdev_builder"));
        tree.apply(opened_kind(4, Some(1), NodeKind::Repeat, "times 3"));
        // The real pass-start relabel the interpreter emits (`times {pass}/{times}`).
        tree.apply(TraceEvent::Relabeled {
            id: 4,
            label: "times 1/3".into(),
        });
        // Loop body: a long multi-line unicode label that must elide, then a short one that must
        // pad — the two ends of the width budget, both measured against the wide loop icon.
        tree.apply(opened_kind(
            5,
            Some(4),
            NodeKind::Cmd,
            "git commit -m 'фикс: пересборка 🌿 после отката'\n  --no-verify --allow-empty",
        ));
        tree.apply(closed(5, EngineNodeStatus::Ok));
        tree.apply(opened_kind(6, Some(4), NodeKind::Cmd, "cargo build"));

        let pane_w = 80;

        // 1. The live run tree row. `gutter` is the very string the shell's span assembler
        //    paints, so this is the live surface rather than a proxy for it.
        let rows = flatten(&tree, &none(), None);
        let loop_row = rows
            .iter()
            .find(|r| r.id == 4)
            .expect("the loop row renders");
        let tree_text = format!("{}{}", gutter(loop_row), loop_row.label);
        assert!(
            tree_text.ends_with("🌀 times 1/3"),
            "the tree row draws the cyclone then the relabelled pass: {tree_text:?}"
        );

        // 2. The list-view activity peek. `peek_container` anchors on the newest node *with*
        //    children — the still-open loop — so the loop row sits in the peek beside the `🚀`
        //    root, and its label is the *same* `{glyph} {node_line}` composition the tree row
        //    ends with: parity read off the shared helpers, not two hand-written strings.
        let peek = active_branch_peek(&tree, PEEK_LINES);
        let loop_peek = peek
            .iter()
            .find(|pl| pl.kind == NodeKind::Repeat)
            .expect("the peek shows the open loop container");
        assert_eq!(loop_peek.label, "🌀 times 1/3");
        assert!(
            tree_text.ends_with(&loop_peek.label),
            "tree and peek compose one icon+label string: {tree_text:?} vs {:?}",
            loop_peek.label
        );
        for pl in &peek {
            let gutter = format!(
                "{TREE_BODY_BAR}{}",
                connector_prefix(&pl.guides, pl.connector)
            );
            let line = peek_row_line(pl, Some(stamp()), pane_w, &gutter);
            assert_eq!(
                UnicodeWidthStr::width(line.as_str()),
                pane_w,
                "the wide loop icon spends its cell out of the label, not out of ST: {line:?}"
            );
        }

        let block = render_offline(&tree, pane_w, stamp());
        assert_eq!(
            block.len(),
            rows.len(),
            "one line per rendered row: {block:?}"
        );
        assert_eq!(
            block
                .iter()
                .filter(|l| l.contains(&loop_peek.label))
                .count(),
            1,
            "the offline dump prints the loop's `🌀 times 1/3` once: {block:?}"
        );

        // 4. The rail across mixed icon widths: every row of the block fills the pane exactly and
        //    ends on its own ST glyph, so the loop row's rail lands on the same column as its
        //    width-2 and text-forced siblings — whether its neighbour's label elided or padded.
        for kind in [NodeKind::Workflow, NodeKind::Cmd, NodeKind::Agent] {
            assert!(
                block.iter().any(|l| l.contains(kind_glyph(kind))),
                "the fixture keeps mixing {kind:?} in beside the loop: {block:?}"
            );
        }
        for (row, line) in rows.iter().zip(&block) {
            assert_eq!(
                UnicodeWidthStr::width(line.as_str()),
                pane_w,
                "row {} fills the pane exactly: {line:?}",
                row.id
            );
            assert!(
                line.ends_with(status_glyph(row.status, row.recovered)),
                "row {}'s ST is the rightmost content column: {line:?}",
                row.id
            );
        }
        assert!(
            block.iter().any(|l| l.contains('…')),
            "the long loop-body label elides rather than pushing the rail: {block:?}"
        );
    }

    #[test]
    fn run_view_gutters_stay_fixed_three_cell_columns() {
        // The Run view must render byte-identically. Recompose every gutter by the **old**
        // algorithm, spelled out here from the layout consts — a fixed `│  `/`   ` per guide
        // bit, then the connector, then the chevron, then the icon — over a mixed-icon-width
        // tree at depth ≥ 3 with both `Mid` and `Last` connectors. Goes red the instant
        // `flatten` picks up icon awareness or a root slot.
        use crate::layout::{
            TREE_CHEVRON_COLLAPSED, TREE_CHEVRON_EXPANDED, TREE_CONNECTOR_LAST, TREE_CONNECTOR_MID,
            TREE_GUIDE_BAR, TREE_GUIDE_BLANK,
        };
        let mut tree = TraceTree::default();
        tree.apply(opened_kind(1, None, NodeKind::Sandbox, "selfdev_sandbox"));
        tree.apply(opened_kind(2, Some(1), NodeKind::Workflow, "selfdev_task"));
        tree.apply(opened_kind(3, Some(2), NodeKind::Agent, "selfdev_builder"));
        tree.apply(opened_kind(4, Some(3), NodeKind::Cmd, "cargo test"));
        tree.apply(opened_kind(
            5,
            Some(2),
            NodeKind::Fs,
            "crates/tui/src/treeview.rs",
        ));
        tree.apply(opened_kind(6, Some(2), NodeKind::Guard, "test -d .git"));
        // Expand the agent (default-collapsed) so its child renders at depth 4.
        let mut overrides = BTreeMap::new();
        overrides.insert(3, false);

        let rows = flatten(&tree, &overrides, None);
        assert!(rows.len() >= 6, "the whole mixed tree renders: {rows:?}");
        for row in &rows {
            let mut want = String::new();
            for g in &row.guides {
                assert_eq!(
                    g.width, TREE_GUIDE_W,
                    "the run view emits only fixed columns: {row:?}"
                );
                want.push_str(if g.bar {
                    TREE_GUIDE_BAR
                } else {
                    TREE_GUIDE_BLANK
                });
            }
            want.push_str(match row.connector {
                Connector::Mid => TREE_CONNECTOR_MID,
                Connector::Last => TREE_CONNECTOR_LAST,
                Connector::None => "",
            });
            if let Some(collapsed) = row.chevron {
                want.push_str(if collapsed {
                    TREE_CHEVRON_COLLAPSED
                } else {
                    TREE_CHEVRON_EXPANDED
                });
                want.push(' ');
            }
            want.push_str(kind_glyph(row.kind));
            want.push(' ');
            assert_eq!(gutter(row), want, "run-view gutter unchanged: {row:?}");
        }
        // A root still contributes no column at all — the peek's root slot is peek-only.
        let root = rows.iter().find(|r| r.id == 1).unwrap();
        assert!(root.guides.is_empty(), "the run view has no root slot");
        assert_eq!(
            rows.iter().find(|r| r.id == 4).unwrap().guides.len(),
            2,
            "the run view keeps `depth - 1` columns"
        );

        // The same recomposition for a body row's gutter, which reads the same guides.
        let ring = ring_of(&[(Some(4), "running 3 tests")]);
        let mut expanded = no_bodies();
        expanded.insert(4);
        let bodies: Vec<BodyRow> = with_bodies(rows, &ring, &expanded)
            .into_iter()
            .filter_map(|r| match r {
                TreeVisibleRow::Body(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(bodies.len(), 1, "the expanded Cmd leaf shows its body");
        let mut want = String::new();
        for g in &bodies[0].guides {
            assert_eq!(g.width, TREE_GUIDE_W);
            want.push_str(if g.bar {
                TREE_GUIDE_BAR
            } else {
                TREE_GUIDE_BLANK
            });
        }
        want.push_str(TREE_BODY_BAR);
        assert_eq!(body_gutter(&bodies[0].guides), want);
    }

    #[test]
    fn gutter_reuses_connector_prefix() {
        // Card "reuse the tree's gutter/connector, not a second impl": the full run-tree gutter
        // begins with exactly the shared `connector_prefix` the peek draws — one box-drawing
        // implementation, locked over a nested row (guides + a `├─` connector).
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "root"));
        tree.apply(opened(2, Some(1), "a"));
        tree.apply(opened(3, Some(2), "a1"));
        tree.apply(opened(4, Some(2), "a2"));
        let rows = flatten(&tree, &none(), None);
        let a1 = rows.iter().find(|r| r.id == 3).unwrap();
        assert_eq!(a1.connector, Connector::Mid, "a1 has a sibling below");
        let prefix = connector_prefix(&a1.guides, a1.connector);
        assert!(!prefix.is_empty(), "a nested row has a non-empty prefix");
        assert!(
            gutter(a1).starts_with(&prefix),
            "the tree gutter is the shared connector_prefix then chevron/glyph"
        );
    }

    // --- Node-scoped log bodies under an expanded leaf (ADR-0068) ---

    use crate::logring::{LogEntry, LogRing};

    /// A `LogRing` seeded with `(node, text)` lines at the fixed stamp.
    fn ring_of(lines: &[(Option<u64>, &str)]) -> LogRing {
        let mut ring = LogRing::new(100);
        for &(node, text) in lines {
            ring.push(LogEntry {
                stamp: stamp(),
                text: text.into(),
                node,
            });
        }
        ring
    }

    #[test]
    fn with_bodies_interleaves_a_failed_leaf_body_and_elides_past_five() {
        // A root `Cmd` leaf that Failed auto-expands; its 7 tagged lines show as 5
        // `Line` rows + one `More(2)`, and a line tagged with another node never appears.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "tools/bcx"));
        tree.apply(closed(1, EngineNodeStatus::Failed));
        let node_rows = flatten(&tree, &none(), None);
        let mut log_lines: Vec<(Option<u64>, String)> =
            (0..7).map(|i| (Some(1u64), format!("out {i}"))).collect();
        log_lines.push((Some(2), "other node".into()));
        let borrowed: Vec<(Option<u64>, &str)> =
            log_lines.iter().map(|(n, t)| (*n, t.as_str())).collect();
        let ring = ring_of(&borrowed);

        let rows = with_bodies(node_rows, &ring, &no_bodies());
        // One node row + 5 lines + 1 elision = 7.
        assert_eq!(rows.len(), 7);
        assert!(matches!(rows[0], TreeVisibleRow::Node(_)));
        for (i, r) in rows[1..6].iter().enumerate() {
            match r {
                TreeVisibleRow::Body(b) => {
                    assert_eq!(b.node, 1);
                    assert_eq!(b.kind, BodyKind::Line(format!("out {i}")));
                }
                _ => panic!("expected a body row"),
            }
        }
        assert!(matches!(
            rows[6],
            TreeVisibleRow::Body(BodyRow {
                kind: BodyKind::More(2),
                ..
            })
        ));
    }

    #[test]
    fn with_bodies_shows_no_body_for_a_container_or_an_unexpanded_ok_leaf() {
        // A `Workflow` container never gets a body (it expands to children); an `Ok` leaf not
        // in the expanded set stays bodyless. Only the failed/expanded leaf disjunction shows.
        let mut tree = TraceTree::default();
        tree.apply(TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Workflow,
                label: "wf".into(),
                detail: String::new(),
            },
            at: stamp(),
        });
        tree.apply(opened(2, Some(1), "ok-leaf"));
        tree.apply(closed(2, EngineNodeStatus::Ok));
        let node_rows = flatten(&tree, &none(), None);
        let ring = ring_of(&[(Some(1), "wf line"), (Some(2), "leaf line")]);
        // Nothing expanded: no body rows at all.
        let rows = with_bodies(node_rows.clone(), &ring, &no_bodies());
        assert!(rows.iter().all(|r| matches!(r, TreeVisibleRow::Node(_))));
        // Expanding the Ok leaf reveals its body; the container still has none.
        let mut expanded = no_bodies();
        expanded.insert(2);
        let rows = with_bodies(node_rows, &ring, &expanded);
        let bodies: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                TreeVisibleRow::Body(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].node, 2);
    }

    #[test]
    fn body_gutter_bar_lands_past_the_leafs_guide_column() {
        // The body's `▏` bar sits at content depth — past the guide `│` column — never
        // reading as one thing (ADR-0068). A leaf with a sibling below (`Mid`) draws its own
        // `│` continuation, then the bar to its right.
        let g = body_gutter(&[Guide::fixed(true)]);
        assert!(g.contains('▏'), "the body bar is present: {g:?}");
        assert!(g.starts_with('│'), "the guide continuation leads: {g:?}");
        // The bar is strictly right of the guide column (not overlapping it).
        let bar_col = g.find('▏').unwrap();
        let bar_col = g[..bar_col].chars().count();
        assert!(bar_col >= 3, "bar sits past the 3-cell guide column: {g:?}");
    }

    #[test]
    fn a_two_hundred_char_label_still_flattens_to_one_row_per_node() {
        // Truncation never adds rows — flatten emits exactly one row per node however
        // long the labels are (the tree never wraps).
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, &"x".repeat(200)));
        tree.apply(opened(2, Some(1), &"y".repeat(200)));
        let rows = flatten(&tree, &none(), None);
        assert_eq!(
            rows.len(),
            2,
            "two nodes, two rows, regardless of label length"
        );
    }
}
