//! The pure run-tree view layout: a [`DashboardModel`] in the run view to a neutral
//! [`TreeView`] of collapsible [`TreeRow`]s, with the `OUT`/`TOOK`/`ST` metadata rail and a
//! cursor-anchored window. The civil `now` a running node's `TOOK` ticks against is passed
//! in as data. The flatten is one pre-order walk in which a collapsed node emits its own
//! row and skips its subtree; it rolls the worst hidden status up onto its row, so
//! collapsing never buries a failure.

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

/// The rail's cell widths: `{out:>7}  {took:>6}  {st:1}`, right-flushed so `ST` lands on one
/// screen column at every depth.
const RAIL_OUT_W: usize = 7;
const RAIL_TOOK_W: usize = 6;
const RAIL_ST_W: usize = 1;
/// The gap between adjacent rail cells, also kept between a truncated label's `…` and the
/// rail.
pub(crate) const RAIL_GAP: usize = 2;

/// The narrowest pane that shows the full rail. Below it `OUT` is shed first, then `TOOK`;
/// `ST` never.
const TREE_RAIL_SHOW_OUT: usize = 64;
/// The narrowest pane that still shows `TOOK`.
const TREE_RAIL_SHOW_TOOK: usize = 44;

/// The connector a row draws before its glyphs: `├─ ` for a non-last sibling, `└─ ` for
/// the last, none for a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connector {
    /// A non-last sibling (`├─ `).
    Mid,
    /// The last sibling of its parent (`└─ `).
    Last,
    /// A root row: no connector.
    None,
}

/// One ancestor guide column above a row: whether it draws a `│`, and its width. The run
/// tree's columns are [`Guide::fixed`], a connector's width, so a child's elbow descends
/// from its parent's chevron; the peek's are a uniform [`Guide::pad`]. A width-0 column
/// renders as nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guide {
    /// Whether this column draws a `│`: that ancestor has a sibling still below it.
    pub bar: bool,
    /// The column's display width in cells.
    pub width: usize,
}

impl Guide {
    /// The run tree's fixed [`TREE_GUIDE_W`]-cell column, the only one [`flatten`] emits.
    #[must_use]
    pub fn fixed(bar: bool) -> Self {
        Self {
            bar,
            width: TREE_GUIDE_W,
        }
    }

    /// A padding column of `width` cells with no bar, the peek's indent.
    #[must_use]
    pub fn pad(width: usize) -> Self {
        Self { bar: false, width }
    }
}

/// One flattened run-tree row. It carries only facts; the shell owns the glyphs and colour.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow {
    /// The node's id: the cursor key, never rendered.
    pub id: u64,
    /// One column per ancestor between the root's children and this node's parent, so a
    /// root has none.
    pub guides: Vec<Guide>,
    /// This node's own connector (`├─`/`└─`/none for a root).
    pub connector: Connector,
    /// `Some(collapsed)` when the node has children and draws a chevron (`⊞`/`⊟`); `None`
    /// for a leaf.
    pub chevron: Option<bool>,
    /// The node's step kind, which the shell maps to an icon.
    pub kind: NodeKind,
    /// The node's headline, plus its `detail` when it has one. [`tree_view`] rewrites it to
    /// the width-budgeted label the shell renders verbatim.
    pub label: String,
    /// The subtree's agent cost in USD, for the `OUT` cell on a workflow or agent row.
    pub cost: Option<f64>,
    /// The node's output size, for the `OUT` cell on a command, tool or fs row.
    pub out: Option<OutSize>,
    /// The engine-measured span in milliseconds, for a closed node's `TOOK`.
    pub elapsed_ms: u64,
    /// When the node opened, the anchor a running node's ticking `TOOK` measures from.
    pub at: StampTime,
    /// The rendered `OUT` cell, empty when shed; filled by [`tree_view`].
    pub out_cell: String,
    /// The rendered `TOOK` cell, empty when shed; filled by [`tree_view`].
    pub took_cell: String,
    /// The display status: a collapsed node shows the worst of its hidden subtree.
    pub status: NodeStatus,
    /// Whether this row is a recovered rollup: a collapsed node that succeeded over a
    /// subtree failure that was retried green, drawn `↻`.
    pub recovered: bool,
    /// Whether this row is under the cursor.
    pub selected: bool,
}

/// How many of a leaf's body lines show before the `… N more` elision; the full output
/// stays in the log view.
pub(crate) const BODY_ELIDE: usize = 5;

/// One row of a leaf's own output, indented beneath its node row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BodyRow {
    /// The leaf node this output belongs to, also the jump-to-log anchor.
    pub node: u64,
    /// The leaf's continuation guides plus its own level, so the body's `▏` bar lands at
    /// the leaf's content depth.
    pub guides: Vec<Guide>,
    pub kind: BodyKind,
}

/// A body row's content: an output line, or the `… N more` elision.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BodyKind {
    Line(String),
    /// `N` lines beyond the first [`BODY_ELIDE`] were elided.
    More(usize),
}

/// A visible run-tree row: a node, or one of a leaf's body rows. The one walk both the
/// scroll clamp and the renderer read, so the two counts cannot desync.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TreeVisibleRow {
    Node(TreeRow),
    /// One body row beneath a leaf.
    Body(BodyRow),
}

/// The neutral run-tree view: the visible window of rows and its scrollbar, rendered as the
/// run view's tree pane.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TreeView {
    /// The visible rows of the interleaved node-and-body walk.
    pub rows: Vec<TreeVisibleRow>,
    /// The scrollbar, or `None` when the tree fits. Under follow `top` is the frontier, so
    /// the thumb rides the growing edge.
    pub scrollbar: Option<Scrollbar>,
}

/// Interleaves each leaf's own output beneath its node row: a leaf shows a body when it
/// failed or was killed, or when `expanded` holds it, up to [`BODY_ELIDE`] lines then a
/// `… N more` row. An evicted node's lines are simply gone, never another node's.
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
        let guides = child_guides(&row.guides, row.connector);
        out.push(TreeVisibleRow::Node(row));
        if !shown {
            continue;
        }
        // The shared filter the scoped log pane folds too.
        let lines: Vec<&str> = log.node_entries(node).map(|e| e.text.as_str()).collect();
        for text in lines.iter().take(BODY_ELIDE) {
            out.push(TreeVisibleRow::Body(BodyRow {
                node,
                guides: guides.clone(),
                kind: BodyKind::Line((*text).to_owned()),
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

/// The guides a row's children and a leaf's body rows draw: the row's own, plus a column
/// for its level unless it is a root. One rule, so a body indents exactly where a child would.
fn child_guides(guides: &[Guide], connector: Connector) -> Vec<Guide> {
    let mut g = guides.to_vec();
    if !matches!(connector, Connector::None) {
        g.push(Guide::fixed(matches!(connector, Connector::Mid)));
    }
    g
}

/// The body row's gutter: the leaf's guides, then the `▏ ` bar, from the same consts the
/// shell renders, so the budgeted width and the drawn width cannot drift.
pub(crate) fn body_gutter(guides: &[Guide]) -> String {
    let mut s = String::new();
    push_guides(&mut s, guides);
    s.push_str(TREE_BODY_BAR);
    s
}

/// Draws the guide columns into `s`: the one place a [`Guide`] becomes cells, so the body
/// indent and the row indent cannot drift.
fn push_guides(s: &mut String, guides: &[Guide]) {
    for g in guides {
        if g.width == 0 {
            continue;
        }
        s.push(if g.bar { TREE_GUIDE_BAR_GLYPH } else { ' ' });
        s.extend(std::iter::repeat_n(' ', g.width - 1));
    }
}

/// The text of a `… N more` elision row.
pub(crate) fn more_text(n: usize) -> String {
    format!("… {n} more")
}

/// Whether a node kind lands collapsed: an agent's tool calls are detail you opt into,
/// while the skeleton of every other kind lands expanded. The user's overrides invert it.
pub(crate) fn collapse_default(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Agent)
}

/// Whether `node`'s row renders collapsed: a user override wins, else the kind's default,
/// except that a default-collapsed agent whose subtree failed expands so the `✗` is
/// reachable. A leaf never collapses.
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
        None => collapse_default(node.kind) && !subtree_worst(tree, node).1,
    }
}

/// Flattens `tree` into its rows: one iterative pre-order walk in which a collapsed node
/// emits its own row and skips its subtree. Its count is what the scroll clamp and the
/// renderer both read.
#[must_use]
pub fn flatten(
    tree: &TraceTree,
    overrides: &BTreeMap<u64, bool>,
    cursor: Option<u64>,
) -> Vec<TreeRow> {
    struct Frame {
        id: u64,
        connector: Connector,
        guides: Vec<Guide>,
    }
    let mut out = Vec::new();
    // Reversed, so the stack pops in open order.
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
            // `tree_view` fills the cells, since it knows the pane width.
            out_cell: String::new(),
            took_cell: String::new(),
            status,
            recovered,
            selected: cursor == Some(frame.id),
        });
        if is_collapsed {
            continue;
        }
        // Fixed columns, never widened by the parent's icon: the chevron sits between an
        // ancestor's connector and its icon, so a child's elbow descends from it in a clean
        // `│`→`└` join.
        let child_guides = child_guides(&frame.guides, frame.connector);
        let n = node.children.len();
        // Reversed, so children pop in open order.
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

