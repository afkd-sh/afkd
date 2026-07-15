//! **Pure** run-tree view layout (ADR-0068): a [`DashboardModel`] in the tree view
//! (plus the viewport height, passed as data) → a neutral [`TreeView`] of collapsible
//! [`TreeRow`]s the shell turns into styled terminal widgets.
//!
//! No TTY and **no rendering-toolkit types** (the pure-core boundary the whole
//! module upholds, ADR-0025): the flatten, the collapse rollup, the
//! per-kind icon and per-status glyph maps, the OUT/TOOK/ST metadata rail (ADR-0068), and
//! the cursor-anchored viewport window are plain data over a service's
//! [`TraceTree`](crate::tracetree::TraceTree) and the
//! [`UiState`](crate::model::UiState)'s node-id collapse set + cursor, so the whole thing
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

use std::collections::BTreeSet;
use std::time::Duration;

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, OutSize};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::layout::{
    TREE_CHEVRON_COLLAPSED, TREE_CHEVRON_EXPANDED, TREE_CONNECTOR_LAST, TREE_CONNECTOR_MID,
    TREE_GUIDE_BAR, TREE_GUIDE_BLANK,
};
use crate::model::DashboardModel;
use crate::tracetree::{Node, NodeStatus, TraceTree};

/// The rail's fixed cell widths (ADR-0068): the format `{out:>7}  {took:>6}  {st:1}` is
/// **18** rendered cells (7 + 2 + 6 + 2 + 1).
const RAIL_OUT_W: usize = 7;
const RAIL_TOOK_W: usize = 6;
const RAIL_ST_W: usize = 1;
/// The two-space gap between adjacent rail cells.
const RAIL_GAP: usize = 2;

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
pub fn tree_view(
    model: &DashboardModel,
    viewport: usize,
    now: StampTime,
    pane_w: usize,
) -> Option<TreeView> {
    let card = model.tree_card()?;
    let rows = model.tree_rows();
    let total = rows.len();
    let viewport = viewport.max(1);
    // The cursor's row (each row carries `selected == id == cursor`); the top of the tree
    // when the cursor is gone (fell out of the visible set).
    let cursor_row = rows.iter().position(|r| r.selected).unwrap_or(0);
    let top = window(total, cursor_row, viewport, model.tree_scroll_top());
    let mut visible = rows[top..(top + viewport).min(total)].to_vec();
    let (show_out, show_took) = tree_columns(pane_w);
    for row in &mut visible {
        row.out_cell = if show_out {
            format!("{:>RAIL_OUT_W$}", out_content(row))
        } else {
            String::new()
        };
        row.took_cell = if show_took {
            format!("{:>RAIL_TOOK_W$}", took_content(row, now))
        } else {
            String::new()
        };
        // The label's remaining room is the pane minus the drawn gutter minus the rail
        // (right-flushed). Both the budget here and the shell's drawn gutter read the one
        // `gutter(row)` string, so the two can never drift.
        let rail_w = rail_width(&row.out_cell, &row.took_cell);
        let gutter_w = UnicodeWidthStr::width(gutter(row).as_str());
        let budget = pane_w.saturating_sub(gutter_w + rail_w).max(1);
        row.label = truncate_width(&row.label, budget);
    }
    let title = format!("afkd › {} · {}", card.name, card.badge.label());
    Some(TreeView {
        title,
        rows: visible,
        footer: footer(),
    })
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

/// The `OUT` cell **content** for a row (unpadded, ADR-0068): a running node has no known
/// output yet (empty); otherwise by kind — `Workflow`/`Agent` show `$x.xx` cost (`─` when
/// unmeasured), `Cmd`/`Tool` show `N ln`/`N B`, an `Fs` edit shows its `+N −N` diff (a
/// U+2212 minus, matching the mock), everything else `─`.
pub(crate) fn out_content(row: &TreeRow) -> String {
    if row.status == NodeStatus::Running {
        return String::new();
    }
    match row.kind {
        NodeKind::Workflow | NodeKind::Agent => row
            .cost
            .map(|c| format!("${c:.2}"))
            .unwrap_or_else(|| "─".to_string()),
        NodeKind::Cmd | NodeKind::Tool => match row.out {
            Some(OutSize::Lines(n)) => format!("{n} ln"),
            Some(OutSize::Bytes(n)) => format!("{n} B"),
            _ => "─".to_string(),
        },
        NodeKind::Fs => match row.out {
            Some(OutSize::Diff { added, removed }) => format!("+{added} −{removed}"),
            _ => "─".to_string(),
        },
        _ => "─".to_string(),
    }
}

/// The `TOOK` cell **content** for a row (unpadded, ADR-0068). A **running** node ticks:
/// its span is `now − at` (never negative — [`civil_delta_ms`] saturates), so a redraw
/// advances it. A closed `Workflow`/`Agent`/`Cmd`/`Tool` shows its engine-measured
/// `elapsed_ms`. An `Unknown` node (abandoned by loss — never closed, `elapsed_ms == 0`)
/// reads `─` rather than a false `0.0s`; every other case is `─`.
pub(crate) fn took_content(row: &TreeRow, now: StampTime) -> String {
    match row.status {
        NodeStatus::Running => format_took(Duration::from_millis(civil_delta_ms(now, row.at))),
        NodeStatus::Unknown => "─".to_string(),
        _ => match row.kind {
            NodeKind::Workflow | NodeKind::Agent | NodeKind::Cmd | NodeKind::Tool => {
                format_took(Duration::from_millis(row.elapsed_ms))
            }
            _ => "─".to_string(),
        },
    }
}

/// The rail's duration formatter (ADR-0068) — a **fourth**, deliberately distinct from the
/// three that already diverge (`logview::format_elapsed` clock-form `MM:SS`,
/// `layout::format_elapsed` word-form, `narrate::format_duration` two-decimal): none emits
/// the mock's zero-padded, one-decimal shape, so collapsing them would break a caller.
/// Under a minute → `{:.1}s` (`0.0s`, `47.2s`); under an hour → `{m}m{s:02}s` (`2m04s`,
/// `12m22s`); an hour or more → `{h}h{m:02}m`, the minimal tier that keeps the `:>6` column
/// from overflowing on a multi-hour run.
pub(crate) fn format_took(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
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

/// The row's gutter — the guides + connector + chevron + kind icon + trailing space the
/// shell draws *before* the label.
pub(crate) fn gutter(row: &TreeRow) -> String {
    let mut s = String::new();
    for &bar in &row.guides {
        s.push_str(if bar {
            TREE_GUIDE_BAR
        } else {
            TREE_GUIDE_BLANK
        });
    }
    s.push_str(match row.connector {
        Connector::Mid => TREE_CONNECTOR_MID,
        Connector::Last => TREE_CONNECTOR_LAST,
        Connector::None => "",
    });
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
        // on an Fs edit, and `─` for a kind the rail has no size for.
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

        // A kind with no rail size reads the em-dash placeholder.
        assert_eq!(out_content(&row(NodeKind::Sandbox, NodeStatus::Ok)), "─");
        // An unmeasured cost / missing size also falls back to `─`.
        assert_eq!(out_content(&row(NodeKind::Agent, NodeStatus::Ok)), "─");
        assert_eq!(out_content(&row(NodeKind::Cmd, NodeStatus::Ok)), "─");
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
            "1m05s",
            "the ticking TOOK is elapsed-driven, not a frozen value"
        );
        // No fabricated `ln` leaks into the OUT while running.
        assert!(!out_content(&running).contains("ln"));
    }

    #[test]
    fn an_unknown_node_reads_dashes_not_a_false_zero() {
        // A loss-abandoned `Unknown` node never closed
        // (`elapsed_ms == 0`, `out == None`), so it reads `─`/`─`, not a false `0.0s`.
        let unknown = row(NodeKind::Cmd, NodeStatus::Unknown);
        assert_eq!(out_content(&unknown), "─");
        assert_eq!(took_content(&unknown, stamp()), "─");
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
        // Under a minute → one decimal; under an hour → zero-padded `MmSSs`; an hour or more
        // → `HhMMm` — the three tiers, all fitting the `:>6` column.
        assert_eq!(format_took(Duration::from_millis(0)), "0.0s");
        assert_eq!(format_took(Duration::from_millis(47_200)), "47.2s");
        assert_eq!(format_took(Duration::from_secs(124)), "2m04s");
        assert_eq!(format_took(Duration::from_secs(742)), "12m22s");
        assert_eq!(format_took(Duration::from_secs(3_600)), "1h00m");
        assert_eq!(format_took(Duration::from_secs(3_900)), "1h05m");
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