/// The display status and recovered flag. A collapsed node rolls its hidden subtree up:
/// recovered (`↻`) when the subtree failed but the node came back `Ok`, else the worst of
/// the two.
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

/// The worst status under `node`, whatever the inner collapse, and whether any descendant
/// failed or was killed. Iterative; an empty subtree is `(Ok, false)`.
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

/// The more severe of two statuses: `Failed > Killed > Unknown > Running > Skipped > Ok`.
fn worst(a: NodeStatus, b: NodeStatus) -> NodeStatus {
    if severity(a) >= severity(b) {
        a
    } else {
        b
    }
}

/// The rollup severity of a status, higher louder.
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

/// The cursor-anchored window: the `top` that keeps `cursor_row` inside the viewport,
/// clamped. Run on read too, so a growing tree keeps the cursor visible with no keypress.
#[must_use]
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

/// The expand-reveal anchor: the `top` that pulls a just-expanded `node_row` to the top of
/// the viewport so its subtree shows below, clamped. The toggled row was on screen, so this
/// only scrolls down and needs no `prev_top`. Follow routes its frontier through it too, so
/// there is one scroll-anchor rule, not two.
#[must_use]
pub fn reveal(total: usize, node_row: usize, viewport: usize) -> usize {
    let viewport = viewport.max(1);
    node_row.min(total.saturating_sub(viewport))
}

/// Lays the run-tree view out at `viewport` rows and `pane_w` columns, a running node's
/// `TOOK` measured against `now`; `None` when the model is not in the tree view or the
/// service is unknown. The window is re-clamped on read. Each row's label is budgeted so the
/// right-flushed rail is never overwritten, and the deepest rows elide first.
pub(crate) fn tree_view(
    model: &DashboardModel,
    viewport: usize,
    now: StampTime,
    pane_w: usize,
) -> Option<TreeView> {
    model.tree_card()?;
    let rows = model.tree_rows();
    let total = rows.len();
    let viewport = viewport.max(1);
    // The cursor's row, or the top when the cursor fell out of the visible set.
    let cursor_row = rows
        .iter()
        .position(|r| matches!(r, TreeVisibleRow::Node(n) if n.selected))
        .unwrap_or(0);
    // While following, anchor on the frontier: the one place the render stops chasing the
    // cursor.
    let top = if model.ui.tree_scroll().is_following() {
        model.tree_scroll_top()
    } else {
        window(total, cursor_row, viewport, model.tree_scroll_top())
    };
    let mut visible = rows[top..(top + viewport).min(total)].to_vec();
    for vrow in &mut visible {
        match vrow {
            TreeVisibleRow::Node(row) => {
                (row.out_cell, row.took_cell) = rail_cells(&row.rail(), pane_w, now);
                // The label's room is the pane minus the gutter, the rail and a `RAIL_GAP`;
                // budget and drawn gutter read one `gutter(row)` string.
                let rail_w = rail_width(&row.out_cell, &row.took_cell);
                let gutter_w = UnicodeWidthStr::width(gutter(row).as_str());
                let budget = pane_w.saturating_sub(gutter_w + rail_w + RAIL_GAP).max(1);
                row.label = truncate_width(&row.label, budget);
            }
            // A body row carries no rail: its budget is the pane minus its gutter.
            TreeVisibleRow::Body(body) => {
                let gutter_w = UnicodeWidthStr::width(body_gutter(&body.guides).as_str());
                let budget = pane_w.saturating_sub(gutter_w).max(1);
                if let BodyKind::Line(text) = &mut body.kind {
                    *text = truncate_width(text, budget);
                }
            }
        }
    }
    // Reuse `total`/`viewport`/`top` with no recount, so the thumb and the clamp agree.
    let scrollbar = scrollbar(total, viewport, top);
    Some(TreeView {
        rows: visible,
        scrollbar,
    })
}

/// Renders a finished run's tree offline to plain lines, for `afkd trace`: the default
/// collapse policy, so it matches a fresh `afkd top` open, through the same helpers as the
/// shell's styled rows. `now` anchors a leftover open node's `TOOK`; the reader passes the
/// file's last `at`, so a killed file's open node reads ~`0.0s`. No body rows: `trace.jsonl`
/// never persists a leaf's output.
#[must_use]
pub fn render_offline(tree: &TraceTree, pane_w: usize, now: StampTime) -> Vec<String> {
    let rows = flatten(tree, &BTreeMap::new(), None);
    rows.iter()
        .map(|row| {
            rail_line(
                &gutter(row),
                &row.label,
                &row.rail(),
                row.recovered,
                pane_w,
                now,
            )
        })
        .collect()
}

/// The full-width line for a rail-bearing row: the gutter, the width-budgeted label, a pad,
/// then the right-flushed rail cells. The one layout the offline dump, the tree view and the
/// peek share, so `ST` lands on the same column in all three.
fn rail_line(
    gutter: &str,
    label: &str,
    rail: &Rail,
    recovered: bool,
    pane_w: usize,
    now: StampTime,
) -> String {
    let (out_cell, took_cell) = rail_cells(rail, pane_w, now);
    let rail_w = rail_width(&out_cell, &took_cell);
    let gutter_w = UnicodeWidthStr::width(gutter);
    // Keep a `RAIL_GAP` between a truncated label's `…` and the rail.
    let budget = pane_w.saturating_sub(gutter_w + rail_w + RAIL_GAP).max(1);
    let label = truncate_width(label, budget);
    let label_w = UnicodeWidthStr::width(label.as_str());
    let pad = pane_w.saturating_sub(gutter_w + label_w + rail_w);
    // The present rail cells, in OUT, TOOK, ST order, as `rail_width` measured them.
    let mut cells: Vec<String> = Vec::new();
    if !out_cell.is_empty() {
        cells.push(out_cell);
    }
    if !took_cell.is_empty() {
        cells.push(took_cell);
    }
    cells.push(status_glyph(rail.status, recovered).to_owned());
    format!(
        "{gutter}{label}{}{}",
        " ".repeat(pad),
        cells.join(&" ".repeat(RAIL_GAP))
    )
}

/// A row's `OUT` and `TOOK` cells at `pane_w`, right-justified, or empty where shed.
fn rail_cells(rail: &Rail, pane_w: usize, now: StampTime) -> (String, String) {
    let (show_out, show_took) = tree_columns(pane_w);
    let out_cell = if show_out {
        format!("{:>RAIL_OUT_W$}", out_content(rail))
    } else {
        String::new()
    };
    let took_cell = if show_took {
        format!("{:>RAIL_TOOK_W$}", took_content(rail, now))
    } else {
        String::new()
    };
    (out_cell, took_cell)
}

/// Which rail columns show at `pane_w`, as `(show_out, show_took)`; `ST` is never shed.
pub(crate) fn tree_columns(pane_w: usize) -> (bool, bool) {
    (pane_w >= TREE_RAIL_SHOW_OUT, pane_w >= TREE_RAIL_SHOW_TOOK)
}

/// The rail's rendered width: the present cells joined by [`RAIL_GAP`]. Uniform across rows
/// at one `pane_w`, so `ST` lands on one column.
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

/// The per-node facts the rail reads, shared by a run-tree [`TreeRow`] and a peek
/// [`PeekLine`], so the two cannot drift into parallel rails.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rail {
    /// The node's step kind, which picks the `OUT` cell's metric.
    pub kind: NodeKind,
    /// The node's display status.
    pub status: NodeStatus,
    /// The subtree agent cost in USD, or `None`.
    pub cost: Option<f64>,
    /// The node's output size, or `None`.
    pub out: Option<OutSize>,
    /// The engine-measured span in milliseconds.
    pub elapsed_ms: u64,
    /// When the node opened, a running node's `TOOK` anchor.
    pub at: StampTime,
}

impl TreeRow {
    pub(crate) fn rail(&self) -> Rail {
        Rail {
            kind: self.kind,
            status: self.status,
            cost: self.cost,
            out: self.out,
            elapsed_ms: self.elapsed_ms,
            at: self.at,
        }
    }
}

/// The `OUT` cell content, unpadded: blank while running or for a node that never measured
/// one, else the closed value by kind. Nothing happened is a number: `$0.00`, `0 ln`. A kind
/// with no metric of its own (a sleep, a container, a call) is blank, never a misleading
/// `0 ln`.
pub(crate) fn out_content(rail: &Rail) -> String {
    if matches!(
        rail.status,
        NodeStatus::Running | NodeStatus::Skipped | NodeStatus::Unknown
    ) {
        return String::new();
    }
    match rail.kind {
        NodeKind::Workflow | NodeKind::Agent => {
            rail.cost.map(|c| format!("${c:.2}")).unwrap_or_default()
        }
        NodeKind::Cmd | NodeKind::Tool => match rail.out {
            Some(OutSize::Lines(n)) => format!("{n} ln"),
            Some(OutSize::Bytes(n)) => format!("{n} B"),
            _ => "0 ln".to_owned(),
        },
        NodeKind::Fs => match rail.out {
            Some(OutSize::Diff { added, removed }) => format!("+{added} −{removed}"),
            _ => String::new(),
        },
        NodeKind::Http => match rail.out {
            Some(OutSize::Bytes(n)) => format!("{n} B"),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// The `TOOK` cell content, unpadded: a running node ticks `now − at`, a skipped or unknown
/// one never ran and is blank, and every other closed node shows its measured span.
pub(crate) fn took_content(rail: &Rail, now: StampTime) -> String {
    match rail.status {
        NodeStatus::Running => format_took(Duration::from_millis(now.millis_since(rail.at))),
        NodeStatus::Skipped | NodeStatus::Unknown => String::new(),
        _ => format_took(Duration::from_millis(rail.elapsed_ms)),
    }
}

/// The rail's duration formatter: one decimal under a minute (`47.2s`), then the shared
/// two-unit shape (`2m 4s`, `1h 5m`), which keeps the `:>6` column from overflowing.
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

/// The guides then the connector a row draws before its chevron: the one connector
/// implementation, which the peek reuses with [`Connector::None`].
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

/// The row's gutter, everything the shell draws before the label, from the same consts it
/// renders, so the label budget and the drawn width cannot drift.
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

/// Truncates to `budget` display cells with a trailing `…`; unchanged when it fits. The
/// opposite of the log view on purpose: a tree row is one node on one row, so a long command
/// elides, while a log line wraps so no character is lost.
pub(crate) fn truncate_width(s: &str, budget: usize) -> String {
    if UnicodeWidthStr::width(s) <= budget {
        return s.to_owned();
    }
    let budget = budget.max(1);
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

/// The tree pane's own nav-key hints for the run-view footer.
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

/// The run-view footer: the shown pane's nav keys, the two frame keys, and the shared
/// tail, cut by [`Hint::Break`] into three grid categories. The frame keys name their
/// destination: `Tab log` while the tree is shown. A live `flash` replaces the footer.
pub(crate) fn split_footer(
    focus: Pane,
    following: bool,
    flash: Option<&str>,
    keys: Keys<'_>,
) -> Vec<Hint> {
    if let Some(message) = flash {
        return crate::legend::flash_footer(message);
    }
    let mut hints = match focus {
        Pane::Tree => tree_nav_hints(following, keys),
        Pane::Log => crate::logview::log_nav_hints(following, keys),
    };
    // Category seams: navigate the shown pane, the frame, the daemon.
    hints.push(Hint::Break);
    hints.extend(keys.hint(
        act::RUN_FOCUS_NEXT,
        match focus {
            Pane::Tree => "log",
            Pane::Log => "tree",
        },
    ));
    // From the tree, `s` also shows the log, so it names that destination; on the log it
    // toggles in place and the pane title shows the scope.
    hints.extend(keys.hint(
        act::RUN_SCOPE,
        match focus {
            Pane::Tree => "node output",
            Pane::Log => "scope",
        },
    ));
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
    hints
}

/// The text after the kind glyph for one node: its live relabel or its label, then its
/// detail. Shared by the run tree and the peek, so the two cannot drift.
#[must_use]
pub fn node_line(node: &Node) -> String {
    let label = node.relabel.as_deref().unwrap_or(&node.label);
    let composed = if node.detail.is_empty() {
        label.to_owned()
    } else {
        format!("{label} {}", node.detail)
    };
    sanitize_label(&composed)
}

/// Folds a label onto one logical line: a `Span` and a table `Cell` render an embedded `\n`
/// differently, so folding before either truncates keeps the two surfaces identical. Runs of
/// whitespace or control chars collapse to one space.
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
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// The peek's per-line datum: the untruncated label and the rail facts, built from the same
/// helpers as the run tree, so the two cannot drift.
#[derive(Debug, Clone, PartialEq)]
pub struct PeekLine {
    /// The untruncated label, kind glyph then [`node_line`].
    pub label: String,
    /// The node's rail facts.
    pub(crate) rail: Rail,
    /// The indent columns above this row, one per ancestor, the root included: each a
    /// [`Guide::pad`] of [`PEEK_INDENT_W`], so a row sits two spaces right of its parent.
    pub guides: Vec<Guide>,
    /// Always [`Connector::None`]: the peek indents and draws no box-drawing. Kept so
    /// [`connector_prefix`] is shared with the run tree verbatim.
    pub connector: Connector,
}

impl PeekLine {
    /// A [`PeekLine`] from a folded node at a known depth. Nothing sits between indent and
    /// icon, so the kind glyph is what distinguishes the rows.
    #[must_use]
    pub fn from_node_at(node: &Node, guides: Vec<Guide>, connector: Connector) -> Self {
        Self {
            label: format!("{} {}", kind_glyph(node.kind), node_line(node)),
            rail: Rail {
                kind: node.kind,
                status: node.status,
                cost: node.cost,
                out: node.out,
                elapsed_ms: node.elapsed_ms,
                at: node.at,
            },
            guides,
            connector,
        }
    }
}

/// The peek's active-branch selector: the run's root down to the innermost active
/// container, one row per ancestor, then that container's newest `max_leaves` children. The
/// branch is linear, so each row's indent follows from its index. The container is
/// [`TraceTree::peek_container`]; with none, the peek rolls
/// [`TraceTree::latest_run_roots`] at depth 0, never one row per remembered run.
pub(crate) fn active_branch_peek(tree: &TraceTree, max_leaves: usize) -> Vec<PeekLine> {
    let (container, rolling_group): (Option<u64>, &[u64]) = match tree.peek_container() {
        Some(c) => (Some(c), tree.get(c).map_or(&[], |n| n.children.as_slice())),
        None => (None, tree.latest_run_roots()),
    };

    let mut path: Vec<u64> = Vec::new();
    let mut cur = container;
    while let Some(id) = cur {
        path.push(id);
        cur = tree.get(id).and_then(|n| n.parent);
    }
    path.reverse();

    // One indent column per ancestor, computed once and sliced per row, so the ancestors
    // and the leaves cannot drift into two indents.
    let columns: Vec<Guide> = vec![Guide::pad(PEEK_INDENT_W); path.len()];

    let mut out: Vec<PeekLine> = Vec::new();
    for (i, &id) in path.iter().enumerate() {
        let guides = columns[..i].to_vec();
        if let Some(node) = tree.get(id) {
            out.push(PeekLine::from_node_at(node, guides, Connector::None));
        }
    }

    // The newest `max_leaves` children, in open order, under every ancestor.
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

/// The full-width peek line: [`rail_line`] over the peek's label, so it lands on the run
/// tree's columns. With no `now` yet, a running node's `TOOK` anchors on its own `at`.
pub(crate) fn peek_row_line(
    line: &PeekLine,
    now: Option<StampTime>,
    pane_w: usize,
    gutter: &str,
) -> String {
    rail_line(
        gutter,
        &line.label,
        &line.rail,
        false,
        pane_w,
        now.unwrap_or(line.rail.at),
    )
}

/// The icon glyph for a node kind. Every glyph's measured width is what a terminal paints:
/// the width-1 symbols carry a VS15 for text presentation, so the rail stays on one column.
#[must_use]
pub fn kind_glyph(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Workflow => "🚀",
        NodeKind::Agent => "🤖",
        NodeKind::Cmd => "⚙\u{fe0e}",
        NodeKind::Tool => "🔧",
        NodeKind::Sandbox => "🔒",
        NodeKind::Worktree => "🌿",
        NodeKind::Queue => "🚦",
        NodeKind::QueueWait => "⏳",
        NodeKind::Guard => "⊘\u{fe0e}",
        NodeKind::Parallel => "∥\u{fe0e}",
        NodeKind::Repeat => "🌀",
        NodeKind::Sleep => "⏱\u{fe0e}",
        NodeKind::Fs => "✎\u{fe0e}",
        NodeKind::Lifecycle => "⚑\u{fe0e}",
        NodeKind::Http => "🌐",
        NodeKind::Call => "🔌",
    }
}

/// The display column `icon` starts at on a rendered line, for the peek indent tests.
#[cfg(test)]
pub(crate) fn icon_col(line: &str, icon: &str) -> usize {
    let at = line.find(icon).expect("the row draws its kind icon");
    UnicodeWidthStr::width(&line[..at])
}

/// The status glyph: `✓ ✗ ⋯ ⊘`, and `↻` for recovered. `Killed` reads `✗`, and `Running` and
/// `Unknown` both `⋯`, never a false outcome. Each carries a VS15 so it paints one column.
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
    use crate::keys::testkit::stock;
    use crate::logring::{LogEntry, LogRing};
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

    /// The run tree as the shell paints it, one line per [`flatten`]ed row: a `> ` cursor
    /// mark, the [`gutter`] (guides, connector, chevron, kind icon), the label, then the ST
    /// glyph.
    fn render(tree: &TraceTree, collapsed: &BTreeMap<u64, bool>, cursor: Option<u64>) -> String {
        flatten(tree, collapsed, cursor)
            .iter()
            .map(|r| {
                format!(
                    "{}{}{} {}",
                    if r.selected { "> " } else { "  " },
                    gutter(r),
                    r.label,
                    status_glyph(r.status, r.recovered)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn flatten_walks_pre_order_with_connectors_and_guides() {
        // Pre-order over open order: `a` has a sibling below, so it draws `├─` and its child
        // keeps the `│` guide; a chevron marks only parents; exactly the cursor row is
        // selected; and a 200-char label is still one row (the tree never wraps).
        let long = "y".repeat(200);
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "root"));
        tree.apply(opened(2, Some(1), "a"));
        tree.apply(opened(3, Some(2), "a1"));
        tree.apply(opened(4, Some(1), &long));
        assert_eq!(
            render(&tree, &none(), Some(2)),
            format!(
                "  ⊟ ⚙\u{fe0e} root ⋯\u{fe0e}\n\
                 > ├─ ⊟ ⚙\u{fe0e} a ⋯\u{fe0e}\n  \
                 │  └─ ⚙\u{fe0e} a1 ⋯\u{fe0e}\n  \
                 └─ ⚙\u{fe0e} {long} ⋯\u{fe0e}"
            )
        );
    }

    #[test]
    fn a_collapsed_parent_reads_its_subtrees_worst_status() {
        // A collapsed parent rolls its subtree up onto its own row, so a `✗` is never buried:
        // a still-running parent over a failed step reads failed, and a parent whose first
        // attempt failed but whose retry went green reads recovered (`↻`), not a false `✓` or
        // a stale `✗`. Expanded, that same parent shows its own `✓`.
        let mut failed = TraceTree::default();
        failed.apply(opened(1, None, "root"));
        failed.apply(opened(2, Some(1), "step"));
        failed.apply(closed(2, EngineNodeStatus::Failed));
        let mut retried = TraceTree::default();
        retried.apply(opened(1, None, "root"));
        retried.apply(opened(2, Some(1), "attempt-1"));
        retried.apply(closed(2, EngineNodeStatus::Failed));
        retried.apply(opened(3, Some(1), "attempt-2"));
        retried.apply(closed(3, EngineNodeStatus::Ok));
        retried.apply(closed(1, EngineNodeStatus::Ok));
        let folded = BTreeMap::from([(1, true)]);
        for (case, tree, collapsed, want) in [
            (
                "a hidden failure",
                &failed,
                &folded,
                "  ⊞ ⚙\u{fe0e} root ✗\u{fe0e}",
            ),
            (
                "a recovered retry",
                &retried,
                &folded,
                "  ⊞ ⚙\u{fe0e} root ↻\u{fe0e}",
            ),
            (
                "the retry expanded",
                &retried,
                &none(),
                "  ⊟ ⚙\u{fe0e} root ✓\u{fe0e}",
            ),
        ] {
            let tree = render(tree, collapsed, None);
            assert_eq!(tree.lines().next(), Some(want), "{case}:\n{tree}");
        }
    }

    #[test]
    fn the_default_collapse_policy_folds_agents_unless_they_failed() {
        // Under an empty override map an agent lands collapsed (its tool calls hidden) while
        // the containers above it stay open; an agent whose subtree failed auto-expands so the
        // `✗` is one keypress away; and an explicit override folds it anyway, the `✗` rolled
        // up onto its own row (override beats failure).
        let mut skeleton = TraceTree::default();
        skeleton.apply(opened_kind(1, None, NodeKind::Sandbox, "sandbox"));
        skeleton.apply(opened_kind(2, Some(1), NodeKind::Workflow, "wf"));
        skeleton.apply(opened_kind(3, Some(2), NodeKind::Agent, "agent"));
        skeleton.apply(opened_kind(4, Some(3), NodeKind::Tool, "Bash"));
        let mut failing = TraceTree::default();
        failing.apply(opened_kind(1, None, NodeKind::Agent, "builder"));
        failing.apply(opened_kind(2, Some(1), NodeKind::Tool, "Bash"));
        failing.apply(closed(2, EngineNodeStatus::Failed));
        let folded = BTreeMap::from([(1, true)]);
        for (case, tree, collapsed, want) in [
            (
                "the sandbox skeleton",
                &skeleton,
                &none(),
                "  ⊟ 🔒 sandbox ⋯\u{fe0e}\n  \
                 └─ ⊟ 🚀 wf ⋯\u{fe0e}\n     \
                 └─ ⊞ 🤖 agent ⋯\u{fe0e}",
            ),
            (
                "a failing agent",
                &failing,
                &none(),
                "  ⊟ 🤖 builder ⋯\u{fe0e}\n  \
                 └─ 🔧 Bash ✗\u{fe0e}",
            ),
            (
                "a failing agent folded",
                &failing,
                &folded,
                "  ⊞ 🤖 builder ✗\u{fe0e}",
            ),
        ] {
            assert_eq!(render(tree, collapsed, None), want, "{case}");
        }
    }

    #[test]
    fn node_line_composes_the_live_label_and_detail_on_one_line() {
        // The one helper the tree row and the peek both route through: `label detail` (a bare
        // `label` when the detail is empty), the live relabel overlaid on the as-opened label
        // (the detail still riding behind it), and an embedded newline plus its indentation
        // collapsed to one space while interior single spaces survive.
        let node = |kind, label: &str, detail: &str| TraceEvent::Opened {
            node: EngineTraceNode {
                id: 1,
                parent: None,
                kind,
                label: label.into(),
                detail: detail.into(),
            },
            at: stamp(),
        };
        let relabel = |label: &str| TraceEvent::Relabeled {
            id: 1,
            label: label.into(),
        };
        let cases = [
            (
                "a detail",
                vec![node(NodeKind::Agent, "builder", "20-plan-build.md")],
                "builder 20-plan-build.md",
            ),
            (
                "no detail",
                vec![node(NodeKind::Guard, "test -f blocked", "")],
                "test -f blocked",
            ),
            (
                "a live relabel",
                vec![node(NodeKind::Repeat, "times 3", ""), relabel("times 2/3")],
                "times 2/3",
            ),
            (
                "a relabel with a detail",
                vec![
                    node(NodeKind::Agent, "builder", "20-plan-build.md"),
                    relabel("builder (retry)"),
                ],
                "builder (retry) 20-plan-build.md",
            ),
            (
                "a multi-line command",
                vec![node(
                    NodeKind::Cmd,
                    "d=/x; \\\n    git -C $d fetch --quiet",
                    "",
                )],
                "d=/x; \\ git -C $d fetch --quiet",
            ),
        ];
        for (case, events, want) in cases {
            let mut tree = TraceTree::default();
            for event in events {
                tree.apply(event);
            }
            assert_eq!(node_line(tree.get(1).expect("node 1")), want, "{case}");
            assert_eq!(
                flatten(&tree, &none(), None)[0].label,
                want,
                "{case}: the row"
            );
        }
    }

    #[test]
    fn peek_and_tree_agree_on_multiline_label() {
        // The shared test: from one tree with a `\n`-containing label, the tree row label and the
        // peek label body must be byte-identical single lines. The peek prepends its own kind
        // glyph, so strip that before comparing.
        let mut tree = TraceTree::default();
        tree.apply(opened(1, None, "a=1; \\\n\tb=2; echo $a $b"));
        let node = tree.get(1).unwrap();

        let tree_label = flatten(&tree, &none(), None)[0].label.clone();
        let peek = PeekLine::from_node_at(node, Vec::new(), Connector::None);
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
    fn the_window_keeps_the_cursor_and_reveals_toward_the_top() {
        // `window`: the top follows a cursor that leaves the viewport, clamped to
        // `[0, total - viewport]`; growth below a visible cursor moves nothing.
        for (case, total, cursor, viewport, top, want) in [
            ("at the top", 100, 0, 10, 0, 0),
            ("a cursor below pulls the top down", 100, 15, 10, 0, 6),
            ("a cursor above pulls the top up", 100, 3, 10, 6, 3),
            ("clamped to the last page", 100, 99, 10, 0, 90),
            ("growth below the cursor is invisible", 200, 5, 10, 0, 0),
        ] {
            assert_eq!(window(total, cursor, viewport, top), want, "window: {case}");
        }
        // `reveal`: an expanded node goes to the top so its subtree shows below it; near the
        // end it clamps to the last page, node still on screen.
        for (case, total, node, viewport, want) in [
            ("mid-tree", 20, 8, 5, 8),
            ("near the end", 20, 18, 5, 15),
            ("a tree shorter than the viewport", 3, 0, 5, 0),
            ("a zero viewport clamps to one row", 20, 8, 0, 8),
        ] {
            assert_eq!(reveal(total, node, viewport), want, "reveal: {case}");
        }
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
            NodeKind::Queue,
            NodeKind::QueueWait,
            NodeKind::Guard,
            NodeKind::Parallel,
            NodeKind::Repeat,
            NodeKind::Sleep,
            NodeKind::Fs,
            NodeKind::Lifecycle,
            NodeKind::Http,
            NodeKind::Call,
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
        // above. The bare literals also reject a re-added variation selector — a VS15 would
        // paint `Repeat` dim inside the gutter.
        assert_eq!(kind_glyph(NodeKind::Sandbox), "🔒");
        assert_eq!(kind_glyph(NodeKind::Workflow), "🚀");
        assert_eq!(kind_glyph(NodeKind::Repeat), "🌀");
        // The lane's two glyphs are width-2 emoji too, the held place and its wait.
        assert_eq!(kind_glyph(NodeKind::Queue), "🚦");
        assert_eq!(kind_glyph(NodeKind::QueueWait), "⏳");
        // A request is the globe, width-2 as well, and a call out of the run's own process,
        // a `git.*` call or a plugin's, the plug.
        assert_eq!(kind_glyph(NodeKind::Http), "🌐");
        assert_eq!(kind_glyph(NodeKind::Call), "🔌");
        assert_eq!(UnicodeWidthStr::width(kind_glyph(NodeKind::Call)), 2);
    }

    #[test]
    fn the_split_footer_reads_its_golden() {
        // ADR-0071/ADR-0076: the run-view footer is the **shown** pane's nav keys, the two
        // frame keys (each naming where it goes, never where you are), then the shared tail —
        // cut into the three categories the shell's column grid lays out (` | ` marks a seam).
        // The follow glyph reads the shown pane's state; half-page paging lives on the long log
        // pane only.
        const FRAME: &str = "o/Esc back  ? help  q quit";
        for (focus, following, want) in [
            (
                Pane::Tree,
                false,
                "j/k move  Enter toggle  h/l collapse/expand  g/G top/frontier  f follow ○ \
                 | Tab log  s node output",
            ),
            (
                Pane::Tree,
                true,
                "j/k move  Enter toggle  h/l collapse/expand  g/G top/frontier  f follow ● \
                 | Tab log  s node output",
            ),
            (
                Pane::Log,
                false,
                "k/j or ↑↓ scroll  Ctrl+U/D ½page  PgUp/PgDn page  g/G top/bot  f follow ○ \
                 | Tab tree  s scope",
            ),
            (
                Pane::Log,
                true,
                "k/j or ↑↓ scroll  Ctrl+U/D ½page  PgUp/PgDn page  g/G top/bot  f follow ● \
                 | Tab tree  s scope",
            ),
        ] {
            let categories: Vec<String> = split_footer(focus, following, None, stock())
                .split(|h| matches!(h, Hint::Break))
                .map(crate::legend::render_text)
                .collect();
            assert_eq!(
                categories.join(" | "),
                format!("{want} | {FRAME}"),
                "{focus:?}, following={following}"
            );
        }
    }

    #[test]
    fn render_offline_is_the_fresh_open_tree_as_text() {
        // The offline read-back (ADR-0068 decision 5): one plain-text line per row a fresh
        // `afkd top` open would draw — the default collapse policy included, so an agent's tool
        // child stays folded — each right-flushed to the pane with its OUT/TOOK/ST rail.
        let mut agent = TraceTree::default();
        agent.apply(opened_kind(1, None, NodeKind::Workflow, "wf"));
        agent.apply(opened_kind(2, Some(1), NodeKind::Agent, "builder"));
        agent.apply(opened_kind(3, Some(2), NodeKind::Tool, "Bash"));
        for (case, tree, want) in [
            (
                "a closed chain",
                chain(),
                [
                    "⊟ ⚙\u{fe0e} root 0 B 0.0s ✓\u{fe0e}",
                    "└─ ⊟ ⚙\u{fe0e} child 0 B 0.0s ✓\u{fe0e}",
                    "└─ ⚙\u{fe0e} grandchild 0 B 0.0s ✓\u{fe0e}",
                ]
                .as_slice(),
            ),
            (
                "an agent folds its tool",
                agent,
                &["⊟ 🚀 wf 0.0s ⋯\u{fe0e}", "└─ ⊞ 🤖 builder 0.0s ⋯\u{fe0e}"],
            ),
        ] {
            let lines = render_offline(&tree, 100, stamp());
            let words: Vec<String> = lines
                .iter()
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect();
            assert_eq!(words, want, "{case}");
            for line in &lines {
                assert_eq!(
                    UnicodeWidthStr::width(line.as_str()),
                    100,
                    "{case}: {line:?}"
                );
            }
        }
    }

    #[test]
    fn rail_line_reserves_a_gap_between_a_truncated_label_and_the_rail() {
        // A label that would reach the right-flushed rail keeps >= RAIL_GAP
        // whitespace before the rail's first cell — never the butting `…1393 ln`. Covers both
        // boundary cases (a label that *exactly meets* the gap-less budget, and one
        // that *exceeds* it) on the shared `rail_line` surface (peek + offline dump).
        let pane_w = 70; // wide enough that OUT + TOOK + ST all show (>= TREE_RAIL_SHOW_OUT)
        let mut r = row(NodeKind::Cmd, NodeStatus::Ok);
        r.out = Some(OutSize::Lines(1393)); // `1393 ln` — a full 7-wide OUT cell
        r.elapsed_ms = 500; // `0.5s`
        let gutter = gutter(&r);
        let gutter_w = UnicodeWidthStr::width(gutter.as_str());
        let out_cell = format!("{:>RAIL_OUT_W$}", out_content(&r.rail()));
        let took_cell = format!("{:>RAIL_TOOK_W$}", took_content(&r.rail(), stamp()));
        let rail_w = rail_width(&out_cell, &took_cell);
        // The gap-less budget: what a label must reach to butt the rail with no `RAIL_GAP` kept.
        let old_budget = pane_w - gutter_w - rail_w;
        for extra in [0usize, 6] {
            r.label = "R".repeat(old_budget + extra);
            let line = rail_line(&gutter, &r.label, &r.rail(), false, pane_w, stamp());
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
    fn every_rail_cell_reads_its_kind_and_status() {
        // ADR-0068: OUT is the cost of a Workflow/Agent, `N ln` of a Cmd/Tool, `+N −N` of an
        // Fs edit (a U+2212 minus); TOOK is the engine-measured span once closed and ticks off
        // `now − at` while running. Where a value is unknown, the kind has no metric, or the
        // node never ran (skipped) or never closed (unknown) the cell is blank — never a dash,
        // and never a false `0 ln`/`0.0s` that would claim it ran.
        // (case, kind, status, cost, out, elapsed ms, now as seconds past `at` → OUT, TOOK).
        let diff = OutSize::Diff {
            added: 1,
            removed: 1,
        };
        let cases = [
            (
                "a workflow's cost",
                NodeKind::Workflow,
                NodeStatus::Ok,
                Some(0.73),
                None,
                0,
                0,
                "$0.73",
                "0.0s",
            ),
            (
                "an agent's cost rounds",
                NodeKind::Agent,
                NodeStatus::Ok,
                Some(3.234),
                None,
                0,
                0,
                "$3.23",
                "0.0s",
            ),
            (
                "an unknown cost is blank",
                NodeKind::Agent,
                NodeStatus::Ok,
                None,
                None,
                0,
                0,
                "",
                "0.0s",
            ),
            (
                "a command's lines",
                NodeKind::Cmd,
                NodeStatus::Ok,
                None,
                Some(OutSize::Lines(16)),
                47_200,
                9_999,
                "16 ln",
                "47.2s",
            ),
            (
                "a silent command printed nothing",
                NodeKind::Cmd,
                NodeStatus::Ok,
                None,
                None,
                0,
                0,
                "0 ln",
                "0.0s",
            ),
            (
                "an edit's diff and real took",
                NodeKind::Fs,
                NodeStatus::Ok,
                None,
                Some(diff),
                300,
                0,
                "+1 −1",
                "0.3s",
            ),
            (
                "a request's body size, a 404's too",
                NodeKind::Http,
                NodeStatus::Ok,
                None,
                Some(OutSize::Bytes(18)),
                412,
                0,
                "18 B",
                "0.4s",
            ),
            (
                "a request with no answer",
                NodeKind::Http,
                NodeStatus::Failed,
                None,
                None,
                30_000,
                0,
                "",
                "30.0s",
            ),
            (
                "a non-edit fs verb",
                NodeKind::Fs,
                NodeStatus::Ok,
                None,
                None,
                0,
                0,
                "",
                "0.0s",
            ),
            (
                "a sleep's real duration",
                NodeKind::Sleep,
                NodeStatus::Ok,
                None,
                None,
                5_000,
                0,
                "",
                "5.0s",
            ),
            (
                "a container has no size",
                NodeKind::Sandbox,
                NodeStatus::Ok,
                None,
                None,
                0,
                0,
                "",
                "0.0s",
            ),
            (
                "a skipped node never ran",
                NodeKind::Cmd,
                NodeStatus::Skipped,
                None,
                None,
                0,
                0,
                "",
                "",
            ),
            (
                "an unknown node never closed",
                NodeKind::Cmd,
                NodeStatus::Unknown,
                None,
                None,
                0,
                0,
                "",
                "",
            ),
            (
                "a running node ticks",
                NodeKind::Cmd,
                NodeStatus::Running,
                None,
                None,
                0,
                5,
                "",
                "5.0s",
            ),
            (
                "a running node ticks past a minute",
                NodeKind::Cmd,
                NodeStatus::Running,
                None,
                None,
                0,
                65,
                "",
                "1m 5s",
            ),
        ];
        for (case, kind, status, cost, out, elapsed_ms, now, want_out, want_took) in cases {
            let mut r = row(kind, status);
            (r.cost, r.out, r.elapsed_ms) = (cost, out, elapsed_ms);
            let cells = (
                out_content(&r.rail()),
                took_content(&r.rail(), plus_secs(now)),
            );
            assert_eq!(cells, (want_out.into(), want_took.into()), "{case}");
        }

        // The dash is gone from the rail entirely: no kind × status renders a U+2500 `─`.
        let kinds = [
            NodeKind::Workflow,
            NodeKind::Agent,
            NodeKind::Cmd,
            NodeKind::Tool,
            NodeKind::Fs,
            NodeKind::Sandbox,
            NodeKind::Worktree,
            NodeKind::Queue,
            NodeKind::QueueWait,
            NodeKind::Guard,
            NodeKind::Parallel,
            NodeKind::Repeat,
            NodeKind::Sleep,
            NodeKind::Lifecycle,
            NodeKind::Http,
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
                (r.cost, r.out, r.elapsed_ms) = (Some(1.5), Some(OutSize::Lines(3)), 1_500);
                let cells = out_content(&r.rail()) + &took_content(&r.rail(), plus_secs(5));
                assert!(
                    !cells.contains('─'),
                    "a dashed cell for {kind:?}/{status:?}"
                );
            }
        }
    }

    #[test]
    fn format_took_and_format_elapsed_agree_on_the_composite_form() {
        // The three TOOK tiers: under a minute one decimal; under an hour the shared `Xm Ys`
        // composite (space, no pad, a dropped trailing zero); an hour or more `Xh Ym`.
        for (ms, want) in [
            (0, "0.0s"),
            (47_200, "47.2s"),
            (124_000, "2m 4s"),
            (742_000, "12m 22s"),
            (600_000, "10m"),
            (3_600_000, "1h"),
            (3_900_000, "1h 5m"),
        ] {
            assert_eq!(format_took(Duration::from_millis(ms)), want, "{ms} ms");
        }
        // Parity: the TOOK column and the `Last Activity` cell route their ≥ 60s tiers through
        // the one shared `format_two_units`, so over `[60s, 24h)` they are byte-identical.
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
    fn tree_columns_sheds_out_then_took_never_st() {
        // At three widths OUT sheds first, then TOOK; ST is never a column here (it is
        // always drawn). 80 → both, 54 → TOOK only, 34 → neither.
        assert_eq!(tree_columns(80), (true, true));
        assert_eq!(tree_columns(54), (false, true));
        assert_eq!(tree_columns(34), (false, false));
    }

    #[test]
    fn truncate_width_elides_and_never_wraps() {
        // Pure: a string wider than the budget elides with a single trailing `…`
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
            rail: row(kind, status).rail(),
            guides: Vec::new(),
            connector: Connector::None,
        }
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
        pl.rail.out = Some(OutSize::Lines(16));
        pl.rail.elapsed_ms = 1_200;
        let mut tr = row(NodeKind::Cmd, NodeStatus::Ok);
        tr.label = "⚙ cargo test".into();
        tr.out = Some(OutSize::Lines(16));
        tr.elapsed_ms = 1_200;
        let g = "▏ ";
        assert_eq!(
            peek_row_line(&pl, Some(stamp()), 80, g),
            rail_line(g, &tr.label, &tr.rail(), false, 80, stamp()),
            "the peek reuses the shared rail_line layout, aligned with the tree"
        );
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

    /// The selfdev run's peek block, finished or live alike: the ancestor chain, then the
    /// agent's newest five tool leaves — never the trailing guard beside it.
    const SELFDEV_PEEK: &str = "\
▏ 🚀 wf selfdev_task
▏   🚀 wf selfdev_commit
▏     🤖 selfdev_builder prompt_file=docs/agents/40-commit.md
▏       ⚙\u{fe0e} Read …/crates/tui/src/layout.rs
▏       ⚙\u{fe0e} Edit …/crates/tui/src/model.rs
▏       ⚙\u{fe0e} Bash cargo test -p tui
▏       ⚙\u{fe0e} Read …/crates/tui/src/treeview.rs
▏       ⚙\u{fe0e} Edit …/crates/tui/src/tracetree.rs";

    #[test]
    fn active_branch_peek_shows_the_live_branch() {
        // The peek is the ancestor path of the container `peek_container` anchors on — the
        // newest node *with* children, so a finished run descends past its trailing guard into
        // the agent, and a fresh childless root does not blank the peek of the run that has
        // content — then that container's newest `PEEK_LINES` children, rolling. Every
        // ancestor shows (no `…` at any depth), two cells further in per level. With nothing
        // nested, only the newest root shows: never one row per remembered run.
        let tree = |events: Vec<TraceEvent>| {
            let mut tree = TraceTree::default();
            for event in events {
                tree.apply(event);
            }
            tree
        };
        let leaves = |ids: std::ops::RangeInclusive<u64>| -> Vec<TraceEvent> {
            ids.map(|id| opened(id, Some(1), &format!("leaf {id}")))
                .collect()
        };
        let wf_and = |events: Vec<TraceEvent>| {
            [vec![opened_kind(1, None, NodeKind::Workflow, "wf")], events].concat()
        };
        let deep = [
            vec![opened_kind(1, None, NodeKind::Workflow, "root")],
            (2..=6)
                .map(|id| opened_kind(id, Some(id - 1), NodeKind::Agent, &format!("a{id}")))
                .collect(),
            vec![opened(7, Some(6), "leaf")],
        ]
        .concat();
        let flat_runs = (0..2u64)
            .flat_map(|run| {
                ["echo step-one", "сверка расписаний", "touch 夜間.marker"]
                    .into_iter()
                    .enumerate()
                    .flat_map(move |(i, label)| {
                        let id = run * 3 + i as u64 + 1;
                        [opened(id, None, label), closed(id, EngineNodeStatus::Ok)]
                    })
            })
            .collect();
        let with_runs = |bases: &[(u64, bool)], then: Vec<TraceEvent>| {
            let mut tree = TraceTree::default();
            for &(base, live) in bases {
                selfdev_commit_run(&mut tree, base, live);
            }
            for event in then {
                tree.apply(event);
            }
            tree
        };
        let finished = [(0, false), (10, false)];
        let bare_root = opened_kind(21, None, NodeKind::Sandbox, "noodles.sandbox");
        // (case, tree → the container the peek anchors on, the peek block).
        let cases: Vec<(&str, TraceTree, Option<u64>, String)> = vec![
            ("an empty tree", TraceTree::default(), None, String::new()),
            (
                "a lone leaf is not its own container",
                tree(vec![opened(1, None, "cargo build")]),
                None,
                "▏ ⚙\u{fe0e} cargo build".into(),
            ),
            (
                "leaves nest under their ancestors",
                tree(vec![
                    opened_kind(1, None, NodeKind::Workflow, "wf foo"),
                    opened_kind(2, Some(1), NodeKind::Agent, "agent whatever"),
                    opened_kind(3, Some(2), NodeKind::Cmd, "bash x"),
                    opened_kind(4, Some(2), NodeKind::Cmd, "bash y"),
                    opened_kind(5, Some(2), NodeKind::Fs, "edit z"),
                ]),
                Some(2),
                "▏ 🚀 wf foo\n▏   🤖 agent whatever\n▏     ⚙\u{fe0e} bash x\n\
                 ▏     ⚙\u{fe0e} bash y\n▏     ✎\u{fe0e} edit z"
                    .into(),
            ),
            (
                "the innermost rolls to its newest five",
                tree(wf_and(leaves(2..=8))),
                Some(1),
                "▏ 🚀 wf\n▏   ⚙\u{fe0e} leaf 4\n▏   ⚙\u{fe0e} leaf 5\n▏   ⚙\u{fe0e} leaf 6\n\
                 ▏   ⚙\u{fe0e} leaf 7\n▏   ⚙\u{fe0e} leaf 8"
                    .into(),
            ),
            (
                "one more leaf rolls the window",
                tree(wf_and(leaves(2..=9))),
                Some(1),
                "▏ 🚀 wf\n▏   ⚙\u{fe0e} leaf 5\n▏   ⚙\u{fe0e} leaf 6\n▏   ⚙\u{fe0e} leaf 7\n\
                 ▏   ⚙\u{fe0e} leaf 8\n▏   ⚙\u{fe0e} leaf 9"
                    .into(),
            ),
            (
                "a deep run shows every ancestor",
                tree(deep),
                Some(6),
                "▏ 🚀 root\n▏   🤖 a2\n▏     🤖 a3\n▏       🤖 a4\n▏         🤖 a5\n\
                 ▏           🤖 a6\n▏             ⚙\u{fe0e} leaf"
                    .into(),
            ),
            (
                "flat roots degrade to the newest root only",
                tree(flat_runs),
                None,
                "▏ ⚙\u{fe0e} touch 夜間.marker".into(),
            ),
            (
                "a finished run descends past its trailing guard into the agent",
                with_runs(&[(0, false)], vec![]),
                Some(3),
                SELFDEV_PEEK.into(),
            ),
            (
                "an idle service shows its last closed run's tail",
                with_runs(&finished, vec![]),
                Some(13),
                SELFDEV_PEEK.into(),
            ),
            (
                "a fresh childless root leaves the peek on the run with content",
                with_runs(&finished, vec![bare_root.clone()]),
                Some(13),
                SELFDEV_PEEK.into(),
            ),
            (
                "the fresh run wins the instant it nests a child",
                with_runs(&finished, vec![bare_root, opened(22, Some(21), "Bash ls")]),
                Some(21),
                "▏ 🔒 noodles.sandbox\n▏   ⚙\u{fe0e} Bash ls".into(),
            ),
            (
                "a live run behind two finished ones",
                with_runs(&[(0, false), (10, false), (20, true)], vec![]),
                Some(23),
                SELFDEV_PEEK.into(),
            ),
            (
                "a regressed root wipes the older generation",
                with_runs(&[(100, false), (110, false), (0, true)], vec![]),
                Some(3),
                SELFDEV_PEEK.into(),
            ),
            (
                "a finished bare guard shows as its container's child",
                tree(vec![
                    opened_kind(1, None, NodeKind::Workflow, "wf selfdev_task"),
                    opened_kind(
                        2,
                        Some(1),
                        NodeKind::Guard,
                        "test -f $AFKD_SCRATCH_DIR/task.blocked",
                    ),
                    closed(2, EngineNodeStatus::Ok),
                    closed(1, EngineNodeStatus::Ok),
                ]),
                Some(1),
                "▏ 🚀 wf selfdev_task\n▏   ⊘\u{fe0e} test -f $AFKD_SCRATCH_DIR/task.blocked".into(),
            ),
        ];
        for (case, tree, container, want) in cases {
            assert_eq!(tree.peek_container(), container, "{case}: the anchor");
            assert_eq!(
                peek_block(&active_branch_peek(&tree, PEEK_LINES)),
                want,
                "{case}"
            );
        }
    }

    /// Folds one realistic selfdev **run** into `tree`, using ids `base + 1 ..= base + 10`:
    /// `wf task → wf commit → { agent(builder) → six tool leaves, then a trailing childless
    /// guard sibling of the agent }`. Returns the agent's six tool-leaf labels
    /// (glyph-prefixed) in open order.
    ///
    /// `base` exists so a tree can hold several runs: ids are per-service monotonic and
    /// [`TraceTree::open`] wipes the tree when a re-opened id looks different, so each run must
    /// sit in its own id range. Runs are then told apart by **id**
    /// ([`TraceTree::peek_container`]), not by relabelled fixtures.
    fn selfdev_commit_run(tree: &mut TraceTree, base: u64, live: bool) -> Vec<String> {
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

    /// A single-run [`selfdev_commit_run`] tree, based at id 0 — the one-run shape.
    fn selfdev_commit_tree(live: bool) -> (TraceTree, Vec<String>) {
        let mut tree = TraceTree::default();
        let leaves = selfdev_commit_run(&mut tree, 0, live);
        (tree, leaves)
    }

    #[test]
    fn active_branch_peek_live_and_finished_agree_on_agent_leaves() {
        // Conventions parity: the same fixture, peeked live (agent open, tools streaming)
        // and after it finishes (tools+agent closed, trailing guard opened+closed), must surface
        // the *same* agent-tool leaf window — proving the finished run reads like its live self
        // and the growing edge holds. One shared fixture, not two hand-written strings.
        let (live_tree, _) = selfdev_commit_tree(true);
        let (finished_tree, _) = selfdev_commit_tree(false);

        let shapes = |t: &TraceTree| -> Vec<(String, Vec<Guide>, Connector)> {
            active_branch_peek(t, PEEK_LINES)
                .iter()
                .map(|p| {
                    let (l, g, c) = peek_shape(p);
                    (l.to_owned(), g, c)
                })
                .collect()
        };
        assert_eq!(
            shapes(&live_tree),
            shapes(&finished_tree),
            "live and finished peeks read the same agent + rolling tool leaves"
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
    /// chains of differing glyph width, pins that the step is *not* icon-aware.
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
        // 🔒 → ⊘ → 🚀 → 🔧, and a width-1 ⊘ root (which icon-aware columns would collapse to
        // a zero-width slot) — must step by the *same* number of columns. That is what proves
        // the indent does not widen by its ancestor's glyph. (What the saved cells buy the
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
            // One guide column per ancestor, the root included (the run tree's `depth - 1`
            // does not hold here) — the invariant `PeekLine::guides` documents.
            for (depth, pl) in chain(steps).iter().enumerate() {
                assert_eq!(pl.guides.len(), depth, "{pl:?}");
            }
        }
    }

    #[test]
    fn peek_rail_st_holds_one_column_across_mixed_icon_widths() {
        // On the narrowed peek: the OUT/TOOK/ST rail is right-flushed, so the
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

        // The saved cells land in the label. Render the *same* deepest row through the
        // gutter an icon-aware mini-tree would draw (the 🔒 root's 1-cell icon pad, then a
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
        // `Repeat`'s icon is a bare width-2 emoji, so a `times` row must read
        // `🌀 times 1/3` on all three surfaces that share [`kind_glyph`] — the run tree's
        // [`gutter`], the service-view activity peek, and `afkd trace`'s [`render_offline`] dump —
        // with the rail still flush beside its width-2 (`🚀`/`🤖`) and text-forced width-1 (`⚙︎`)
        // siblings. The loop is deliberately left **open** on its first pass, which is the state
        // that matters: the one row a service shows for the better part of an hour.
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
            .find(|pl| pl.rail.kind == NodeKind::Repeat)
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

    // --- Node-scoped log bodies under an expanded leaf (ADR-0068) ---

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
    fn with_bodies_shows_only_a_failed_or_expanded_leafs_own_lines() {
        // ADR-0068: a leaf that failed shows its body unasked, past five lines elided to a
        // `More` row; an `Ok` leaf shows its body only once expanded; a container never gets
        // one (it expands to children); and a line tagged with another node never bleeds in.
        let body = |rows: Vec<TreeVisibleRow>| -> Vec<String> {
            rows.into_iter()
                .map(|row| match row {
                    TreeVisibleRow::Node(n) => format!("node {}", n.id),
                    TreeVisibleRow::Body(b) => match b.kind {
                        BodyKind::Line(text) => format!("  {}: {text}", b.node),
                        BodyKind::More(n) => format!("  {}: +{n}", b.node),
                    },
                })
                .collect()
        };
        let mut failed = TraceTree::default();
        failed.apply(opened(1, None, "tools/bcx"));
        failed.apply(closed(1, EngineNodeStatus::Failed));
        let mut lines: Vec<(Option<u64>, String)> =
            (0..7).map(|i| (Some(1), format!("错误 {i}"))).collect();
        lines.push((Some(2), "other node".into()));
        let lines: Vec<(Option<u64>, &str)> = lines.iter().map(|(n, t)| (*n, t.as_str())).collect();
        assert_eq!(
            body(with_bodies(
                flatten(&failed, &none(), None),
                &ring_of(&lines),
                &no_bodies()
            )),
            [
                "node 1",
                "  1: 错误 0",
                "  1: 错误 1",
                "  1: 错误 2",
                "  1: 错误 3",
                "  1: 错误 4",
                "  1: +2",
            ],
            "a failed leaf"
        );

        let mut ok = TraceTree::default();
        ok.apply(opened_kind(1, None, NodeKind::Workflow, "wf"));
        ok.apply(opened(2, Some(1), "ok-leaf"));
        ok.apply(closed(2, EngineNodeStatus::Ok));
        let ring = ring_of(&[(Some(1), "wf line"), (Some(2), "leaf line")]);
        for (case, expanded, want) in [
            ("nothing expanded", no_bodies(), vec!["node 1", "node 2"]),
            (
                "the ok leaf expanded",
                BTreeSet::from([2]),
                vec!["node 1", "node 2", "  2: leaf line"],
            ),
            (
                "the container expanded",
                BTreeSet::from([1]),
                vec!["node 1", "node 2"],
            ),
        ] {
            let rows = with_bodies(flatten(&ok, &none(), None), &ring, &expanded);
            assert_eq!(body(rows), want, "{case}");
        }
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
}
