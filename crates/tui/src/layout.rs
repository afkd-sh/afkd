//! **Pure** dashboard layout: a [`DashboardModel`] (plus the current instant,
//! passed as data) → a neutral [`ListView`] the shell turns into `ratatui` widgets
//! (ADR-0025).
//!
//! No TTY, no clock, and **no `ratatui` types**: `now` arrives as a parameter so
//! uptime/elapsed are plain arithmetic, and the result is a framework-agnostic value
//! (header string, a [`Row`] per service, footer string). The shell ([`shell`]) is
//! the lone module that maps this into a `ratatui` `Table`; keeping the layout
//! neutral preserves the ADR-0024 boundary (the pure core is unit-tested without a
//! terminal *and* without the render crate).
//!
//! [`shell`]: crate::shell

use std::ops::Range;
use std::time::{Duration, Instant};

use crate::keys::{act, Keys};
use crate::legend::{Hint, HELP_LABEL};
use crate::model::{
    Badge, CardModel, DashboardModel, Filter, HostLoad, RunState, VisibleRow, PACKAGE_SEP,
    PEEK_EMPTY,
};
use crate::tracetree::NodeStatus;
use crate::treeview::{Connector, Guide};

/// One column of the list body. The **single** vocabulary the shell projects into a
/// header label, a width `Constraint`, a body cell, and the flex arithmetic — so a
/// column the table lays out and a column the arithmetic budgets for can never be
/// different sets. `COLUMN_ORDER` is the render order; the shell decides which columns
/// are visible at a given terminal width (`visible_columns`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Column {
    /// The service name (plus its reconcile sigil): the lone column with no named reserve —
    /// content-fit below the shell's stretch floor, and the flex sink that takes the whole
    /// leftover width at and above it (ADR-0070 §6, as amended).
    Service,
    /// The service's [`Badge`] glyph + state word.
    State,
    /// The trigger·cadence label.
    Trigger,
    /// The row's **last activity**: the age since the service last emitted observable output
    /// — a child/log line or a trace event (ADR-0030) — as one number (`1m 30s`). The
    /// in-flight run's elapsed no longer folds in here: it rides the `▶ Busy` badge (the
    /// [`RowKind::Service`] `elapsed` field) so this cell carries the age alone. A running or a
    /// parked row shows its last-output age alike; a **never-active** row is blank. A group
    /// header rolls up to its most-recent member's age. Rendered by [`liveness_cell`] via the
    /// shared two-unit [`format_elapsed`] (secs below the hour, dropped above it).
    Liveness,
    /// The fixed next-run / next-check countdown of a **parked** (Idle) service — a bare
    /// two-unit duration, identical in form for a scheduler and a poller (ADR-0070). Blank in
    /// every other case (running, stopped, crashed, no-schedule idle, group header): the
    /// complement of the `▶ Busy {elapsed}` badge (the [`RowKind::Service`] `elapsed` field), so
    /// a row shows a countdown xor a running elapsed.
    Next,
}

/// The list columns in render order — the one source the header, the widths, the row
/// cells, and the flex arithmetic all read (through the shell's `visible_columns`).
pub(crate) const COLUMN_ORDER: [Column; 5] = [
    Column::Service,
    Column::State,
    Column::Trigger,
    Column::Liveness,
    Column::Next,
];

/// The tree connector prefixing a **non-last** visible group member's name (`├─ `,
/// ADR-0066) — three display cells, part of the measured Service cell.
pub(crate) const TREE_CONNECTOR_MID: &str = "├─ ";

/// The tree connector prefixing the **last** visible group member's name (`└─ `,
/// ADR-0066) — three display cells, part of the measured Service cell.
pub(crate) const TREE_CONNECTOR_LAST: &str = "└─ ";

/// The chevron marking a **collapsed** tree row (`⊞`, ADR-0066): its subtree hidden.
/// Shared by the list view's group headers and the run-tree view (ADR-0068) so the two
/// trees can never drift. A squared plus/minus (not a triangle) — see the [`group_row_label`]
/// note at the use site: the collapsed `▸` would collide with the `▶` running-state glyph.
/// EAW=Neutral/width 1 under the pinned `unicode-width` 0.2.0.
pub(crate) const TREE_CHEVRON_COLLAPSED: &str = "⊞";

/// The chevron marking an **expanded** tree row (`⊟`, ADR-0066): its subtree shown. The
/// sibling of [`TREE_CHEVRON_COLLAPSED`], shared by both trees.
pub(crate) const TREE_CHEVRON_EXPANDED: &str = "⊟";

/// The indent a **top-level** (bare, un-namespaced) list row spends before its icon **in the
/// grouped tree**: the chevron lead-in a group header spends before *its* icon (`⊟`/`⊞` + a
/// space, two cells), rendered as pure blank because a top-level service has no subtree to
/// collapse. Keeping the two widths equal is what puts an ungrouped service's 🔹 in the same
/// column as a group's 📜, so every top-of-hierarchy icon shares one column; a grouped member
/// then sits one step in at its 3-cell connector. Pinned to the chevron width by
/// `the_tree_consts_measure_the_glyphs_they_reserve`.
///
/// It is a reservation against a glyph *another row* draws, so the **flat** overview — which
/// renders no group headers at all — spends none of it and flushes every row to column 0. That
/// choice is read from the view flag in exactly one place, [`top_level_lead`].
pub(crate) const TREE_TOP_LEVEL_INDENT: &str = "  ";

/// The lead a **top-level** list row spends before its icon, keyed on the view: nothing in the
/// flat overview, [`TREE_TOP_LEVEL_INDENT`] in the grouped tree. The two spellings differ
/// because the indent is an *alignment reservation* against the group headers' chevron column
/// (ADR-0066 amendment 2026-07-15) — flat view draws no group header, so there is no column to
/// reserve and the row's icon sits under the `Service` header's own `S`.
///
/// One decision, one place: both the row ([`list_view`]'s `VisibleRow::Service` arm) and its
/// activity peek ([`peek_gutter`]'s `lead`) read it, so a row and the peek hanging off it can
/// never disagree. Keyed on the **view**, never on the content: a grouped board whose services
/// all happen to be un-namespaced still spends the lead-in.
pub(crate) fn top_level_lead(model: &DashboardModel) -> &'static str {
    if model.is_flat() {
        ""
    } else {
        TREE_TOP_LEVEL_INDENT
    }
}

/// A nested-guide **bar** prefixing a tree row whose ancestor still has a sibling
/// below it (`│  `, ADR-0068) — three display cells, matching a connector's width so the
/// columns line up. Production paints every guide column through
/// [`Guide`](crate::treeview::Guide) (a glyph + padding to a per-column width), so this const
/// is now the guard/render tests' anchor for the fixed-width spelling — a guard test pins the
/// painted column to it.
#[cfg(test)]
pub(crate) const TREE_GUIDE_BAR: &str = "│  ";

/// The continuation glyph itself, without the padding a fixed-width guide column spends after
/// it — what a **variable-width** guide column draws before padding out to its own width
/// ([`Guide`](crate::treeview::Guide)). Pinned to `TREE_GUIDE_BAR` by
/// `the_tree_consts_measure_the_glyphs_they_reserve`.
pub(crate) const TREE_GUIDE_BAR_GLYPH: char = '│';

/// A nested-guide **blank** prefixing a tree row whose ancestor was the last of its
/// siblings (three spaces, ADR-0068) — three display cells, the sibling of
/// `TREE_GUIDE_BAR`, and like it the tests' anchor for the painted column's spelling.
#[cfg(test)]
pub(crate) const TREE_GUIDE_BLANK: &str = "   ";

/// The display width both guide glyphs paint — the run tree's fixed guide column
/// ([`Guide`](crate::treeview::Guide)). Pinned to the glyphs themselves by
/// `the_tree_consts_measure_the_glyphs_they_reserve`, so the measured column and the painted one
/// cannot drift.
pub(crate) const TREE_GUIDE_W: usize = 3;

/// The service-view peek's per-level indent: **two spaces**, no box-drawing. The peek is a
/// linear ancestor chain plus one rolling leaf level, so connectors carried no information
/// there while costing the label three-plus cells a level — the peek's whole point is the
/// label. Contrast [`TREE_GUIDE_W`], the run tree's connector-width column, which stays.
pub(crate) const PEEK_INDENT_W: usize = 2;

/// The bar prefixing a run-tree **body** row — a leaf node's own output shown beneath it
/// (ADR-0068). A left one-eighth block `▏` then a space (`▏ `, two cells), drawn at the
/// leaf's content depth so it reads distinctly from the gutter's `│` guide columns (the two
/// must not read as one thing).
pub(crate) const TREE_BODY_BAR: &str = "▏ ";

/// Which edge a column's header and body cells flush to — the fourth projection of the
/// [`Column`] vocabulary, beside the label, the width and the body cell. Vendor-blind
/// (ADR-0024): the shell maps it onto `ratatui::layout::Alignment` (`shell::column_alignment`)
/// exactly where it maps the width onto a `Constraint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Right,
}

impl Column {
    /// The header label for this column. The shell aligns the body cells under these.
    ///
    /// **Casing rule (ADR-0032).** Column headers are *labels*, so they are **Title
    /// Case** (`State`/`Service`/…) — the k9s/lazygit convention. Status *state words*
    /// (see [`Badge::label`](crate::model::Badge::label)) and
    /// the header/footer run-state words (see [`list_view`]) are likewise capitalized, since
    /// each is a named status *value*. Only connector prose, the keybinding hints, the brand
    /// `afkd`, and the spelled `orphan` config-state word (help/info) stay
    /// lowercase.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Column::State => "State",
            Column::Service => "Service",
            Column::Trigger => "Trigger",
            Column::Liveness => "Last Activity",
            Column::Next => "Next Run",
        }
    }

    /// The edge this column's header and body cells flush to. A **duration** column flushes
    /// **right** so its magnitudes stack on one screen column — a `12s` and a `365d 23h` end
    /// where each other ends instead of starting where each other starts — exactly as the run
    /// tree's `TOOK` rail cell already does (`treeview::RAIL_TOOK_W`). Everything else is text
    /// (an identity, a state word, a config label) and reads left.
    ///
    /// Spelled per variant, with no `_` arm, so a new column has to choose an edge rather than
    /// inherit one. Pinned by `every_column_declares_its_edge`.
    pub(crate) fn align(self) -> Align {
        match self {
            Column::Liveness | Column::Next => Align::Right,
            Column::Service | Column::State | Column::Trigger => Align::Left,
        }
    }
}

/// One rendered service row: the per-cell strings the shell drops into a `ratatui`
/// `Row`, plus the [`Badge`] — the single source for the `state` cell: the shell
/// derives the glyph/label (via [`Badge::glyph`]/[`Badge::label`]) and styles from
/// it, with no duplicated strings to drift. The default is the blank [`RowKind::Spacer`]: every
/// cell empty, no range, no dim.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    /// The service cell: `<icon> <name>` prefixed by the tree connector (a group header
    /// leads it with the collapse chevron + [`group_icon`]). Under a group header the name
    /// is the **leaf** — the header already spells the package out ([`NameStyle`]).
    pub service: String,
    /// The **fully qualified** service name (`package.leaf`), carried alongside
    /// [`service`](Self::service) so selection, control dispatch, run-dir paths and every
    /// `name ==` match read the identity, never the displayed leaf — and so none of them has
    /// to split the connector + variable-width icon back off the composed cell.
    /// For a **group header** it is the package (`selfdev`), which is likewise its identity
    /// and likewise not the whole cell (the cell leads it with the chevron and icon):
    /// `selected_targets` and every operator key read the group from here, so none has to
    /// strip those back off a rendered cell. Empty for a peek sub-row.
    pub name: String,
    /// The byte range, inside [`service`](Self::service), that the **displayed** name occupies
    /// — `lunchbox.digest` on a qualified row, `digest` on a leaf one, a group header's own
    /// label segment, empty (`0..0`) for a peek, which names nothing. A multi-copy family's
    /// ` ×N` count follows the name and lies outside the range. Computed *by
    /// construction* from the composed prefix's length, never by searching the cell, so it
    /// always lands on a char boundary and can never mistake text inside a user-supplied icon
    /// for the name — the same objection [`name`](Self::name) records against re-deriving an
    /// identity from a composed cell.
    pub name_range: Range<usize>,
    /// The trigger·cadence label.
    pub trigger: String,
    /// The `Last Activity` cell (ADR-0030): the age since the service last emitted observable
    /// output — `1m 30s` — for a running or a parked service alike; never-active → empty. The
    /// in-flight run's elapsed no longer folds in here — it rides the `▶ Busy` badge (the
    /// [`RowKind::Service`] `elapsed` field), so this cell carries one number. A group header carries its
    /// most-recent member's age. Pre-rendered from the card's `last_activity_at` anchor against
    /// the front-end clock (the shared [`format_elapsed`] shape), ticking for free off the
    /// heartbeat; a peek sub-row is blank.
    pub liveness: String,
    /// Whether this row's [`liveness`](Self::liveness) age is **stale** — the service (or a
    /// group's most-recent member) last emitted more than [`ACTIVITY_FRESH_WINDOW`] before the
    /// render `now`, so the shell dims the cell and lets it recede while a fresh one keeps full
    /// weight (ADR-0030). Minted together with the age in the one [`liveness_cell`] seam, so it
    /// cannot drift from the text; always `false` for a blank cell (never-active, in-flight with
    /// an open leaf, or a peek sub-row — no age ⇒ no emphasis, never dimmed). Rides the heartbeat
    /// `now` exactly like the age text, so it flips as the clock crosses the window.
    pub liveness_stale: bool,
    /// The `next` cell: the countdown to a **parked** (Idle) service's next run /
    /// next check (ADR-0070), a bare two-unit duration, empty in every other case. The
    /// complement of the `▶ Busy {elapsed}` badge (the [`RowKind::Service`] `elapsed` field) — a
    /// row is either running (a badge elapsed, no Next) or parked (Next, no elapsed) — so a
    /// countdown and a running elapsed never both show. Pre-rendered from the card's local
    /// `next_run_at` deadline against the front-end clock.
    pub next: String,
    /// Whether this row's [`next`](Self::next) countdown is **far off** — the run is more than
    /// [`NEXT_SOON_WINDOW`] out from the render `now`, so the shell dims the cell and lets it
    /// recede while an imminent one keeps full weight (mirroring
    /// [`liveness_stale`](Self::liveness_stale) on the FUTURE side). Minted together with the text
    /// in the one [`next_cell`] seam, so it cannot drift from the countdown; always `false` for a
    /// blank cell (no countdown ⇒ no emphasis, never dimmed — a group header, peek sub-row, or
    /// no-schedule service). Rides the heartbeat `now` exactly like the countdown, so it flips as
    /// the clock crosses the window.
    pub next_far: bool,
    /// What kind of row this is (ADR-0066): a service row carries its [`Badge`] and orphan
    /// flag for the shell's styling; a group header carries only its collapse state. A
    /// group row leaves every string cell above empty except [`service`](Self::service)
    /// (chevron + icon + name).
    pub kind: RowKind,
}

/// Which kind of tree row a [`Row`] is (ADR-0066), holding the per-kind data the shell
/// styles from. A [`Service`](RowKind::Service) row keeps the [`Badge`] (the single
/// source for its `state` cell) and the ADR-0028 orphan flag; a [`Group`](RowKind::Group)
/// header carries its collapse state plus whether any member is crashed (its `state` cell is
/// empty unless crashed, and its whole line takes the neutral row style, no badge tint).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RowKind {
    /// A service row: its state badge and whether it is an orphan (removed from config but
    /// still running — a 🪦 marker beside the status diamond) or stale (its definition drifted
    /// across a reload but is still running — a 🕸️ marker beside the diamond). The marker is
    /// composed into `row.service` by [`service_row`]; the shell renders the cell verbatim.
    Service {
        /// The badge this row carries, for the shell's styling.
        badge: Badge,
        /// Whether the service was removed from the config but is still running (ADR-0028).
        orphan: bool,
        /// Whether the service's definition drifted across a reload but is still running on
        /// the old recipe (ADR-0028) — the 🕸️ stale marker, staged for the operator's `r`.
        stale: bool,
        /// A busy **family**'s `(busy, copies)` share, shown between the label and the elapsed
        /// as `▶ Busy 2/3 4m 10s` (ADR-0047 #8, as amended 2026-10-20). `Some` only when the
        /// row is a multi-copy family and its folded badge is `Busy`; every single service
        /// carries `None` and renders exactly as before.
        busy: Option<(usize, usize)>,
        /// The state's elapsed time, appended to the badge as `{label} {elapsed}` (ADR-0030).
        /// `Some` for three badges, each from its own clock: a live `Busy` run from
        /// `in_flight_since` (the in-flight run's age), and a transitional `Starting`/`Stopping`
        /// from `state_entered_at` (the dwell time in that state). Every other badge, and an
        /// idle card, carries `None`. All read the front-end clock, so the value ticks off the
        /// heartbeat exactly like the `Last Activity` age — rendered next to the badge now,
        /// never in the age cell.
        elapsed: Option<String>,
    },
    /// A group header row: whether the group is collapsed (its members hidden) and whether
    /// any member is crashed (the `✕ Crashed` badge, the one state a group surfaces — the
    /// crash must survive a collapse, ADR-0064).
    Group {
        /// Whether the group is collapsed.
        collapsed: bool,
        /// Whether any member is crashed — the shell renders the `✕ Crashed` badge in the
        /// group's `State` cell when set, and nothing there otherwise (no busy/idle/stopped
        /// aggregate). The whole line keeps the neutral group style regardless.
        crashed: bool,
    },
    /// A **non-selectable** activity-peek row (the service-tree third expand level): a single
    /// dim, indented line of recent trace/narration shown beneath an expanded service. It
    /// carries no badge, no orphan sigil, and is never the selected row — the shell renders its
    /// [`service`](Row::service) cell (gutter + width-truncated text) dim and leaves every other
    /// cell empty.
    Peek {
        /// The peek node's status, or `None` for the `empty` placeholder (an expanded service
        /// with no captured activity). `None` is the placeholder case — the shell renders it
        /// dim+**italic** (an absence) and paints no rail; `Some(status)` is a real activity
        /// line, dim only, whose right-flushed ST glyph the shell hues via the tree's shared
        /// `status_cell`/`status_style` (the peek and tree cannot drift into two colour maps).
        status: Option<NodeStatus>,
    },
    /// The **non-selectable** blank row separating the service tree from the `Queues`
    /// section ([`VisibleRow::Spacer`](crate::model::VisibleRow::Spacer)). Every cell is
    /// empty — it measures 0 in the `Service` column, so the column never reflows for it —
    /// and it takes the neutral unselected row style, as the peek and header arms do.
    #[default]
    Spacer,
    /// The **non-selectable** `Queues` section header row: the five [`QueueColumn`] labels,
    /// composed into [`service`](Row::service) by [`queue_header_line`]. Every other cell is
    /// empty — the line escapes the grid like a lane row's, and the shell paints it bold
    /// (`shell::render_queue_rows`).
    QueuesHeader,
    /// A **queue lane** row: the whole composed line — identity cell, bar, the three numbers
    /// and the pips — lives in [`service`](Row::service), with
    /// [`name_range`](Row::name_range) addressing exactly the lane name inside it.
    ///
    /// The line cannot live in a table cell — a ratatui `Table` cell clips to its column — so
    /// it takes the same escape the activity peek takes: the shell overpaints it across the
    /// list's full content width (`shell::render_queue_rows`), one column further left than the
    /// peek's rail.
    Queue {
        /// The lane's live capacity — the number `h`/`l` compute their absolute target
        /// from, carried so a render surface can read it without re-parsing the line.
        /// `None` ⇒ no member of the lane reported one.
        capacity: Option<u32>,
        /// Where the `Usage` field's runs sit inside [`service`](Row::service), so the shell
        /// can hue the held cells, the free cells, the fence and the waiting pips without
        /// scanning the rendered line for `▮`/`▯`/`╎`/`∙` — the same objection
        /// [`name_range`](Row::name_range) records. Composed by [`queue_lane_line`].
        usage: UsageRanges,
    },
}

/// The byte ranges, inside a lane row's composed line, of the four runs its `Usage` field
/// paints: the held cells, the free cells, the fence, and the waiting pips. Composed by
/// construction ([`queue_lane_line`]), never searched for — a lane name is user-supplied and
/// could spell `▮` or `╎` itself, the objection [`Row::name_range`] already records against
/// re-deriving structure from rendered text.
///
/// The four runs are **contiguous** and always in ascending order: the field is laid
/// `bar | fence | pips` left to right with nothing between them, which is what
/// [`crate::shell::styled_partition`] requires of them. An **absent** run — the free cells of a
/// saturated lane, the fence and pips of a lane nobody waits on, the held and free cells of a
/// lane that draws no bar at all ([`queue_bar_cells`]) — is an **empty** range at the field's
/// own offset, so a `get` on it always lands and never panics. `fence` covers whichever door
/// spelling was composed ([`QUEUE_FENCE`] after a bar, [`QUEUE_FENCE_LEAD`] opening the field),
/// and a bar-less lane nobody waits on has all four empty at that offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRanges {
    /// The `▮` run: the runs holding the lane.
    pub held: Range<usize>,
    /// The `▯` run, its own [`queue_overflow_mark`] included: the lane's free capacity and
    /// the count of the ones the field had no room to draw.
    pub free: Range<usize>,
    /// The lane's door — [`QUEUE_FENCE`] after a bar, [`QUEUE_FENCE_LEAD`] when it opens the
    /// field — drawn only when somebody stands outside it. It belongs to neither run, which is
    /// what stops two marks in one row reading as one.
    pub fence: Range<usize>,
    /// The `∙` run, its own [`queue_overflow_mark`] included: the runs standing outside the
    /// lane's door.
    pub waiting: Range<usize>,
}

/// The typed data behind the `afkd top` title bar (ADR-0025 header), split into two
/// clusters the shell right-flushes: **identity/health** on the left
/// (`afkd <version> · [top <client> · ]<dot> <state> <elapsed> · <N up> [· <M down>]`) and
/// **telemetry** on the right (`<tok> tok · $<cost> [· <target>]`). Held as data — not a
/// preformatted string — so [`plan_header`] can measure the drawn spans, shed whole segments
/// on a narrow pane, and land the right cluster on the pane edge exactly.
#[derive(Debug, Clone, PartialEq)]
pub struct HeaderView {
    /// The daemon's version (`afkd <version> · `), from the wire under `afkd top`, the local
    /// build otherwise.
    pub version: String,
    /// The rendering client's own version, present **only on skew** (`Some(client)` when it
    /// differs from [`version`](Self::version)); the shell paints it as a dim `top <ver> · `
    /// segment right after the version.
    pub top_version: Option<String>,
    /// The state dot glyph (`●` for Running; while quitting it **is**
    /// [`Badge::Stopping`]'s own glyph, sourced from it rather than copied, so the header's
    /// drain look cannot drift from the list badge's). Measured with the same
    /// `unicode_width` the shell draws so the pad math sees the real width. The shell tints
    /// it via `header_accent_style`.
    pub dot: char,
    /// The state word's **own** elapsed, glued to it so `● Running 9h 7m` reads "running
    /// for 9h 7m" and `■ Quitting 3s` reads "quitting for 3s". Each state names the anchor
    /// it is measured from — `Running` the daemon's `up_since`, `Quitting` the drain's
    /// start ([`RunState::Quitting::since`](crate::model::RunState::Quitting::since)) — so
    /// the word and the number can never disagree. Both come out of the one `match` in
    /// [`list_view`], through the shared [`format_elapsed`].
    pub elapsed: String,
    /// The run-state word (see [`dot`](Self::dot)).
    pub state_word: &'static str,
    /// The alive/total health, or the drain count while quitting.
    pub status: HeaderStatus,
    /// Session tokens, already magnitude-formatted (`format_tokens` → `"15.8M"`).
    pub tokens: String,
    /// Session cost in dollars; [`plan_header`] formats it `"${:.2}"`.
    pub cost: f64,
    /// The endpoint to name (`Some(ip:port)`), or `None` for the hidden default socket.
    pub target: Option<String>,
}

/// The left cluster's health slot: an alive/total tally while running, or the
/// in-flight drain count while quitting. `M down` (`total − alive`) renders only when nonzero,
/// so a healthy run reads a calm `13 up`; a narrow pane can collapse the tally back to
/// `alive/total up` (the last telemetry shed step).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderStatus {
    /// Running: `<alive> up [· <M down>]`, collapsing to `<alive>/<total> up`.
    Counts {
        /// Live services (the `Badge::is_alive` tally) — the `<N> up` count.
        alive: usize,
        /// All configured services — the `/total` denominator (and `total − alive` = `down`).
        total: usize,
    },
    /// Quitting: `Quitting <elapsed>` with an optional ` (<n> busy)` suffix riding the label,
    /// suppressed at `n == 0` (mirroring the `M down`-nonzero rule) — no health tally, no `·`.
    Draining(usize),
}

/// The resolved title-bar layout the shell paints span-for-span: an identity prefix (plain),
/// an optional skew segment (dim), the accent-tinted state dot, the left rest (plain while
/// running, accent-tinted while quitting), a measured pad, and the plain right telemetry
/// cluster. Every field is a drawn glyph or string, so the widths [`plan_header`] measured
/// equal the widths the shell draws (the `tree_row_line` discipline — measure the very spans
/// you draw).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderPlan {
    /// `afkd <version> · ` — the always-present identity prefix (plain).
    pub prefix: String,
    /// `top <client> · ` on skew, else `None` (dim `skew_style`).
    pub skew: Option<String>,
    /// The state dot glyph (accent-tinted).
    pub dot: char,
    /// ` <state> <elapsed> · <N up> [· <M down>]` — leading space; plain while running,
    /// accent-tinted end to end while quitting (the drain segment reads as one run).
    pub left_rest: String,
    /// The spaces between the two clusters (≥ [`HEADER_MIN_GAP`] when both fit; the clusters
    /// collide — triggering a shed — when the pad would drop below it).
    pub pad: usize,
    /// `<tok> tok · $<cost> [· <target>]` — the right cluster after shedding (plain).
    pub right: String,
}

/// The minimum gap between the two header clusters: they "collide" (triggering the next shed
/// step) when the pad would drop below one space.
pub(crate) const HEADER_MIN_GAP: usize = 1;

/// Plan the split title bar at `width`: assemble both clusters, then shed whole telemetry
/// segments — in order **tok → non-default target → cost → collapse `· M down`** — until the
/// left cluster, a [`HEADER_MIN_GAP`], and the right cluster fit, or the ladder is exhausted
/// (the irreducible identity + state + `N up` core, left to clip at the edge — "identity
/// last"). The pad is `width − left − right`, so the shell's right cluster lands on the pane
/// edge exactly and cannot overwrite the left.
pub(crate) fn plan_header(h: &HeaderView, width: usize) -> HeaderPlan {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    let prefix = format!("afkd {} · ", h.version);
    let skew = h.top_version.as_ref().map(|c| format!("top {c} · "));
    // Fixed left width (prefix + skew + dot): only the status tail collapses (shed step 4),
    // so re-measure the left inside the loop where the tail can change.
    let fixed_left = UnicodeWidthStr::width(prefix.as_str())
        + skew.as_deref().map_or(0, UnicodeWidthStr::width)
        + UnicodeWidthChar::width(h.dot).unwrap_or(0);

    // Walk the shed ladder. Each level drops one more segment; level 4 additionally collapses
    // the `up`/`down` tally. We stop at the first level that fits (or the last, then clip).
    for level in 0..=4 {
        let left_rest = header_left_rest(h, level >= 4);
        let right = header_right(h, level);
        let left_w = fixed_left + UnicodeWidthStr::width(left_rest.as_str());
        let right_w = UnicodeWidthStr::width(right.as_str());
        if level == 4 || left_w + HEADER_MIN_GAP + right_w <= width {
            let pad = width.saturating_sub(left_w + right_w);
            return HeaderPlan {
                prefix,
                skew,
                dot: h.dot,
                left_rest,
                pad,
                right,
            };
        }
    }
    unreachable!("the shed loop returns at level 4")
}

/// The left cluster's rest (after the accent dot): ` <state> <elapsed> · <health>`, a leading
/// space so the dot span reads `<dot> <state>`. `collapsed` folds a `Counts` tally into
/// `<alive>/<total> up` (the last shed step); a `Draining` status ignores it.
fn header_left_rest(h: &HeaderView, collapsed: bool) -> String {
    let health = match h.status {
        HeaderStatus::Counts { alive, total } if collapsed => format!("{alive}/{total} up"),
        HeaderStatus::Counts { alive, total } => {
            let down = total - alive;
            if down > 0 {
                format!("{alive} up · {down} down")
            } else {
                format!("{alive} up")
            }
        }
        // The drain count rides the `Quitting <elapsed>` label as a compact suffix (no ` · `
        // health cluster), suppressed at zero like the `M down` slot.
        HeaderStatus::Draining(n) => {
            let suffix = if n > 0 {
                format!(" ({n} busy)")
            } else {
                String::new()
            };
            return format!(" {} {}{suffix}", h.state_word, h.elapsed);
        }
    };
    format!(" {} {} · {health}", h.state_word, h.elapsed)
}

/// The right telemetry cluster at a shed `level` (`0` = all present): the segments
/// `<tok> tok`, `$<cost>`, and the `<target>` (only when named), joined by ` · `. The ladder
/// drops `tok` at 1, the target at 2, `cost` at 3 (an empty cluster), then level 4 leaves the
/// right unchanged and collapses the left instead.
fn header_right(h: &HeaderView, level: usize) -> String {
    let mut segs: Vec<String> = Vec::new();
    if level < 1 {
        segs.push(format!("{} tok", h.tokens));
    }
    if level < 3 {
        segs.push(format!("${:.2}", h.cost));
    }
    if level < 2 {
        if let Some(addr) = &h.target {
            segs.push(addr.clone());
        }
    }
    segs.join(" · ")
}

/// One drawn run of the host-load strip: `lit` cells paint at **normal** weight, everything
/// else `DIM`. The shell maps that one bool onto a modifier and decides nothing else — in
/// particular it sets no colour, which is why the strip reads identically under `NO_COLOR`
/// (`docs/tui-style.md` §5: the grayscale ladder, never a threshold hue).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSpan {
    /// The drawn text — the very string the width was measured over.
    pub text: String,
    /// Whether this run paints at normal weight — each lane's **newest** trend cell and the
    /// value it produced, and nothing else — rather than dim.
    pub lit: bool,
}

/// The resolved host-load strip the shell paints span-for-span (ADR-0080): the row directly
/// under the title bar in the list view, `CPU ▃▃▃▄▃▃▃▃  38% · Mem ▅▅▅▅▅▅▅▅ 9.7G/16G · Net
/// ↓▇▅▃▂▂▂▂▂ 1.2M/s ↑▂▂▂▂▂▂▂▂  88k/s`, already sized and shed to fit the pane by
/// [`plan_load_strip`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadStrip {
    /// The drawn runs, in paint order — concatenating their text yields the whole line.
    pub spans: Vec<LoadSpan>,
}

/// How old a host-load reading may be at the render instant before the strip blanks: three
/// heartbeats (`shell::HEARTBEAT_CADENCE` is 1 s, and the daemon samples on that same
/// cadence), so two lost frames still render but a daemon that stopped sending does not
/// leave a frozen number looking live.
pub(crate) const STRIP_MAX_AGE: Duration = Duration::from_secs(3);

/// The strip's three segment labels (ADR-0080). They are **field labels**, not unit words —
/// each one precedes the reading it names — so they take Title Case like every other label on
/// this surface (ADR-0032), and `CPU` keeps its capitals throughout because it is an
/// initialism, not a word. Each const is the whole **drawn** run: the trailing space, and
/// `Net`'s `↓` (which is data, not label), are part of what the width arithmetic measures, so
/// [`trend_row`], [`shed_row`], the lane reader and the casing guard all agree on one string.
pub(crate) const LOAD_CPU_LABEL: &str = "CPU ";
pub(crate) const LOAD_MEM_LABEL: &str = "Mem ";
pub(crate) const LOAD_NET_LABEL: &str = "Net ↓";

/// Index `0` is the floor: a zero reading draws `▁`, never a blank, so a blank cell in a
/// lane means one thing only — no history yet.
const TREND_LADDER: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The narrowest a trend lane may be. Below four of these the whole trend group sheds at once:
/// a row where cpu has history and net does not is worse than a row with none.
const TREND_MIN_CELLS: usize = 6;

/// The deepest history any lane draws — and, so there is one number, the depth of the model's
/// ring ([`DashboardModel::set_host_load`](crate::model::DashboardModel::set_host_load)). A
/// wide terminal buys more history up to this: 256 cells is 4m16s of it, and the pane that
/// draws four such lanes is 1073 columns wide, so in practice the row always fills its pane.
/// Past that the lanes stop and the row simply ends short — a deeper lane is one no reading
/// could ever fill, since a cell is one arrival into a ring exactly this deep.
pub(crate) const TREND_MAX_CELLS: usize = 256;

/// The floor of the net lanes' autoscale — btop's rule (`net_auto` "rescales down to 10
/// Kibibytes at the lowest"), one octave up. It is a **noise** floor, never a guess at the
/// link's speed: low enough that a host whose own ceiling is 12 kB/s still draws its shape,
/// high enough that a few hundred bytes a second of keepalives cannot paint a saturated lane.
const NET_SCALE_MIN: u64 = 16 * 1024;

/// The ladder index of a `0..=100` reading, rounded half up — the absolute scale cpu and mem
/// share, never a window autoscale: a box at 28% memory all day must *look* flat. Clamped
/// because the reading is a peer's `u8`, not a checked percentage.
fn pct_level(pct: u8) -> usize {
    ((pct as usize * 7 + 50) / 100).min(TREND_LADDER.len() - 1)
}

/// The scale both net lanes index against: the smallest power of two at or above the largest
/// `rx_bps` **or** `tx_bps` in the last `cells` readings — the window actually drawn, so the
/// lane explains itself from what is on screen — floored at [`NET_SCALE_MIN`].
///
/// One scale over both directions, because scaling them apart would draw a 2 MiB/s download
/// and a 20 KiB/s upload at the same height, throwing away the asymmetry the split exists to
/// show. The rounding to a doubling is what holds the lane still: a raw window-max re-levels
/// every cell each second as the peak scrolls off, and a flat link would paint solid `█`.
fn net_scale(window: &[HostLoad], cells: usize) -> u64 {
    let peak = trend_tail(window, cells)
        .iter()
        .map(|load| load.rx_bps.max(load.tx_bps))
        .max()
        .unwrap_or(0);
    // A peak past `2^63` has no next power of two; that host is not being drawn to scale
    // either way, and saturating keeps the arithmetic total.
    peak.checked_next_power_of_two()
        .unwrap_or(u64::MAX)
        .max(NET_SCALE_MIN)
}

/// The ladder index of a rate against [`net_scale`]'s octave: `round(v * 7 / scale)`, clamped.
/// Folded through `u128` — `v * 14` overflows a `u64` past ~1.3e18, and a rate arrives off the
/// wire from a peer.
fn rate_level(v: u64, scale: u64) -> usize {
    let scale = u128::from(scale.max(1));
    // Half up, as `mem_pct` rounds its own ratio: the doubled quotient's `div_ceil(2)`.
    ((v as u128 * 14) / scale)
        .div_ceil(2)
        .min((TREND_LADDER.len() - 1) as u128) as usize
}

/// The newest `cells` readings of `window`, oldest → newest — the slice every lane draws and
/// [`net_scale`] scales against.
fn trend_tail(window: &[HostLoad], cells: usize) -> &[HostLoad] {
    &window[window.len().saturating_sub(cells)..]
}

/// One lane, `cells` wide: the newest `cells` ladder indices of `levels`, oldest cell left and
/// newest hard against the number it produced, left-padded with blanks when the history is
/// shorter than the lane. The **one** renderer behind all four lanes.
///
/// Three runs at most — the blank head, the older cells, then the newest cell alone and lit —
/// and never an empty one: the spans are the drawn text, so a zero-width span would be a lie
/// in the measurement. The lane is *not* sized to the history it has: a fresh client draws one
/// lit cell and blanks, filling in at one cell a second for as many seconds as the lane is
/// wide, rather than reflowing the whole row for that long.
fn trend_spans(levels: &[usize], cells: usize) -> Vec<LoadSpan> {
    let glyph = |level: &usize| TREND_LADDER[(*level).min(TREND_LADDER.len() - 1)];
    let drawn = &levels[levels.len().saturating_sub(cells)..];
    let mut spans = Vec::new();
    if drawn.len() < cells {
        spans.push(dim_span(" ".repeat(cells - drawn.len())));
    }
    if let Some((newest, older)) = drawn.split_last() {
        if !older.is_empty() {
            spans.push(dim_span(older.iter().map(glyph).collect::<String>()));
        }
        spans.push(lit_span(glyph(newest).to_string()));
    }
    spans
}

/// A dim run of plain text.
fn dim_span(text: impl Into<String>) -> LoadSpan {
    LoadSpan {
        text: text.into(),
        lit: false,
    }
}

/// A run painted at normal weight — a lane's newest cell, or a value.
fn lit_span(text: impl Into<String>) -> LoadSpan {
    LoadSpan {
        text: text.into(),
        lit: true,
    }
}

/// The memory segment's share, `0..=100` — the ratio the trend lane carries so the numbers
/// beside it can read `used/total` rather than a second percentage. A host reporting no
/// total (an unparseable `/proc/meminfo` never reaches here, but the wire is a peer's) reads
/// the ladder's floor rather than dividing by zero.
fn mem_pct(load: &HostLoad) -> u8 {
    if load.mem_total == 0 {
        return 0;
    }
    let share = (200 * load.mem_used as u128 / load.mem_total as u128).div_ceil(2);
    share.min(100) as u8
}

/// Plan the load strip at `width` over `window`, the drawn readings oldest → newest — the
/// **last** of them is the one whose numbers print, and the older ones are what the trend
/// lanes are made of.
///
/// Rung 0 is the four elastic lanes, each sized to whatever the pane has left after the text,
/// so a wide terminal buys more history rather than a wider mark and the row ends on the pane
/// edge, give or take the one cell four equal lanes cannot divide. Below the width four lanes
/// of [`TREND_MIN_CELLS`] need, the trends shed **as one group**; then whole segments go, in
/// order **net → mem**, until the measured spans fit — or `None` when even the bare
/// `CPU  38%` does not. Pure, and shaped like [`plan_header`]: each rung is chosen by
/// measuring the very spans the shell draws, which is what makes "never wraps and never
/// clips" a property rather than a hope.
pub(crate) fn plan_load_strip(window: &[HostLoad], width: usize) -> Option<LoadStrip> {
    use unicode_width::UnicodeWidthStr;

    let load = window.last()?;
    for rung in 0..=3 {
        let spans = match rung {
            0 => match trend_row(window, load, width) {
                Some(spans) => spans,
                // No room for four lanes at their floor: the whole group goes at once.
                None => continue,
            },
            _ => shed_row(load, rung),
        };
        let drawn: usize = spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
            .sum();
        if drawn <= width {
            return Some(LoadStrip { spans });
        }
    }
    None
}

/// The readings the trend lanes may draw, oldest → newest: the model's retained history **as of
/// `now`** — the held render clock — walked back from the newest and **cut at the first gap**
/// wider than [`STRIP_MAX_AGE`].
///
/// `now` is what makes the lane advance on the second rather than on the repaint. The board
/// repaints on every badge flip (`top::event_repaint`), and without this filter each of those
/// paints would draw a reading that landed mid-second, stepping the lane early and then leaving
/// it still until the next one — the one cell on the board not held by the render clock. A
/// reading stamped *at* `now` is drawn: the boundary is inclusive, so the heartbeat that rolls
/// the clock shows the reading that arrived with it. A cell is **one arrival**, never one
/// second: a second in which nothing arrived leaves the lane still rather than drawing a hole.
///
/// The filter runs **before** the walk, so a reading still in the future can neither terminate
/// the walk early nor open a gap in it. When nothing is at or before `now` the window falls back
/// to the newest reading alone — the attach seed (ADR-0080 §3) folds after `drive_top` sampled
/// its first `render_now`, and quantization exists to hold a *drawn* lane still, so there is
/// nothing to hold still before the first cell is on screen.
///
/// Gaps are cut, never interpolated and never bridged: a suspended laptop, a daemon restart or
/// a reattach leaves a hole longer than three heartbeats, and a lane that drew a slope across
/// it would be inventing seconds nobody sampled. A dropped connection's stale entries fall to
/// the same walk, which is why the strip needs no disconnect hook of its own.
fn load_window(model: &DashboardModel, now: Instant) -> Vec<(HostLoad, Instant)> {
    let mut window = Vec::new();
    let mut newer: Option<Instant> = None;
    for (load, at) in model.host_load_history().rev().filter(|(_, at)| *at <= now) {
        if newer.is_some_and(|newer| newer.saturating_duration_since(at) > STRIP_MAX_AGE) {
            break;
        }
        window.push((load, at));
        newer = Some(at);
    }
    window.reverse();
    if window.is_empty() {
        window.extend(model.host_load_history().next_back());
    }
    window
}

/// The trend rung: four lanes — cpu, mem, net down, net up — each hard against the number it
/// produced, or `None` when `width` cannot hold four of [`TREND_MIN_CELLS`] beside the text.
///
/// The budget is `width` minus the **measured** text, never an assumed constant:
/// [`format_bytes`] spells a magnitude in anything from one cell (`0`) to five (`9.9T`). It
/// splits four ways so the net lanes are always equal — one wider than the other looks like a
/// bug — with the odd cells going to cpu then mem and the last one, when there is one, going
/// **undrawn**. That is what keeps every lane **monotone** in the pane width: no lane may
/// narrow as the terminal widens, and an exact four-way split would narrow cpu or mem by a
/// cell at every fourth column. The undrawn cell — and any surplus above the cap — falls off
/// the *right*, so the row starts at column 0 at every width, with no `Paragraph::alignment`
/// change: concatenate the spans and you still have the drawn line.
fn trend_row(window: &[HostLoad], load: &HostLoad, width: usize) -> Option<Vec<LoadSpan>> {
    use unicode_width::UnicodeWidthStr;

    // Every variable value is padded to four cells (` 38%` / `100%`, ` 448k` / ` 1.2M` / `  16G`)
    // so the segments right of it do not jitter as the reading moves: `format_bytes` spells a
    // magnitude in one to five cells, and without the pad a rate crossing an octave shifts the
    // whole row sideways and re-slices all four lanes to a different depth of the ring. The pad
    // is a **minimum**, never a truncation — an absurd value off the wire still overruns it, and
    // `plan_load_strip` measures the spans it drew and sheds a rung, so nothing clips.
    // `mem_total` is exempt: it is fixed for a host, so padding it would widen the row for
    // nothing. Memory shows used over total, not a second percentage: the lane already carries
    // the ratio, and the absolute numbers are what an operator acts on.
    let cpu_value = format!(" {:>3}%", load.cpu_pct);
    let mem_value = format!(
        " {:>4}/{}",
        format_bytes(load.mem_used),
        format_bytes(load.mem_total)
    );
    let rx_value = format!(" {:>4}/s", format_bytes(load.rx_bps));
    let tx_value = format!(" {:>4}/s", format_bytes(load.tx_bps));
    // The house ` · ` connector between segments (`docs/tui-style.md` §6), never a bare gap;
    // the two net lanes are one segment under one [`LOAD_NET_LABEL`].
    let text: usize = [
        LOAD_CPU_LABEL,
        cpu_value.as_str(),
        " · ",
        LOAD_MEM_LABEL,
        mem_value.as_str(),
        " · ",
        LOAD_NET_LABEL,
        rx_value.as_str(),
        " ↑",
        tx_value.as_str(),
    ]
    .iter()
    .map(|t| UnicodeWidthStr::width(*t))
    .sum();

    let budget = width.checked_sub(text)?;
    if budget < 4 * TREND_MIN_CELLS {
        return None;
    }
    let (share, odd) = (budget / 4, budget % 4);
    let net = share.min(TREND_MAX_CELLS);
    let cpu = (share + usize::from(odd >= 1)).min(TREND_MAX_CELLS);
    let mem = (share + usize::from(odd >= 2)).min(TREND_MAX_CELLS);

    // Both net lanes index one scale, taken over the readings the *drawn* net window holds.
    let scale = net_scale(window, net);
    let level = |cells: usize, of: fn(&HostLoad) -> usize| -> Vec<usize> {
        trend_tail(window, cells).iter().map(of).collect()
    };
    let rates = |cells: usize, of: fn(&HostLoad) -> u64| -> Vec<usize> {
        trend_tail(window, cells)
            .iter()
            .map(|load| rate_level(of(load), scale))
            .collect()
    };

    let mut spans = Vec::new();
    spans.push(dim_span(LOAD_CPU_LABEL));
    spans.extend(trend_spans(
        &level(cpu, |load| pct_level(load.cpu_pct)),
        cpu,
    ));
    spans.push(lit_span(cpu_value));
    spans.push(dim_span(" · "));
    spans.push(dim_span(LOAD_MEM_LABEL));
    spans.extend(trend_spans(
        &level(mem, |load| pct_level(mem_pct(load))),
        mem,
    ));
    spans.push(lit_span(mem_value));
    spans.push(dim_span(" · "));
    spans.push(dim_span(LOAD_NET_LABEL));
    spans.extend(trend_spans(&rates(net, |load| load.rx_bps), net));
    spans.push(lit_span(rx_value));
    spans.push(dim_span(" ↑"));
    spans.extend(trend_spans(&rates(net, |load| load.tx_bps), net));
    spans.push(lit_span(tx_value));
    Some(spans)
}

/// A shed rung (`1..=3`): the same segments with no trend lanes at all — rung 1 keeps all
/// three, rung 2 drops `net` and rung 3 drops `mem` too. With no lane to light, the **values**
/// take normal weight and the labels and connectors stay dim — the loud thing in the row is
/// the reading.
fn shed_row(load: &HostLoad, rung: usize) -> Vec<LoadSpan> {
    // `cpu` is the last thing standing. Its value keeps the four-cell pad; what it loses with
    // the lanes is their leading space, so `mem 9.7G/16G` never reads with two.
    let mut segments: Vec<Vec<LoadSpan>> = vec![vec![
        dim_span(LOAD_CPU_LABEL),
        lit_span(format!("{:>3}%", load.cpu_pct)),
    ]];
    if rung < 3 {
        segments.push(vec![
            dim_span(LOAD_MEM_LABEL),
            lit_span(format!(
                "{}/{}",
                format_bytes(load.mem_used),
                format_bytes(load.mem_total)
            )),
        ]);
    }
    if rung < 2 {
        segments.push(vec![
            dim_span(LOAD_NET_LABEL),
            lit_span(format!("{}/s", format_bytes(load.rx_bps))),
            dim_span(" ↑"),
            lit_span(format!("{}/s", format_bytes(load.tx_bps))),
        ]);
    }
    let mut spans: Vec<LoadSpan> = Vec::new();
    for segment in segments {
        if !spans.is_empty() {
            spans.push(dim_span(" · "));
        }
        spans.extend(segment);
    }
    spans
}

/// The whole neutral list view: a pinned header line, the column header labels, the
/// service [`Row`]s, and a footer hint. The shell pins the header/footer and flexes
/// the body to fill the terminal height (ADR-0025).
#[derive(Debug, Clone, PartialEq)]
pub struct ListView {
    /// The typed global header (identity/state/elapsed/up-down + telemetry). The shell turns
    /// it into the pinned title row via [`plan_header`], which sheds whole telemetry segments
    /// and right-flushes the pane. Version + skew live inside it (they are header-only).
    pub header: HeaderView,
    /// The **daemon host's** load strip (ADR-0080), painted on row 1 of the list's title
    /// band, or `None` when there is nothing honest to draw — no sample yet, a reading older
    /// than [`STRIP_MAX_AGE`], a board frozen behind the disconnected overlay, or a pane too
    /// narrow for even the bare `CPU  38%`. All four render the identical blank row: the band
    /// reserves it either way, so the board never jumps when the first sample lands.
    pub load: Option<LoadStrip>,
    /// One row per **visible** (filtered) service — plus the group headers they nest under —
    /// in the model's config order, each service appearing exactly once.
    pub rows: Vec<Row>,
    /// The widest `Service`-cell content over the **fully-expanded** tree (every group's
    /// members, whether or not currently collapsed — the `/` filter still applies, the busy
    /// lens deliberately does not). The shell sizes the content-fit `Service` column to this so
    /// neither a collapse/expand nor a `b` can reflow the column: measuring the
    /// collapse-filtered `rows` would drop a folded group's members — often the longest names —
    /// and narrow the column, and measuring the lensed set would resize it every time a service
    /// goes busy or quiet. Under the lens the measured set is therefore a *superset* of what
    /// renders: the column can only ever be wider than the lensed content needs, never
    /// narrower. Folded once here (over [`DashboardModel::expanded_rows`]) via
    /// [`shell::service_cell_content_width`].
    pub service_content_width: u16,
    /// Whether a multi-copy family is on the board, which widens the `State` column to fit a
    /// `▶ Busy 10/10 365d 23h` share (`shell::FAMILY_STATE_COL_WIDTH`). Read off the whole
    /// board, not the visible rows, so neither the `/` needle nor the busy lens moves the
    /// column; a board with no family keeps today's widths exactly.
    pub families_on_board: bool,
    /// The selected row index over `rows` (the visible set), clamped. The shell syncs
    /// ratatui's `TableState` selection from this — the model stays the source of
    /// truth. `None` only when `rows` is empty.
    pub selected: Option<usize>,
    /// The selection-aware footer legend (ADR-0025 §footer): the keybinding hints for the
    /// selected row. While filtering it shows the filter prompt.
    /// Each key whitens **structurally** (it is a [`Hint::Key`], not a bracket-scanned run),
    /// so dynamic text (a filter needle, a service name, a flash) — carried as
    /// [`Hint::Bare`] — is never dressed up as a pressable key.
    pub footer: Vec<Hint>,
}

/// Lay the dashboard out into a neutral [`ListView`]: a typed header (identity/state/elapsed
/// and up-down health left, tok·cost·target telemetry right — see [`HeaderView`]), one
/// [`Row`] per service, then the footer hint. The shell renders this as a full-height
/// `ratatui` `Table`, planning the split title bar via [`plan_header`].
///
/// `now` is the instant to measure uptime/elapsed against (the shell's tick clock);
/// the model itself holds no clock. `keys` is the effective keymap the footer sources every
/// key glyph from (keybindings slice 3), handed in as data the same way. The shell owns the
/// flex/pin and scrolling.
pub fn list_view(model: &DashboardModel, now: Instant, keys: Keys<'_>) -> ListView {
    // The drain bit is derived here, from the model this view renders, rather than expected
    // from the caller: a footer built against a quitting model must never advertise a key
    // `top_command` would refuse, and `keys` is the seam that drops those hints.
    let keys = keys.quitting(model.is_quitting());
    // "up" count: services in a live state (not `Stopped`/`Crashed`), reusing the single
    // alive/terminal split in [`Badge::is_alive`]. Counted over ALL rows (not the `/`
    // filter's `visible_cards`), matching the `total` denominator; a folded state count,
    // so it does not flicker per tick. A multi-copy family is one row and one service here,
    // up when its folded badge is.
    let total = model.row_cards().count();
    let alive = model.row_cards().filter(|c| c.badge.is_alive()).count();
    // The header is a TOTAL match over the run state (slice 5): quitting announces the drain +
    // its in-flight count (ADR-0026 frame); running leads with the dot + up/down health.
    // `●` is the same width-1 idle glyph the rows show; the quit dot is `Badge::Stopping`'s own
    // glyph, asked for rather than copied — a drain is a drain, so the header and the list
    // badge cannot drift apart (the shell sources the hue from that badge too). The run-state word
    // is a named status *value*, so it is **capitalized** (`Running`/`Quitting`) —
    // ADR-0032, the same rule as [`Badge::label`]. The accent *style* stays a shell concern
    // (its own `run_state` param), keeping data and style separate.
    //
    // The **elapsed** comes out of this same match, from the anchor the state carries: running
    // measures `up_since`, quitting measures the drain's own start. Both reuse the shared
    // two-unit [`format_elapsed`] — no fourth divergent duration formatter. Running is
    // jitter-free at the hour+ scale it lives at; the drain deliberately starts at `0s` and
    // ticks per second, because it is a clock the operator sits and watches.
    let (dot, state_word, status, elapsed) = match model.run_state {
        RunState::Quitting { since } => (
            Badge::Stopping.glyph(),
            "Quitting",
            HeaderStatus::Draining(model.in_flight_count()),
            format_elapsed(now.saturating_duration_since(since)),
        ),
        RunState::Running => (
            '●',
            "Running",
            HeaderStatus::Counts { alive, total },
            format_elapsed(now.saturating_duration_since(model.up_since)),
        ),
    };
    let header = HeaderView {
        version: model.version.clone(),
        // The skew segment: the rendering client's own build, present only when it differs
        // from the daemon's version (a mismatched `afkd top` client). Equal versions ⇒ `None`.
        top_version: (model.version != model.client_version).then(|| model.client_version.clone()),
        dot,
        state_word,
        elapsed,
        status,
        // The session usage counter: total tokens + cost across all services, folded from each
        // `AgentFinished`. The right telemetry cluster — always present, so a session with no
        // agent runs reads a calm `0 tok · $0.00`. The target labels a remote endpoint only
        // (the default socket is hidden: `model.target` is `None`).
        tokens: format_tokens(model.total_tokens()),
        cost: model.total_cost(),
        target: model.target.clone(),
    };

    // Rows reflect the VISIBLE (filtered) tree (ADR-0066): one header per group, then its
    // member services indented beneath (unless collapsed). A group header leads its Service
    // cell with the collapse chevron; a service is indented by its tree connector. Selection
    // indexes over this same flattened sequence.
    // One `VisibleRow → Row` mapping, reused for both the displayed rows and the Service-column
    // measurement below. `to_row` captures `model`/`now` by shared ref (a `Fn`), so it can be
    // borrowed into two `.map`s. Folding the width off the same builder keeps a single drift
    // surface: the measured content is exactly what renders. `guides` is the row's ancestor
    // guide columns, reconstructed for its own row sequence by `tree_guides` (a `Copy`
    // `VisibleRow` cannot carry a `Vec`), so each set is measured with its true indent.
    //
    // The `Queues` section's two elastic column widths are derived **once**, here, and
    // captured as one pair: the header row and every lane row resolve their column origins
    // through the same numbers, in both passes. The fold reads the stamped content width and
    // the section's **own** widest lane name — never a service — and `queue_lanes()` is
    // recomputed per render for the rows themselves anyway, so the `max` costs one pass and
    // stores no state.
    let queue_cols = queue_cols(
        model.list_content_width(),
        model
            .queue_lanes()
            .iter()
            .map(|lane| unicode_width::UnicodeWidthStr::width(lane.lane))
            .max()
            .unwrap_or(0),
    );
    let to_row = |guides: &[Guide], row: VisibleRow<'_>| -> Row {
        match row {
            VisibleRow::Group {
                name,
                depth,
                collapsed,
                last,
                ..
            } => {
                // A group header shows chevron + icon + name, plus the aggregate Liveness cell
                // folded from its visible members (ADR-0066/ADR-0064): the
                // longest-running member's elapsed with the most-recent member's age. The
                // rollup is re-derived from the model by path (VisibleRow::Group carries only
                // the member count), matching `visible_rows`'s recompute posture.
                let rollup = model.group_rollup(name);
                // A header draws its connector through the run tree's shared
                // `connector_prefix`, so there is one box-drawing implementation, not two. A
                // header sits at the root (packages are flat), so that prefix is empty — it is
                // the tree's own top level.
                let prefix = crate::treeview::connector_prefix(guides, tree_connector(depth, last));
                // The group `Last Activity` cell folds the same rollup instants a service row
                // folds its own anchors — the shared seam, so the header inherits the identical
                // freshness threshold with no parallel logic.
                let liveness = liveness_cell(
                    rollup.oldest_in_flight_since,
                    rollup.latest_activity,
                    rollup.any_leaf_open,
                    now,
                );
                // The row's group label: chevron + folder icon + name — `⊟ 📦 selfdev` — and
                // where its display name sits inside it. The header spells its whole package,
                // the prefix each member row drops.
                let (label, name_range) = group_row_label(collapsed, name);
                Row {
                    // The tree connector leads the label, so the name's range shifts with it.
                    name_range: prefix.len() + name_range.start..prefix.len() + name_range.end,
                    service: format!("{prefix}{label}"),
                    // The group's package name — the row's identity, what `selected_targets`
                    // and every operator key dispatch off, and the key `UiState::expanded`
                    // folds on.
                    name: name.to_string(),
                    // The group `Last Activity` cell folds the same rollup instants a service
                    // row folds its own anchors (ADR-0030): the most-recent member's last-output
                    // age — "this group was last alive Y ago" — unlike the old summed
                    // Runs/Errors. The oldest-in-flight instant only gates the in-flight
                    // blank/leaf-freeze here (a member's run elapsed now rides its own `▶ Busy`
                    // badge, and a header carries no badge). Blank when no member is in flight
                    // and none has ever been active. On a narrow terminal it sheds *with* its
                    // column rather than clipping (`shell::visible_columns`) — and it is the
                    // **last** column the ladder sheds: `Trigger` and `Next Run` both go
                    // before it.
                    liveness: liveness.text,
                    liveness_stale: liveness.stale,
                    kind: RowKind::Group {
                        collapsed,
                        crashed: rollup.any_crashed,
                    },
                    // A group belongs to no single member, so it has no trigger. Its `Next`
                    // is blank too (ADR-0070 §4): a min-of-members countdown is a number that
                    // belongs to no member (the `7f34894` aggregate lesson) — the
                    // earliest-running member is a future change, not a freebie here. A blank
                    // `Next` carries no countdown, so no dim.
                    ..Row::default()
                }
            }
            VisibleRow::Service { card, depth, last } => {
                // The ancestor guide columns then the tree connector (3 display cells each)
                // prefix the name — `└─ ` for the last visible child of its parent, `├─ `
                // otherwise. It is part of the flex Service cell, which grows to fill the
                // leftover width, so it never clips. A **root** (bare, un-namespaced) row has no
                // parent group, so it carries no connector — only the view-keyed
                // [`top_level_lead`]: in the grouped tree the blank the chevron lead-in occupies
                // on a group header, so its icon lands in the group-icon column and reads as a
                // peer of the group headers (ADR-0066 amendment); in flat view, where no group
                // header renders, nothing — the row flushes to column 0.
                let connector = if depth == 0 {
                    top_level_lead(model).to_string()
                } else {
                    crate::treeview::connector_prefix(guides, tree_connector(depth, last))
                };
                // Off the same depth: a member sits under a group header that
                // already spells its package out, so the row shows only the leaf; a
                // root row has no header above it and keeps its whole name.
                let style = if depth == 0 {
                    NameStyle::Qualified
                } else {
                    NameStyle::Leaf
                };
                service_row(model, card, &connector, style, now)
            }
            // `depth`/`last` are already folded into `guides` by `tree_guides` (a peek borrows
            // its parent's position), so the gutter reads the columns, not the raw flags.
            VisibleRow::Peek {
                line, icon_width, ..
            } => {
                // The peek line sits one indent level under its service. A **real** node spans
                // the full list content width like the run tree: the gutter + activity label
                // left-flush and the OUT/TOOK/ST rail (result/duration/output/cost) right-flushes
                // to the list's right edge via the shared `peek_row_line`, so the label sheds to
                // `…` first and the result glyph always lands on its fixed right column. Because a
                // ratatui `Table` cell clips to its own column, the real peek's Service cell is
                // emptied at render and this full-width line is overpainted into the row's
                // full-content-width rect (`render_peek_rails`); the width budgeted here matches
                // that rect (the stamped full list content width). The `None` placeholder stays a
                // plain dim-italic `empty` word, budgeted within the Service column (no rail, no
                // overpaint). Every other cell is empty — a peek carries no state/counts/timing.
                use unicode_width::UnicodeWidthStr;
                // The base gutter is the service-alignment indent + `▏ ` body bar (unchanged); a
                // nested peek row then draws its `PEEK_INDENT_W`-per-level indent *after* it via
                // the shared `connector_prefix`, so the peek nests without a second prefix
                // builder.
                let base = peek_gutter(top_level_lead(model), guides, icon_width);
                let gutter = match line {
                    Some(pl) => format!(
                        "{base}{}",
                        crate::treeview::connector_prefix(&pl.guides, pl.connector)
                    ),
                    None => base,
                };
                // A `None` line is the empty placeholder — it renders through the dim-placeholder
                // path (no rail overpaint). Only a real activity line carries an ST glyph the
                // shell hues via the tree's shared `status_cell`.
                let status = line.map(|pl| pl.rail.status);
                let service = match line {
                    // A real activity node: full-width, right-flushed OUT/TOOK/ST rail. A
                    // running node's TOOK ticks against the shell's per-frame civil clock
                    // (`None` before the first draw → `peek_row_line` anchors it on the node's own
                    // `at`, so a still-open node reads ~0.0s, never a bogus span).
                    Some(pl) => crate::treeview::peek_row_line(
                        pl,
                        model.civil_now(),
                        model.list_content_width(),
                        &gutter,
                    ),
                    // The empty placeholder (`None`): the plain, rail-less render — a
                    // width-budgeted word left-flushed after the gutter.
                    None => {
                        let avail = model
                            .list_content_width()
                            .saturating_sub(UnicodeWidthStr::width(gutter.as_str()));
                        format!(
                            "{gutter}{}",
                            crate::treeview::truncate_width(PEEK_EMPTY, avail)
                        )
                    }
                };
                Row {
                    service,
                    kind: RowKind::Peek { status },
                    // A peek line names no service, so it has no name region to style. It is
                    // a sub-row of a service, not a service with its own liveness — its
                    // per-node timing lives on the tree's TOOK/ST rail (out of scope here), so
                    // its `Liveness` cell is blank and never dims, and it has no countdown.
                    ..Row::default()
                }
            }
            // The section's separator: one blank body row above the header, so the bold
            // `Queues` word does not butt against the last service. Empty in every field —
            // it names nothing, measures 0 in the `Service` column, and paints nothing.
            VisibleRow::Spacer => Row::default(),
            // The section's own column-header row: the five labels in their columns, at
            // column 0, with no lead, no icon and no chevron. It is not selectable and not a
            // tree node, so it carries no name identity either — like a lane row it escapes
            // the grid, and the shell paints it bold (`shell::render_queue_rows`).
            VisibleRow::QueuesHeader => Row {
                service: queue_header_line(queue_cols),
                kind: RowKind::QueuesHeader,
                ..Row::default()
            },
            // A lane row is one composed line over the section's own five columns
            // ([`queue_lane_line`]), which escapes the grid entirely — the shell overpaints it
            // across the list's full content width.
            VisibleRow::Queue {
                lane,
                capacity,
                held,
                waiting,
            } => {
                // **No** `top_level_lead`: the section is its own table, laid from column 0,
                // so a view-keyed lead is the one thing that would make it wobble between the
                // flat and the grouped view. Both this line and the header above it start at
                // column 0 in either view, which is what makes the section byte-identical
                // across `v`.
                let (service, name_range, usage) =
                    queue_lane_line(queue_cols, lane, capacity, held, waiting);
                Row {
                    // The range spans the *displayed* name alone — the columns after it are
                    // outside it (composed by `queue_lane_line`, not searched for here).
                    name_range,
                    service,
                    // The lane's canonical name — the row's identity, what the cursor holds
                    // and what `h`/`l` move. Never the elided spelling above it.
                    name: lane.to_string(),
                    kind: RowKind::Queue { capacity, usage },
                    // A lane fills none of the list's own columns: what it has to say rides
                    // its own line.
                    ..Row::default()
                }
            }
        }
    };

    // One row sequence → its guide columns → its rendered rows. Both the displayed set and the
    // measured (fully-expanded) set below go through this, so the indent a row is measured with
    // is the indent it renders with.
    let render = |rows: Vec<VisibleRow<'_>>| -> Vec<Row> {
        let guides = tree_guides(&rows);
        rows.into_iter()
            .zip(&guides)
            .map(|(row, g)| to_row(g, row))
            .collect()
    };

    let rows: Vec<Row> = render(model.visible_rows());

    // The Service column is content-fit to the FULLY-EXPANDED tree, not `rows` (the visible,
    // collapse-filtered set): fold the widest Service-cell content over every group's members
    // (the `/` filter still applies; the busy lens deliberately does not, so `b` cannot reflow
    // the table) so a collapse/expand never reflows the column — the folded groups' members,
    // often the longest names, keep counting. Same `to_row` + width fn the shell would use, so
    // the measurement can't drift from what renders.
    let service_content_width = render(model.expanded_rows())
        .iter()
        .map(crate::shell::service_cell_content_width)
        .max()
        .unwrap_or(0);

    // The bar tracks the cursor in every state, quitting included: a drain still navigates,
    // opens info/the run view, scrolls and filters, and can run for as long as a wedged
    // service holds it, so losing the cursor loses the operator's place. That the drain's
    // *control* verbs are inert is signalled by the footer and help legend dropping them
    // (`keys.quitting`), not by deleting the cursor. Render-side only — `selected_index()`
    // itself is untouched, and it already clamps to a selectable row.
    let selected = (!rows.is_empty()).then(|| model.selected_index());
    let footer = footer(model, &rows, selected, now, keys);

    // The host-load strip (ADR-0080), resolved here because this is where `now` and the
    // stamped pane width both are. `now` is the **held** render clock, so the lane advances on
    // the heartbeat and a mid-second repaint (a badge flip, a keypress) redraws the same strip —
    // the quantization every other `now`-fed cell on the board already gets ([`load_window`]).
    // The freshness gate reads the newest *visible* reading rather than the model's newest, so
    // the printed numbers and the lane can never disagree about which reading they show. It is
    // blanked — never frozen — once that reading is older than three heartbeats at the render
    // instant, and while the board sits behind the disconnected overlay, where the render clock
    // itself is pinned to a single instant (`top::drive_top`) so age alone would stop growing
    // and a reading captured a second before the drop would sit there looking live. A pane too
    // narrow for the last rung sheds to `None` the same way, and all of them paint the identical
    // blank row.
    let window = load_window(model, now);
    let load = window
        .last()
        .copied()
        .filter(|_| !model.is_disconnected())
        .filter(|(_, at)| now.saturating_duration_since(*at) <= STRIP_MAX_AGE)
        .and_then(|_| {
            let readings: Vec<HostLoad> = window.iter().map(|(load, _)| *load).collect();
            plan_load_strip(&readings, model.list_content_width())
        });

    ListView {
        header,
        load,
        rows,
        service_content_width,
        families_on_board: model.has_families(),
        selected,
        footer,
    }
}

/// How [`service_row`] spells the service's name in the composed `service` cell. A
/// display-only choice: [`Row::name`] carries the fully qualified name either way, so
/// selection, control dispatch, run-dir paths and every `name ==` match are unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameStyle {
    /// Just the leaf (`develop`) — for a row rendered **under its group header**, which
    /// already spells the package out, making the `selfdev.` prefix pure noise.
    Leaf,
    /// The whole `package.leaf`, as written — for a row that stands alone, with no group
    /// header above it to supply the package: a top-level (bare) list row, and the run view's
    /// pinned header, which is the only thing naming the service in that view.
    Qualified,
}

/// The name [`service_row`] renders for `card` under `style`. The redundant prefix is
/// exactly the card's group plus [`PACKAGE_SEP`] (`claude.brownout` under `claude`): the
/// group *is* the package, so that is the header text sitting above the row. A package is a
/// single flat group, so only it is stripped and a pool copy's `.N` stays on its leaf
/// (`selfdev.develop.0` reads `develop.0`, never `0`). Anything else (an empty group, or a
/// group that isn't the name's prefix) falls back to the full name rather than guessing at a
/// segment.
fn displayed_name(card: &CardModel, style: NameStyle) -> &str {
    match style {
        NameStyle::Qualified => &card.name,
        NameStyle::Leaf if card.group.is_empty() => &card.name,
        NameStyle::Leaf => card
            .name
            .strip_prefix(&card.group)
            .and_then(|rest| rest.strip_prefix(PACKAGE_SEP))
            .unwrap_or(&card.name),
    }
}

/// Render one service's [`Row`] (ADR-0071) — the **shared** service-row seam used both by
/// [`list_view`]'s `to_row` (with the tree `connector` prefix) and the combined run view's
/// pinned list-row header (with an empty `connector`, so its icon sits at column 0). Folding
/// both paths through this one builder is the header↔list parity guarantee: the run view's
/// header can never drift from the list row it mirrors (see `crate::parity`).
///
/// `connector` is the tree-connector prefix the caller resolved (`└─ `/`├─ `, or `""` for the
/// pinned header). Only the **grouped** tree supplies a non-empty one for a top-level row (its
/// [`TREE_TOP_LEVEL_INDENT`] chevron lead-in, via [`top_level_lead`]); in the flat overview the
/// list row for a top-level service is *byte-identical* to the pinned header row for the same
/// card. `style` is the second caller-supplied difference, the same shape as `connector`:
/// how the name is *spelled* in the composed cell ([`NameStyle`]). Neither touches
/// [`Row::name`], which stays the fully qualified identity every caller matches on.
/// Everything else — the REAL badge (even during a drain, ADR-0026),
/// the three-clock badge elapsed, the `Last Activity`/`Next` cells, and the orphan/stale
/// markers (suppressed while quitting) — is derived here from the card + render `now`.
pub(crate) fn service_row(
    model: &DashboardModel,
    card: &CardModel,
    connector: &str,
    style: NameStyle,
    now: Instant,
) -> Row {
    // Render each card by its REAL badge, including during a drain (ADR-0026 quit frame): the
    // engine emits `service_stopping` at the `Running → Stopping` token-flip so a drained card
    // genuinely holds `Badge::Stopping` in the model (folded from `ServiceEvent::Draining`),
    // then `service_paused(true)` settles it `Badge::Stopped` as its thread joins. So the row
    // needs no `is_quitting()` remap — the model already carries the truthful drain state.
    let badge = card.badge;
    let next = next_cell(card, now);
    // The elapsed rides five badges, each off its own clock — computed once here, where the
    // card + `now` live: a live `▶ Busy` run shows the in-flight run's age (`in_flight_since`),
    // a transitional `Starting`/`Stopping` and a poller's pre-run `Queued`/`Checking` show
    // their dwell time in that state (`state_entered_at`), and no other badge (nor an idle
    // card) carries one. That split is what re-anchors the run clock at the run: the lane
    // wait's minutes belong to `Queued` and the board check's to `Checking`, so
    // `Busy <elapsed>` keeps meaning "has been running for". Same `format_elapsed` and
    // front-end clock throughout.
    let elapsed = match badge {
        Badge::Busy => card.in_flight_since,
        Badge::Starting | Badge::Queued | Badge::Checking | Badge::Stopping => {
            card.state_entered_at
        }
        _ => None,
    }
    .map(|since| format_elapsed(now.saturating_duration_since(since)));
    let liveness = liveness_cell(
        card.in_flight_since,
        card.last_activity_at,
        card.trace.has_open_leaf(),
        now,
    );
    // The ADR-0028 reconcile flags, resolved once here so the composed `service` string and the
    // `RowKind::Service` fields read one source. Suppressed while quitting (the rows show per-card
    // `stopping`/`stopped` drain progress then — a transient drain frame, not a config-state
    // surface). Orphan and stale are mutually exclusive (removed vs. present).
    let orphan = !model.is_quitting() && card.orphan;
    let stale = !model.is_quitting() && card.stale;
    // The reconcile marker rides the composed string between the icon's separating space and
    // the name (🪦 orphan / 🕸️ stale) — the icon keeps a column of its own, and the marker
    // reads as its own fact hard against the service it qualifies, so `🔷 🪦`/`🔸 🕸️` are two
    // signals rather than one decorated glyph. An unmarked row emits nothing there
    // ([`reconcile_marker`]), so its cell is byte-identical to icon + one space + name: only
    // the rare marked row pays the marker's width.
    let prefix = format!(
        "{connector}{} {}",
        card_icon(card),
        reconcile_marker(orphan, stale)
    );
    // The composed cell, and — from the prefix's own length, not a search — where the
    // displayed name sits inside it ([`Row::name_range`]). A multi-copy family follows its
    // name with its live copy count (`develop ×3`), which an `auto` pool moves in place as it
    // mints and retires copies; a single service adds nothing.
    let name = displayed_name(card, style);
    let copies = card
        .family
        .as_ref()
        .map(|f| format!("{}{}", crate::family::COPIES_MARK, f.copies))
        .unwrap_or_default();
    let service = format!("{prefix}{name}{copies}");
    let busy = card
        .family
        .as_ref()
        .filter(|_| badge == Badge::Busy)
        .map(|f| (f.busy, f.copies));
    Row {
        name_range: prefix.len()..prefix.len() + name.len(),
        service,
        name: card.name.clone(),
        trigger: card.trigger_label.clone(),
        liveness: liveness.text,
        liveness_stale: liveness.stale,
        next: next.text,
        next_far: next.far,
        kind: RowKind::Service {
            badge,
            orphan,
            stale,
            busy,
            elapsed,
        },
    }
}

/// The `Last Activity` cell (ADR-0030): the age since the service last emitted observable
/// output, against the front-end clock — a bare `{age}`. The in-flight run's elapsed no longer
/// lives here; it rides the `▶ Busy` badge (`Busy {elapsed}`) in the `State` column, so this
/// cell carries one number, not two.
///
/// - **Idle/parked** (`in_flight_since == None`) with an anchor → the last-output age,
///   `{age}`.
/// - **In-flight** with a last-output anchor → the same `{age}`: the silence age still
///   reads (the running signal is the badge's job now), *unless* a command leaf is open.
/// - **In-flight with an open command leaf** (`leaf_open`) and an anchor → **`now`** (fresh): a
///   command is executing, so neither the climbing silence age (an active command is not dead
///   air) nor blank (which reads as "nothing" when the truth is "active right now") is right. A
///   long buffered `run_cmd` (`… | tail`) opens its `Cmd` node, stamps the anchor once, then
///   emits nothing for minutes; `now` reads honestly throughout and is forced *fresh* even when
///   the underlying silence runs past [`ACTIVITY_FRESH_WINDOW`] — an executing command is the
///   freshest possible state. The badge keeps ticking `Busy {elapsed}` alongside. On the leaf
///   close the anchor re-stamps, so the age reappears (reading `now`, then climbing through the
///   gap) and grows only through the genuine inter-command gap.
/// - **In-flight** with no anchor yet — a service's *first-ever* run, between `RunStarted`
///   and its first in-run output (only output from a run stamps `last_activity_at`, so the
///   boot lifecycle's narration leaves nothing to age from) → blank (no anchor ⇒ nothing to age
///   from, and no leaf output to call `now`; the elapsed shows on the badge).
/// - **Never active** (both `None`) → blank, the "never-active → blank" rule.
///
/// The age renders via the shared two-unit [`format_elapsed`] (seconds below the hour, dropped
/// above it: `45s`/`1m 2s`/`1h 2m`) — the same formatter that now feeds the badge's elapsed, so
/// no fourth divergent variant — and it renders **bare**, with no direction suffix: the
/// `Last Activity` header is past-facing by construction, and the FUTURE-side twin beside it
/// ([`next_cell`]) spells the same formatter's output bare too, so the headers carry the
/// direction. A service active *right now* reads `now` (a sub-second anchor — an age of zero
/// seconds *is* now), never blank or the meaningless `0s`. Ticks for free off the shell's 1 Hz
/// heartbeat: the same `now` grows the age between emissions.
///
/// The one seam both a service row (the card's `in_flight_since` / `last_activity_at`) and a
/// group header (the rollup's `oldest_in_flight_since` / `latest_activity`) call, so the two
/// surfaces cannot drift. `pub(crate)` so the shell's width-pin test builds the real cell.
pub(crate) fn liveness_cell(
    in_flight_since: Option<Instant>,
    last_activity_at: Option<Instant>,
    leaf_open: bool,
    now: Instant,
) -> LivenessCell {
    // The raw silence duration, computed once so the age text and the freshness bit read the
    // same instant — a cell shows an age *and* is fresh from the one `elapsed`.
    let elapsed = last_activity_at.map(|a| now.saturating_duration_since(a));
    // A resting/gap age renders as a duration — *unless* it is sub-second, which reads `now`: an
    // age of zero seconds *is* now (a bare `0s` would be meaningless). Single-sources the
    // `now` signal with the executing arm below, and can't false-match a future `format_elapsed`
    // shape because it thresholds the raw `Duration`, not the formatted string.
    let age_text = |e: std::time::Duration| {
        if e < std::time::Duration::from_secs(1) {
            "now".to_string()
        } else {
            format_elapsed(e)
        }
    };
    // A command is executing right now: in-flight, its `Cmd` leaf open, and an anchor stamped.
    // Single-sourced from the same three predicates the `now` arm keys on, so the freshness bit
    // below can never drift from the text it dims.
    let leaf_now = in_flight_since.is_some() && leaf_open && last_activity_at.is_some();
    let text = match (in_flight_since, elapsed) {
        // In-flight with an anchor and no open leaf: show the silence age against the genuine
        // inter-command gap (sub-second reads `now`).
        (Some(_), Some(e)) if !leaf_open => age_text(e),
        // In-flight with an open leaf and an anchor: a command is executing → `now`. Not the
        // climbing silence age (an active command is not dead air) and not blank (blank reads as
        // "nothing" when the truth is "active right now"). The badge still ticks `Busy {elapsed}`.
        (Some(_), Some(_)) => "now".to_string(),
        // In-flight with no anchor yet (a first-ever run before its first in-run output):
        // nothing to age from, and no leaf output to call `now` — blank.
        (Some(_), None) => String::new(),
        (None, Some(e)) => age_text(e),
        (None, None) => String::new(),
    };
    // Stale only when the cell actually shows an age (a blanked cell — never-active, or in-flight
    // with no anchor — carries no age, so it must never dim) AND that age is past the window.
    // `now` is the freshest possible state — an executing command — so it is forced fresh even
    // when the underlying silence has run past the window (a long buffered `… | tail`).
    // `text.is_empty()` folds both blank arms above in lockstep with the text, so the emphasis can
    // never outlive the number it dims.
    let stale = !leaf_now && !text.is_empty() && elapsed.is_some_and(|e| e > ACTIVITY_FRESH_WINDOW);
    LivenessCell { text, stale }
}

/// The `Last Activity` cell minted by [`liveness_cell`]: the pre-rendered age text plus the
/// [`stale`](Self::stale) bit that drives the shell's age-dim. Bundled into one struct so the
/// two travel together from the single seam and cannot diverge (the parity concern the codebase
/// guards — a separate `is_stale()` helper could drift from the text's blank/age rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LivenessCell {
    /// The bare `{age}` text (or empty), byte-identical to what the cell showed before this bit
    /// existed.
    pub text: String,
    /// Whether the age is stale (see [`Row::liveness_stale`]).
    pub stale: bool,
}

/// How recent a service's last output must be for its `Last Activity` cell to keep **full weight**
/// — the shell leaves any cell whose age is `<=` this at the base tone and dims an older one so it
/// recedes (ADR-0030). Measured `last_activity_at`→`now`, so it ticks off the same 1 Hz heartbeat
/// that ages the text and flips as the clock crosses the window. Starts at 5 min; tune down toward
/// 2–3 min if too many rows read as stale. The single tuning knob for the freshness cut.
pub(crate) const ACTIVITY_FRESH_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);

/// How soon a parked service's next run must be for its `Next` cell to keep **full weight** —
/// the FUTURE-side twin of [`ACTIVITY_FRESH_WINDOW`]. The shell leaves any countdown `<=` this at
/// the base tone (imminent, draw the eye) and dims a farther one so it recedes, through the exact
/// same recede style the `Last Activity` dim uses. Measured `now`→`next_run_at` (the same value
/// [`format_elapsed`] already renders), so it ticks off the same 1 Hz heartbeat and flips
/// dim→bright as the clock crosses the window — no navigation sensitivity. The single tuning knob
/// for the soon/far cut; 10 min makes a `45s`/`2m 30s` next-run bright and a `33m 12s`/`59m 59s`
/// one dim.
pub(crate) const NEXT_SOON_WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The `Next` cell: the countdown to a **parked** service's next run / next check
/// (ADR-0070, amended). Rendered through [`format_elapsed`], so the countdown carries the same
/// **two-unit** shape (`1m 40s`, `1h 40m`) as every other duration on the board — the `Liveness`
/// age, the `▶ Busy` elapsed, the run tree's TOOK, the header uptime. Populated **only** for an
/// [`Idle`](Badge::Idle) card carrying a [`next_run_at`](crate::model::CardModel::next_run_at)
/// deadline — the complementary timing rule (§5), made explicit here and belt-and-suspenders
/// with `enter` clearing the deadline off-`Idle`. Every armed service renders the bare
/// countdown, poller or scheduler alike — `is_poller` is no longer read here (ADR-0070 §4b
/// dropped the poller `~` sigil; the field is retained on the card but render-unused). Every
/// other case — running, stopped, crashed, and no-schedule idle (`watch`/`webhook`/`none`,
/// which never report a next run) — renders blank, never a `—`. The countdown ticks for
/// free off the shell's
/// 1 Hz heartbeat repaint (the same `now` that ticks [`liveness_cell`]).
///
/// Returns the countdown text plus a [`far`](NextCell::far) bit: whether the run is more than
/// [`NEXT_SOON_WINDOW`] out, so the shell can dim it through the same recede style the
/// `Last Activity` dim uses. The two are minted from the one `countdown` value so the emphasis
/// can never outlive or mismatch the number it dims — the invariant [`liveness_cell`] documents.
fn next_cell(card: &crate::model::CardModel, now: Instant) -> NextCell {
    match card.next_run_at {
        Some(deadline) if card.badge == Badge::Idle => {
            // Computed once so the text and the `far` bit read the same instant.
            let countdown = deadline.saturating_duration_since(now);
            NextCell {
                text: format_elapsed(countdown),
                far: countdown > NEXT_SOON_WINDOW,
            }
        }
        _ => NextCell {
            text: String::new(),
            far: false,
        },
    }
}

/// The `Next` cell minted by [`next_cell`]: the pre-rendered countdown text plus the
/// [`far`](Self::far) bit that drives the shell's next-run dim. Bundled into one struct — the
/// FUTURE-side twin of [`LivenessCell`] — so the two travel together from the single seam and
/// cannot diverge (the emphasis can never drift from the countdown it dims).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NextCell {
    /// The two-unit countdown text (or empty), as [`format_elapsed`] renders it.
    pub text: String,
    /// Whether the run is far off (see [`Row::next_far`]); always `false` for a blank cell.
    pub far: bool,
}

/// The default service icon when a card carries none — 🔹 (U+1F539). Mirrors the config
/// layer's `DEFAULT_ICON` in `afkd-lang`'s `validate` (no shared low-level crate makes
/// one worth a dependency; the 📜/📦 group glyphs above are likewise duplicated as
/// literals). An empty `card.icon` funnels through here at the single measure/render
/// point, so an older daemon's blank wire value (`#[serde(default)]` ⇒ `""`) and a bare
/// seed both still show an icon.
pub(crate) const DEFAULT_ICON: &str = "🔹";

/// The warning twin of [`DEFAULT_ICON`] — 🔸 (U+1F538), the small *orange* diamond — shown in
/// place of the default whenever a card is in *trouble*: it has had a failed run since it armed
/// (`card.faulted_since_arm`) **or** is in the crash fault (`Badge::Crashed`). Same 2-cell emoji
/// width class as 🔹 (asserted by the column-position tests), so swapping one for the other leaves
/// `service_col_width` and the tree layout untouched. The cue rides the fault's lifetime: it appears
/// on the first failed run or the crash and clears exactly when the trouble does — the per-arm
/// signal resets and the badge leaves `Crashed` on service/daemon restart. Deliberately redundant with the
/// `✕ Crashed` badge (the icon strip is the glanceable left-edge echo), so do not "deduplicate" it
/// away. A custom `icon` is left alone (the operator chose it — the info view's `Failures` row is
/// the truth for those); only the default flips.
pub(crate) const WARN_ICON: &str = "🔸";

/// The **executing** twin of [`DEFAULT_ICON`] — 🔷 (U+1F537), the *large* blue diamond — shown
/// in place of the default while a clean service is executing service code (init/run/cleanup),
/// per [`is_executing`](crate::model::CardModel::is_executing). The diamond *grows* rather than
/// changing hue, so the leftmost glyph strip answers "is anything running?" at a glance. This is
/// deliberately redundant with the `▶ Busy` badge (the icon strip is the glanceable left-edge
/// summary) — do not "deduplicate" it away. Same 2-cell emoji width class as 🔹 (all four
/// diamonds are asserted equal-width), so a size swap never reflows the tree.
pub(crate) const EXEC_ICON: &str = "🔷";

/// The **executing + failed** twin — 🔶 (U+1F536), the *large* orange diamond — shown while a
/// service that has faulted since it armed (`card.faulted_since_arm`) is executing. The large/small axis carries
/// activity (executing vs. parked) and the blue/orange axis carries health (clean vs.
/// has-failed-runs), so 🔹🔸🔷🔶 form the full 2×2. Same 2-cell width class and same deliberate
/// badge redundancy as [`EXEC_ICON`].
pub(crate) const EXEC_WARN_ICON: &str = "🔶";

/// The **switched-off** twin of [`DEFAULT_ICON`] — ▪️ (U+25AA BLACK SMALL SQUARE + U+FE0F VS16) —
/// shown in place of the default while a card is stopped (`Badge::Stopped`). Off must read as off:
/// a stopped service and an armed, idle one are both *parked and clean*, so before this glyph the
/// icon strip could not answer "is anything switched off?" — only the `State` word and the blank
/// `Next Run` said so. A square in a strip of diamonds carries that by **shape**, so it survives
/// `NO_COLOR` with no styling of its own; the near-black hue is the point (a stopped row recedes),
/// and so is the *mass*: the square must have visibly less ink than the diamonds it sits beside, or
/// the strip reads as four glyphs of one weight and the one that means off does not recede.
///
/// That is why this is the **small** square and not ◼/◻/◽/U+25FE: those are one width-2
/// `East_Asian_Width=W` box, so less ink means leaving that class. It still measures 2 cells — the
/// diamonds' class, so nothing reflows — but by **emoji presentation** rather than by the base code
/// point: bare U+25AA is `East_Asian_Width=Ambiguous` (width 1), and it is the VS16 sequence that
/// `unicode-width` measures as 2, asserted alongside the diamonds. [`STALE_MARKER`] (🕸️) already
/// carries the same dependency. The const is spelled as escapes because a lone VS16 in source is
/// invisible. Accepted caveat: a terminal that ignores VS16 paints one cell where afkd reserved
/// two, so the second reserved cell is never covered — and since `shell`'s frame-final
/// `pin_wide_glyph_widths` no longer repaints it either, ink an earlier view left there survives,
/// redrawing the row included. The row's name column itself holds, which is the point of the pin.
/// That is the same caveat `docs/configuration.md`'s `icon` row records for
/// user-supplied glyphs. Deliberate, and deliberately **not** met with a runtime terminal probe
/// or a fallback-glyph mechanism.
///
/// Deliberately *not* used for `Crashed` (terminal breakage is 🔸, a different fact an operator
/// acts on differently) nor for `Stopping` (a drain still executes, so it keeps the large 🔷 until
/// it settles). A custom `icon` is left alone, stopped included.
pub(crate) const STOPPED_ICON: &str = "\u{25AA}\u{FE0F}";

/// The **orphan** reconcile marker (ADR-0028) — 🪦 (U+1FAA6), the tombstone: the service's
/// config plot got buried (removed from config) but the process still walks. Rendered
/// immediately left of the name on a list service row — the row's one separating space sits
/// between it and the status diamond, which keeps a column of its own — at full glyph weight
/// (emoji self-present, so it reads identically under color and `NO_COLOR`), where the retired
/// trailing DIM `!` sigil was near-invisible. Nothing is reserved for it on an unmarked row, so a
/// marked row's name sits its own width right of its unmarked neighbours — deliberate: markers
/// are rare, and the row that has one should stand out. If it tofus in a terminal font, the
/// width-2 fallback is 💀 (U+1F480) — same width class as [`STALE_MARKER`], which is the
/// invariant that still has consequences (🪦 and 🕸️ rows agreeing with each other) and the one a
/// guard test pins.
pub(crate) const ORPHAN_MARKER: &str = "🪦";

/// The **stale** reconcile marker (ADR-0028) — 🕸️ (U+1F578 + VS16), the cobweb: the definition
/// drifted across a reload, the old recipe is still running, and it is gathering dust waiting for
/// your `r` to adopt. Placed and weighted exactly like [`ORPHAN_MARKER`] (2-cell width, no style),
/// one space right of the diamond and hard against the name, not replacing the diamond — so a
/// stale service that crashed reads `🔸 🕸️name`, both signals intact and separately legible.
/// Width-2 fallback if it tofus: 🕯️ (U+1F56F + VS16).
pub(crate) const STALE_MARKER: &str = "🕸️";

/// The reconcile marker for a service row (ADR-0028): [`ORPHAN_MARKER`] when `orphan`,
/// [`STALE_MARKER`] when `stale`, else **nothing** — an unmarked row reserves no marker column,
/// so its cell reads icon + the caller's own separating space + name, byte-identical to a
/// marker-free composition. Orphan wins the tie — the two are mutually exclusive (removed vs.
/// present), and this precedence mirrors the row's `if orphan … else if stale …` flag read.
/// Returns a `&'static str` (allocation-free); the caller places it after that space, hard
/// against the name. **Pure**.
pub(crate) fn reconcile_marker(orphan: bool, stale: bool) -> &'static str {
    if orphan {
        ORPHAN_MARKER
    } else if stale {
        STALE_MARKER
    } else {
        ""
    }
}

/// A service card's icon, falling back to [`DEFAULT_ICON`] for an empty value — the one
/// place the default is applied, so the rendered service cell always measures the same
/// icon text (a stable width via `unicode-width`). A card wearing the **default** icon
/// carries two independent cues, a 2×2 over `(trouble, is_executing())`, where *trouble* is
/// `faulted_since_arm || badge == Crashed`:
///
/// | | clean | trouble (`faulted_since_arm` **or** `Crashed`) |
/// | --- | --- | --- |
/// | **parked** | 🔹 [`DEFAULT_ICON`] | 🔸 [`WARN_ICON`] |
/// | **executing** | 🔷 [`EXEC_ICON`] | 🔶 [`EXEC_WARN_ICON`] |
///
/// …plus one refinement of the clean-and-parked cell: a **stopped** card (`Badge::Stopped`) wears
/// ▪️ [`STOPPED_ICON`] rather than 🔹, so a switched-off service is not identical to an armed, idle
/// one. The precedence is deliberate, not match-arm luck — *trouble outranks stopped, and
/// executing outranks both*, which is why the stopped test is a guard **inside** the `(false,
/// false)` cell. A receding glyph must never swallow an alarm: a service that is stopped *and*
/// faulted since its arm stays 🔸 (the orange is the only left-edge cue trouble has, while
/// off-ness is independently spelled by the dimmed `Stopped` state word and the blank `Next Run`),
/// and a draining `Stopping` service stays 🔷 until the drain ends, or the icon would claim the
/// work was already over.
///
/// The diamond *grows* while service code runs ([`is_executing`](crate::model::CardModel::is_executing)) —
/// a live run, plus the transitional `Starting` (init/arming) and `Stopping` (cleanup/drain)
/// states, which execute service code with no run clock of their own — and turns *orange* once a
/// run has failed **or** the service crashes (clearing when the per-arm signal resets and the badge
/// leaves `Crashed` on restart). A crash is terminal, so it can only select the small orange 🔸,
/// never the large 🔶. A custom icon is returned verbatim (the operator chose it — the info view's
/// `Failures` row is the truth, and its icon is never resized).
///
/// A card counts as default-iconed when its `icon` is empty **or** the literal 🔹: the config
/// layer resolves an omitted `icon` to the `DEFAULT_ICON` string (`afkd-lang`'s `validate`),
/// so a current daemon sends 🔹 verbatim on the wire, while an older daemon's blank value
/// (`#[serde(default)]` ⇒ `""`) still funnels through the same fallback. Both must flip.
pub(crate) fn card_icon(card: &crate::model::CardModel) -> &str {
    if card.icon.is_empty() || card.icon == DEFAULT_ICON {
        // The health axis reads *trouble* broadly: a failed run since the current arm
        // (`faulted_since_arm`) **or** the crash fault (`Badge::Crashed`). A crash is not a run
        // failure — it leaves `faulted_since_arm` untouched — but is just as much a fault, so it
        // must colour the diamond orange too. Both legs clear on the next arm (the `Armed` fold
        // resets the flag and `enter(Idle)` leaves `Crashed`), so a restart reverts to 🔹. A
        // crashed service is terminal (`is_executing() == false`), so the crash leg only ever
        // selects the small `WARN_ICON`, never the large `EXEC_WARN_ICON`.
        let trouble = card.faulted_since_arm || card.badge == Badge::Crashed;
        match (trouble, card.is_executing()) {
            // The stopped leg is a *guard on the clean+parked cell*, so both precedence rules are
            // structural rather than ordering-dependent: a troubled card never reaches it (it is
            // in the `trouble` column) and an executing one never does either (a drain is still
            // `Stopping`, not `Stopped`). Off recedes; it must not hide an alarm or a live drain.
            (false, false) if card.badge == Badge::Stopped => STOPPED_ICON, // ▪️ switched off
            (false, false) => DEFAULT_ICON, // 🔹 parked, clean, armed
            (true, false) => WARN_ICON,     // 🔸 parked, troubled (failed or crashed)
            (false, true) => EXEC_ICON,     // 🔷 executing, clean
            (true, true) => EXEC_WARN_ICON, // 🔶 executing, failed
        }
    } else {
        &card.icon
    }
}

/// The icon for a group header (ADR-0066): 📜 for a group whose name ends in `.conf`, 📦
/// for any other. Since ADR-0072 step 6 made the namespace the sole bucket, every real
/// production group name is a bare namespace identifier (never a `.conf` basename), so in
/// practice every header renders 📦; the 📜 branch survives only for the layout unit-test
/// fixtures that stamp a `.conf` group name directly. A group name is never empty (a
/// bare, non-namespaced service is a top-level row, not a header), so a header always
/// carries a non-empty name. Both emoji have
/// `Emoji_Presentation=Yes` and are unambiguously two cells (no variation selector), so the
/// group cell measures the icon with `unicode-width` and gets a stable width.
/// Shared with the shell so the inference lives in one place.
pub(crate) fn group_icon(name: &str) -> &'static str {
    if name.ends_with(".conf") {
        "📜"
    } else {
        "📦"
    }
}

/// The **row's** spelling of a group — the only one the list draws, the footer naming no
/// selection (ADR-0073): the collapse chevron, the [`group_icon`] and the header's display
/// name — `⊟ 📦 selfdev`. The chevron leads because a row is a tree node with a subtree to
/// toggle and the key that toggles it. No count rides the name: a parenthesized number would
/// restate what the rows directly beneath already show, and it would cost that width on every
/// header, the Service column being content-fit. Nothing else draws one either: an expanded
/// group shows its members as rows, and a group operator's blast radius is stated where it
/// matters, in the confirm modal's title.
///
/// The chevron is a squared plus/minus (`⊞`/`⊟`), not a triangle: the collapsed `▸` (U+25B8) is
/// a scaled `▶` (U+25B6) — the busy/running **state** glyph — and a collapsed group must not
/// share a silhouette with a running service. Keeping the triangle family for *state* leaves
/// the *tree* its own, universally-read file-tree vocabulary. Both are EAW=Neutral/width 1
/// (same cell budget as the triangles under the pinned `unicode-width` 0.2.0), pinned by the
/// width test below so a future "nicer" wide glyph can't silently break the column.
///
/// Returns the label **and** the byte range `display` occupies inside it — the group's
/// [`Row::name_range`], composed the same way a service row's is (from the prefix's length, not
/// a search), so the shell can address the name without touching the chevron or the icon; the
/// row shifts it again for the tree connector the same way. With nothing trailing the name,
/// that range runs to the label's end.
fn group_row_label(collapsed: bool, display: &str) -> (String, Range<usize>) {
    let chevron = if collapsed {
        TREE_CHEVRON_COLLAPSED
    } else {
        TREE_CHEVRON_EXPANDED
    };
    let prefix = format!("{chevron} {} ", group_icon(display));
    let label = format!("{prefix}{display}");
    let range = prefix.len()..label.len();
    (label, range)
}

/// The glyph leading a **queue lane** row's identity cell (U+1F9F5, "spool of thread") — a
/// lane with a capacity is a thread pool, and the spool says "work fed through at a
/// controlled rate" with a silhouette unlike both the 📦 header directly above the section and
/// the 🔹 diamonds in the rows above that. `Emoji_Presentation=Yes` and **no VS16**, so it is
/// a single `char`, two cells wide, followed by **one** space
/// ([`QUEUE_LANE_PREFIX_W`]) — the same *icon, one space, name* shape every identity cell
/// above it spends, and it needs nothing from `shell::pin_wide_glyph_widths`.
///
/// ADR-0025's glyph-width discipline does not forbid it: that ban is on width the layout has
/// **not** budgeted inside a ratatui `Table` cell, whereas this lead is a budgeted constant
/// the section pads by display width ([`queue_compose`]) — the same budgeting that already
/// lets a 2-cell 🔹 sit in every `Service` cell.
///
/// **No traffic light (🚦/🚥) and no other red-bearing glyph**, however apt a queue metaphor:
/// `docs/tui-style.md` §5 reserves colour for one meaning and red for *broken*, so a standing
/// red on every healthy lane row would read as an alarm that never clears.
pub(crate) const QUEUE_LANE_GLYPH: char = '\u{1F9F5}';

/// A **held** cell in a lane's bar, one run holding the lane (U+25AE, black vertical rectangle) — EAW *Narrow*.
pub(crate) const QUEUE_CELL_HELD: char = '\u{25AE}';

/// A **free** cell in a lane's bar, one unit of free capacity (U+25AF, white vertical rectangle) — EAW *Narrow*,
/// the same cell budget as its filled twin so a bar never reflows as the lane fills.
pub(crate) const QUEUE_CELL_FREE: char = '\u{25AF}';

/// A **waiting** lane-mate's pip, drawn behind the bar in a lane's `Usage` cell (U+2219,
/// bullet operator) — EAW *Neutral*, one cell everywhere, like the two bar glyphs, and
/// deliberately a *round* dot a size class below them: a waiter stands outside the lane, not
/// inside it, so it must not read as one more bar cell even standing right beside them. Its round
/// neighbours are ruled out by width and by meaning — `•` (U+2022) and `●` (U+25CF) are EAW
/// *Ambiguous*, which a CJK-wide terminal draws two cells wide and would smear a long pip run
/// across the board, and `●` is already the [`Badge::Idle`] glyph at a bar cell's own size.
pub(crate) const QUEUE_PIP_WAITING: char = '\u{2219}';

/// The pips the field's floor **pays for**: past this many waiters a floor-width lane's dots
/// spill into [`queue_overflow_mark`], and a wider one simply draws more. Not a bound on what
/// is drawn — the pips are fitted to the field ([`queue_run`]) — and the `Waiting` count
/// carries the exact number either way.
const QUEUE_WAIT_MAX: usize = 4;

/// The pip field's **floor**: [`QUEUE_WAIT_MAX`] pips plus one cell for the overflow mark's
/// own `+`. The cells the bar may never take, whatever the lane's capacity — `waiting` moves on
/// every frame a run queues or is admitted, and a bar fitted to what the pips leave would
/// redraw itself under the operator's eyes.
const QUEUE_WAIT_CELLS: usize = QUEUE_WAIT_MAX + 1;

/// The **door** between a lane's bar and the runs standing outside it (U+254E, box drawings
/// light double dash vertical) between two spaces — three cells, drawn only when the row has
/// pips. EAW *Neutral*, unlike the solid `│` (U+2502, *Ambiguous*), and in the same
/// box-drawing family as the tree guides the list above already paints. It is what keeps two
/// [`queue_overflow_mark`]s in one row from reading as one run. A field that *opens* on the
/// door spells it [`QUEUE_FENCE_LEAD`] instead.
pub(crate) const QUEUE_FENCE: &str = " ╎ ";

/// [`QUEUE_FENCE`]'s display width, the third of the three the field's floor pays for.
const QUEUE_FENCE_W: usize = 3;

/// The door again, for the one row that **opens** its field with it: a bar-less lane
/// ([`queue_bar_cells`]) has no bar for the door to stand after, and a field opening on a
/// space would break [`queue_compose`]'s left flush — the same rule [`queue_run`] already
/// keeps for a mark with no glyph before it. Two cells, so a bar-less field buys one pip cell
/// more than a barred one at the same width.
pub(crate) const QUEUE_FENCE_LEAD: &str = "╎ ";

/// [`QUEUE_FENCE_LEAD`]'s display width, the share a bar-less field spends on its door.
const QUEUE_FENCE_LEAD_W: usize = 2;

/// The bar cells the field's floor **pays for**. Not a bound on what is drawn: a lane of any
/// declared capacity draws one cell per unit of capacity for as many as the field holds ([`queue_run`]), and
/// this is only the share [`QUEUE_USAGE_MIN`] guarantees it at the section's own floor.
const QUEUE_BAR_MAX: usize = 8;

/// The "and `N` more behind them" mark a run that did not fit ends with: `" +{hidden}"`, the
/// leading space included, so it never abuts the last glyph it stands for. ASCII, so its
/// `len()` is its cell width. Shared by both of a lane's runs — the bar's rides the free
/// cells' range and the pips' the waiting one, which is what lets both be cut in the same row.
fn queue_overflow_mark(hidden: usize) -> String {
    format!(" +{hidden}")
}

/// Draw `n` things into `budget` cells: all of them when they fit, else as many as fit beside
/// a [`queue_overflow_mark`] naming the rest. Scans down from `budget` rather than solving for
/// `k`, because `N`'s digit count changes with `k` (9 drawn leaves `+31`, 10 leaves `+30`, and
/// at a budget of 12 only one of those fits). Returns the drawn cells and the mark's count.
///
/// A budget too small for even one glyph beside its mark draws **nothing** — `(0, None)`, not
/// a mark alone, which would open the field with a space and break [`queue_compose`]'s left
/// flush. Total by construction, so a hand-built [`QueueCols`] saturates to a blank field
/// rather than underflowing. **Pure**.
fn queue_run(n: usize, budget: usize) -> (usize, Option<usize>) {
    if n <= budget {
        return (n, None);
    }
    (1..=budget)
        .rev()
        .find(|&k| k + queue_overflow_mark(n - k).len() <= budget)
        .map_or((0, None), |k| (k, Some(n - k)))
}

/// How many bar cells a lane of `capacity` **holding** `held` draws into `budget`, and how
/// many that left over. One cell per **holder**, and one per unit of free capacity the declared capacity
/// still has — the wider of the two — fitted through [`queue_run`]. It targets the holders and not
/// just the capacity because a narrowing never evicts a live guard
/// ([`afkd_engine::queue::QueueSlot::set_capacity`]), so a lane draining a narrow holds more
/// than it is wide and a bar clamped to the capacity would contradict the `Held` cell three
/// columns to its right. **No bar at all** only where there is neither capacity nor a holder to
/// picture — a capacity of `0` holding nothing, and an unknown capacity (`None`, ADR-0079 §2h)
/// holding nothing — which falls out of the arithmetic, since [`queue_run`] answers
/// `(0, None)` for a target of `0` at every budget. That is the absence of a *bar*, not of a
/// picture: whoever stands outside the door is drawn by [`queue_lane_line`] either way. A
/// skewed wire number comes in saturated, so it is bounded by the budget instead of becoming a
/// cell count.
pub(crate) fn queue_bar_cells(
    capacity: Option<u32>,
    held: usize,
    budget: usize,
) -> (usize, Option<usize>) {
    let places = capacity.map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
    queue_run(places.max(held), budget)
}

/// One column of the `Queues` section's **own** table — the section's [`COLUMN_ORDER`], and
/// the single source both its header line and its lane lines resolve their column origins
/// through.
///
/// The section deliberately does **not** ride the list's grid. A lane is not a service: sizing
/// its identity against the `Service` column let one long lane name widen every service row's
/// cell, and pinning its numbers to the `State` column's x spent the last of that column's
/// budget. These five columns are laid from column **0** with
/// [`COLUMN_SPACING`](crate::shell::COLUMN_SPACING) between them — the same gutter the list
/// above spends between its own — and every one of them flushes **left**, so each cell starts
/// under its header's first letter (`docs/tui-style.md` §6) — the three counts included, with
/// no carve-out left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueColumn {
    /// The lane's identity: [`QUEUE_LANE_GLYPH`], one space, the lane name. Fit to the
    /// section's **own** lane names — the widest of them plus the prefix ([`queue_cols`]) —
    /// and to nothing else on the board: it never reads a service name.
    Queue,
    /// The usage picture: the lane's bar of held/free cells, its pips one space
    /// behind them. The section's **slack sink**: it takes every cell the name column and the
    /// counted three leave of the width, floored at [`QUEUE_USAGE_MIN`] — the width it had
    /// when it was fixed — so the field opens one gutter right of the longest lane name and
    /// `name → bar → pips` reads as one run.
    Usage,
    /// The lane's capacity — the number `h`/`l` move — or `?` when the daemon has sent none.
    Capacity,
    /// How many runs hold the lane right now.
    Held,
    /// How many runs stand outside the lane's door, and the pips picturing them.
    Waiting,
}

/// The section's columns, left to right — [`COLUMN_ORDER`]'s twin for the queue table.
pub(crate) const QUEUE_COLUMN_ORDER: [QueueColumn; 5] = [
    QueueColumn::Queue,
    QueueColumn::Usage,
    QueueColumn::Capacity,
    QueueColumn::Held,
    QueueColumn::Waiting,
];

/// Where the `Usage` field sits in [`QUEUE_COLUMN_ORDER`] — folded **out of the order** at
/// compile time rather than typed, so inserting a sixth column moves the offset
/// [`queue_lane_line`] builds its [`UsageRanges`] off with the table, and dropping the column
/// stops the build rather than shifting a hue onto a number.
const QUEUE_USAGE_COL: usize = {
    let mut i = 0;
    while i < QUEUE_COLUMN_ORDER.len() && !matches!(QUEUE_COLUMN_ORDER[i], QueueColumn::Usage) {
        i += 1;
    }
    assert!(
        i < QUEUE_COLUMN_ORDER.len(),
        "the section's order holds its `Usage` column"
    );
    i
};

impl QueueColumn {
    /// The column's header label — Title-case (ADR-0032), guarded alongside every other label
    /// set by the one shared casing source
    /// ([`assert_title_case_labels`](crate::legend::assert_title_case_labels)).
    pub(crate) fn label(self) -> &'static str {
        match self {
            QueueColumn::Queue => "Queue",
            QueueColumn::Usage => "Usage",
            QueueColumn::Capacity => "Capacity",
            QueueColumn::Held => "Held",
            QueueColumn::Waiting => "Waiting",
        }
    }

    /// The column's width in display cells, given the section's two folded **elastic** widths
    /// ([`queue_cols`]). Keyed by variant with no `_` arm, so a sixth column cannot be added
    /// without choosing one — the shape [`Column::align`] already has.
    fn width(self, cols: QueueCols) -> usize {
        use unicode_width::UnicodeWidthStr;
        match self {
            QueueColumn::Queue => cols.name,
            QueueColumn::Usage => cols.usage,
            // Their labels are wider than the counts beneath them (`MAX_QUEUE_CAPACITY`
            // is 32, so the capacity is never three digits, and a `Waiting` count only outgrows
            // its label past six digits — where it is the last column anyway), so the label
            // is the width.
            QueueColumn::Capacity | QueueColumn::Held | QueueColumn::Waiting => {
                UnicodeWidthStr::width(self.label())
            }
        }
    }
}

/// The floor for the elastic [`QueueColumn::Queue`] column: the `"Queue"` label plus one
/// cell of breathing room — the same `+1` rule `shell::SERVICE_COL_MIN` spends on the list's
/// own identity column. Below `QUEUE_NAME_COL_MIN + queue_floor_cols()` the section overruns
/// its pane rather than giving up a number cell; the name elides and nothing else moves.
pub(crate) const QUEUE_NAME_COL_MIN: usize = 6;

/// The lane prefix's display width: [`QUEUE_LANE_GLYPH`] (two cells) plus its one space. The
/// byte offset the lane name starts at inside its cell is the prefix's *byte* length, which is
/// not this — [`queue_lane_line`] composes the range rather than measuring it.
pub(crate) const QUEUE_LANE_PREFIX_W: usize = 3;

/// The [`QueueColumn::Usage`] floor: the bar cells the floor pays for, the fence, then the pip
/// field's own floor — so an eight-cell bar, its door and a `+`-marked wait fit exactly, a
/// blank field keeps its columns, and nothing right of it moves as runs queue and are
/// admitted. Folded from the three rather than typed, so the width it never goes below is the
/// width the three of them cost.
const QUEUE_USAGE_MIN: usize = QUEUE_BAR_MAX + QUEUE_FENCE_W + QUEUE_WAIT_CELLS;

/// The section's two **elastic** column widths, folded together by [`queue_cols`] and threaded
/// as one `Copy` pair — so no caller can resolve one against a stale other and lay the header
/// line and its lanes on two different ladders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueCols {
    /// [`QueueColumn::Queue`]: the content fit over the section's own lane names.
    pub(crate) name: usize,
    /// [`QueueColumn::Usage`]: every cell the other four columns and their gutters leave.
    pub(crate) usage: usize,
}

/// What the section costs past its name column with `Usage` at its own floor: the four other
/// columns plus the four gaps between the five — **47** cells, so a lane named `ops.gpu`
/// needs `10 + 47` columns for its row to paint whole. Folded from [`QUEUE_COLUMN_ORDER`]
/// rather than typed, so a sixth column cannot leave a stale constant behind. The fold passes
/// a **literal** pair, never [`queue_cols`]'s — which is derived from this, and would recurse.
pub(crate) fn queue_floor_cols() -> usize {
    let floor = QueueCols {
        name: 0,
        usage: QUEUE_USAGE_MIN,
    };
    let cells: usize = QUEUE_COLUMN_ORDER.iter().map(|c| c.width(floor)).sum();
    cells + crate::shell::COLUMN_SPACING as usize * (QUEUE_COLUMN_ORDER.len() - 1)
}

/// The section's two elastic column widths at list content width `content_w`, over a board
/// whose widest lane name measures `widest_lane` display cells.
///
/// `Queue` is the **content fit**: the lane prefix plus that widest name, floored at
/// [`QUEUE_NAME_COL_MIN`] and capped at whatever the section's floor
/// ([`queue_floor_cols`]) leaves of the width. `Usage` is the **sink**: everything past that
/// name column, the three counts and the four gutters, floored at [`QUEUE_USAGE_MIN`]. So the
/// five columns and four gutters sum to `content_w` exactly and the section reaches the
/// terminal's right edge instead of parking the remainder there — the same stretch the list
/// above spends its own slack on, on its own ladder (ADR-0025, 2026-09-10).
///
/// The section reads its **own** lanes and **never** the list's services: a service name
/// reaches nothing here, and a lane added, dropped or renamed moves the bar's x and nothing
/// else — past the floor each count's origin is `content_w` minus a constant, so no lane can
/// move a number. It reads no view state either, so the section's lines are byte-identical
/// across the `v` toggle.
///
/// The two floors are what keep the degenerate path whole: a model whose pane width the shell
/// has not stamped yet reads `0`, where the name elides and the four cells after it still
/// paint — `an_unstamped_model_still_composes_a_whole_line` pins it. Because `Usage` is the
/// only column the stretch adds to, every width at or below the board's own content floor
/// composes the pre-stretch picture
/// (`the_stretch_is_purely_additive_below_its_floor`).
pub(crate) fn queue_cols(content_w: usize, widest_lane: usize) -> QueueCols {
    let cap = content_w.saturating_sub(queue_floor_cols());
    let name =
        (QUEUE_LANE_PREFIX_W + widest_lane).clamp(QUEUE_NAME_COL_MIN, cap.max(QUEUE_NAME_COL_MIN));
    // What the width owes past the two elastic columns: the three counts and the four gutters.
    let rest = queue_floor_cols() - QUEUE_USAGE_MIN;
    let usage = content_w.saturating_sub(name + rest).max(QUEUE_USAGE_MIN);
    QueueCols { name, usage }
}

/// Lay `cells` over [`QUEUE_COLUMN_ORDER`] at the section's elastic widths `cols`: each padded
/// to its column's width and joined with [`COLUMN_SPACING`](crate::shell::COLUMN_SPACING)
/// spaces, then right-trimmed. Returns the composed line and each column's **byte start**
/// inside it, index-aligned with [`QUEUE_COLUMN_ORDER`].
///
/// The pad is by **display width**, not `{:w$}`'s char count, so a CJK lane name does not
/// smear every column after it. The trim is lossless — nothing sits right of the last column,
/// and a trailing run of spaces would otherwise leak into the DTO, the page's `pre` cell and
/// every string assertion. Both the header line and every lane line go through here, so a
/// column origin the header paints is by construction the one the lanes paint.
///
/// The starts are recorded on the **untrimmed** line, which is sound because the trim can only
/// ever reach past the last column: `Waiting` always paints its count, flush at that column's
/// own first cell, so no start — and so no [`UsageRanges`] built off one — can be moved by it.
/// An editor who lets the last column go blank has to revisit that. **Pure**.
fn queue_compose(
    cols: QueueCols,
    cells: [String; QUEUE_COLUMN_ORDER.len()],
) -> (String, [usize; QUEUE_COLUMN_ORDER.len()]) {
    use unicode_width::UnicodeWidthStr;
    let mut line = String::new();
    let mut starts = [0usize; QUEUE_COLUMN_ORDER.len()];
    for (i, (col, cell)) in QUEUE_COLUMN_ORDER.iter().zip(&cells).enumerate() {
        if i > 0 {
            line.push_str(&" ".repeat(crate::shell::COLUMN_SPACING as usize));
        }
        starts[i] = line.len();
        line.push_str(cell);
        let pad = col
            .width(cols)
            .saturating_sub(UnicodeWidthStr::width(cell.as_str()));
        line.push_str(&" ".repeat(pad));
    }
    (line.trim_end().to_string(), starts)
}

/// The section's **header** line at the section's elastic widths `cols`: the five
/// [`QueueColumn::label`]s in their own columns. The shell paints it bold — the same weight
/// `render_list` gives the list's own column-header row. **Pure**.
pub(crate) fn queue_header_line(cols: QueueCols) -> String {
    queue_compose(cols, QUEUE_COLUMN_ORDER.map(|c| c.label().to_string())).0
}

/// One **lane** line at the section's elastic widths `cols`, the byte range the displayed name
/// occupies inside it, and the [`UsageRanges`] of its `Usage` field's four runs — all of them
/// composed from the byte lengths this builds, never searched for (the shape
/// [`group_row_label`] and the service arm both use), so the shell can hue the bar's cells
/// without re-deriving structure from rendered text.
///
/// ```text
/// Queue         Usage              Capacity   Held   Waiting
/// 🧵 ops.gpu   ▮▮▯ ╎ ∙            3          2      1
/// 🧵 bulk       ▯▯▯▯ +28           32         0      0
/// ```
///
/// The `Queue` cell is [`QUEUE_LANE_GLYPH`] + one space + the lane name, elided to the column
/// through the tree's shared width helper — so a name too long for the fold's cap loses its
/// tail to `…` and the four **numbers** can never be elided.
///
/// The bar pictures its **holders**: [`QUEUE_CELL_HELD`] once per holder and then
/// [`QUEUE_CELL_FREE`] for each unit of capacity the declared capacity still leaves free, so its filled run is
/// always exactly `held` and a lane still **draining a narrow** (`held` may exceed the new
/// capacity) grows past its capacity rather than contradicting the number three columns to its
/// right. Two lanes reading `▮▮` — one two wide and full, one one wide and over-held — are told
/// apart by the exact `Capacity` cell beside them; the bar and `Held` can no longer
/// disagree, which is the only thing the bar is read against. The pips picture the
/// line **outside** the door — one [`QUEUE_PIP_WAITING`] per waiting lane-mate — because two
/// lanes reading `▮▮▮` look identical at a glance whether one has nothing queued and the other
/// has nine runs stacked behind it, which is exactly the moment the operator reaches for `l`.
/// They ride **directly behind the bar**, inside the same `Usage` field with only
/// [`QUEUE_FENCE`] between them, so the lane's whole story reads left to right in one place:
/// `∙` is still deliberately *not* a bar cell, and the distinct round glyph plus that door is what
/// says so now that the header stands over both.
///
/// Both runs are **fitted to the field**, through the one fold [`queue_run`]: each draws all of
/// itself when it fits and otherwise as many as fit beside a [`queue_overflow_mark`] naming the
/// rest, so a lane of any declared capacity up to `MAX_QUEUE_CAPACITY` draws one cell per unit of
/// capacity wherever the column has room and the picture is self-contained at every width. Both may be
/// cut in the same row; the fence is what keeps the two marks from reading as one run. The
/// exact numbers under `Capacity` and `Waiting` are never fitted to anything.
///
/// The bar's budget is a **reservation** — the field less the fence and
/// [`QUEUE_WAIT_CELLS`] — computed without reading `waiting`, so a lane with an empty queue
/// does not spread into the pip field and a run queueing or being admitted never redraws the
/// bar. The pips then take the true remainder, which is why a short bar's slack reaches them
/// but a long one's absence of waiters never reaches the bar. The field is contained inside its
/// own floor ([`QUEUE_USAGE_MIN`] pays for [`QUEUE_BAR_MAX`] cells, the fence and the pips), so
/// no other column and no other row moves.
///
/// A lane that draws no bar ([`queue_bar_cells`] — no capacity **and** no holder) still
/// draws whoever waits: it opens the field with the [`QUEUE_FENCE_LEAD`] door and stacks its
/// pips behind it, with nothing inside. The **door** is what says those dots are not bar cells, so
/// drawing it is what makes the pips safe to draw — and a paused lane's queue is its whole
/// story, the one live fact left on the row. A lane paused at `0` with a run **still in
/// flight** is not that lane: it draws that run's cell and opens on the after-bar
/// [`QUEUE_FENCE`] like any barred one. The field is blank in exactly one case: no bar
/// **and** nobody waiting, which is where blankness is honest. The columns after it never
/// move either way.
///
/// A bar-less field spends two cells on its door where a barred one spends three, so un-pausing
/// a lane re-cuts a long pip run — `╎ ∙∙∙∙∙∙∙` at a capacity of `0` holding nothing becomes
/// `▮ ╎ ∙∙∙∙ +2` once it is a cell wide and holds it, and admitting the first run off a paused
/// lane's queue does the same. The lane changed, so the picture is allowed to; the alternative
/// is padding a bar-less field out to [`QUEUE_BAR_MAX`] and spending eight cells to picture a
/// lane that has none.
///
/// A resolved capacity of `None` means the daemon has sent none for any member of the lane
/// (wire skew, or a card that learned its lane from a live `Queued` event): the cell reads `?`
/// rather than emptying — a blank column mid-row would read as a paint fault. (The info view's
/// `Queue` row can omit it because it is prose; this is a column, so it keeps the column and
/// says it does not know.) Neither answer decides the bar: an unknown capacity resolves to a
/// capacity of `0`, so a `?` lane draws its holders' cells, and nothing if it has none.
/// `Some(0)` is not that case: it is a capacity the lane really holds, so the cell reads `0` and
/// the bar is left to whoever still holds it (ADR-0079 §2h). **Pure**.
pub(crate) fn queue_lane_line(
    cols: QueueCols,
    lane: &str,
    capacity: Option<u32>,
    held: usize,
    waiting: usize,
) -> (String, Range<usize>, UsageRanges) {
    let prefix = format!("{QUEUE_LANE_GLYPH} ");
    let name = crate::treeview::truncate_width(lane, cols.name.saturating_sub(QUEUE_LANE_PREFIX_W));
    let name_range = prefix.len()..prefix.len() + name.len();
    // The bar's share of the field is reserved, not fitted to what the pips leave: `waiting`
    // is read only below, so a run queueing or being admitted cannot move a bar cell.
    let bar_budget = cols.usage.saturating_sub(QUEUE_FENCE_W + QUEUE_WAIT_CELLS);
    let (cells, bar_hidden) = queue_bar_cells(capacity, held, bar_budget);
    let filled = held.min(cells);
    // Both bar glyphs and the mark are width 1 per cell, so the field's pad out to its column
    // width is `queue_compose`'s ordinary one — and `cells == 0` makes the whole field that pad.
    let mut bar: String = std::iter::repeat_n(QUEUE_CELL_HELD, filled)
        .chain(std::iter::repeat_n(QUEUE_CELL_FREE, cells - filled))
        .collect();
    // The mark is ASCII, so its `len()` is its cell width — the bar's own drawn width.
    let mut bar_w = cells;
    if let Some(n) = bar_hidden {
        let mark = queue_overflow_mark(n);
        bar_w += mark.len();
        bar.push_str(&mark);
    }
    // A bar-less lane has no bar to move, so its pips take the whole field less the door it
    // opens on; otherwise they take whatever the bar and the fence left, which is at least the
    // floor the bar's budget kept back for them. The arm branches on `cells` alone: with
    // nobody waiting `queue_run` answers `(0, None)` at any budget, so the empty-pips guard
    // below composes the blank field without a second condition to keep in sync.
    let door = if cells == 0 {
        QUEUE_FENCE_LEAD
    } else {
        QUEUE_FENCE
    };
    let pip_budget = if cells == 0 {
        cols.usage.saturating_sub(QUEUE_FENCE_LEAD_W)
    } else {
        cols.usage.saturating_sub(bar_w + QUEUE_FENCE_W)
    };
    let (dots, pip_hidden) = queue_run(waiting, pip_budget);
    let mut pips: String = std::iter::repeat_n(QUEUE_PIP_WAITING, dots).collect();
    if let Some(n) = pip_hidden {
        pips.push_str(&queue_overflow_mark(n));
    }
    let number = match capacity {
        Some(n) => n.to_string(),
        None => "?".to_string(),
    };
    // Kept before the field swallows them: the four ranges below are pure arithmetic on the
    // byte lengths composed here, never a search through the line for a glyph.
    let (bar_len, pips_len) = (bar.len(), pips.len());
    // No pips, no door: a bar-less lane nobody waits on must be exactly blank — no door
    // standing on its own — and a waiter-less barred one must not carry a trailing space into
    // `queue_compose`'s right-trim.
    let usage = if pips.is_empty() {
        bar
    } else {
        format!("{bar}{door}{pips}")
    };
    let usage_len = usage.len();
    let (line, starts) = queue_compose(
        cols,
        [
            format!("{prefix}{name}"),
            usage,
            number,
            held.to_string(),
            waiting.to_string(),
        ],
    );
    // `free` closes on `bar_len`, which counts the bar glyphs **and** the bar's own mark but
    // not the door; `waiting` is written from the field's **end**, so it lands right whatever
    // the bar did. A bar-less lane has `bar_len == 0`, so `held` and `free` are both empty at
    // the field's own offset and the door — whichever spelling was composed — opens it.
    let start = starts[QUEUE_USAGE_COL];
    let held_end = start + filled * QUEUE_CELL_HELD.len_utf8();
    let fence_start = start + bar_len;
    let fence_len = if pips_len == 0 { 0 } else { door.len() };
    let ranges = UsageRanges {
        held: start..held_end,
        free: held_end..fence_start,
        fence: fence_start..fence_start + fence_len,
        waiting: start + usage_len - pips_len..start + usage_len,
    };
    (line, name_range, ranges)
}

/// The connector a tree row at `depth` draws before its own glyph: none at the root (the
/// list's top level draws flush), else `└─`/`├─` by whether it is its parent's last visible
/// child. Shared by the group-header and service arms so a header and a member at the same
/// depth hang off the same elbow.
fn tree_connector(depth: usize, last: bool) -> Connector {
    match (depth, last) {
        (0, _) => Connector::None,
        (_, true) => Connector::Last,
        (_, false) => Connector::Mid,
    }
}

/// The ancestor **guide columns** of every row in `rows`, index-aligned with it (ADR-0073).
///
/// `guides[i].len() == depth.saturating_sub(1)` for a tree row: a **root** row (`depth == 0`)
/// draws no connector and no guides, a depth-1 row draws its connector at column 0 and no
/// guides, and every deeper row gets one [`TREE_GUIDE_W`]-cell column per *strict* ancestor
/// below the root — the run tree's own rule ([`TreeRow::guides`](crate::treeview::TreeRow)),
/// drawn by its own `connector_prefix`. A [`VisibleRow::Peek`] additionally gets its **parent
/// service's** column (a peek hangs under the service, not beside it), so `guides.is_empty()`
/// is exactly "top-level" for every row kind.
///
/// Reconstructed here rather than carried on the row because `VisibleRow` is `Copy` (no
/// `Vec` per row). The reconstruction is exact for a DFS pre-order sequence — which
/// [`build_rows`](DashboardModel::build_rows) is by construction — and reads nothing but each
/// row's `(depth, last)`, the two facts the flatten owns.
fn tree_guides(rows: &[VisibleRow<'_>]) -> Vec<Vec<Guide>> {
    // The `last` flag of the currently-open ancestor at each depth, indexed by depth. An
    // ancestor that was *not* its parent's last child still has a sibling below it, so its
    // column draws the `│` continuation.
    let mut last_at: Vec<bool> = Vec::new();
    let columns = |last_at: &[bool]| -> Vec<Guide> {
        last_at
            .iter()
            .skip(1)
            .map(|&last| Guide::fixed(!last))
            .collect()
    };
    rows.iter()
        .map(|row| match row {
            VisibleRow::Group { depth, last, .. } | VisibleRow::Service { depth, last, .. } => {
                last_at.truncate(*depth);
                let guides = columns(&last_at);
                last_at.push(*last);
                guides
            }
            // A peek is not a tree node: it reads the stack (which still ends with its parent
            // service's own flag) but never pushes to it.
            VisibleRow::Peek { .. } => columns(&last_at),
            // The `Queues` section hangs off no tree node — it sits below the whole tree and
            // nothing follows it — so its rows (its blank separator included) draw no guide
            // and leave the stack alone.
            VisibleRow::Spacer | VisibleRow::QueuesHeader | VisibleRow::Queue { .. } => Vec::new(),
        })
        .collect()
}

/// The indent gutter prefixing an activity-peek row (the service-tree third expand level),
/// drawn so the peek's `▏` body bar descends from the parent service's **icon** — under the
/// icon's last cell, where every other tree guide hangs off its node. For a **grouped** member
/// it leads with its [`tree_guides`] columns — one per ancestor plus the parent's own, each a
/// `│  ` continuation while a sibling still follows below, else three blanks — while a
/// **top-level** (bare, un-namespaced) service has no columns at all and leads with `lead`, the
/// caller's view-keyed [`top_level_lead`] — the same lead its service row carries, so the peek
/// descends from wherever that icon landed ([`TREE_TOP_LEVEL_INDENT`] in the grouped tree, empty
/// in the flat overview). Only that arm spends `lead`; a grouped member's lead *is* its guide
/// columns. After the guides it reserves the parent's icon
/// width **minus one** — `icon_width − 1` spaces (the `▏ ` body bar already spans two cells and
/// its `▏` lands the icon's last cell) — then the body bar, so the bar sits at
/// `connector + (icon_width − 1)` = the icon's last-cell column on the service row above. With
/// connector width `c` and icon width `i` the bar spans `[c + i − 1, c + i]` and an unmarked
/// service row's name starts at `c + i + 1` (icon, one space, name — no reconcile-marker slot is
/// reserved), so the peek content just right of the bar lands **exactly under the name** while the
/// bar still descends from the icon: both hold, no compromise. Under an orphan/stale parent the
/// marker widens that row's prefix, so its name shifts right by the marker's width and its peek
/// content sits that far left of it. Measured, not a blind `+N`, so a 1-cell custom icon reserves
/// nothing and its bar lands right under the icon; `saturating_sub` guards the (prod-unreachable)
/// zero-width icon. Built from the same tree glyph consts the service connectors use.
fn peek_gutter(lead: &str, guides: &[Guide], icon_width: usize) -> String {
    let reserve = " ".repeat(icon_width.saturating_sub(1));
    if guides.is_empty() {
        return format!("{lead}{reserve}{TREE_BODY_BAR}");
    }
    format!(
        "{}{reserve}{TREE_BODY_BAR}",
        crate::treeview::connector_prefix(guides, Connector::None)
    )
}

/// The one canonical **composite** (≥ 60s) duration shape: two units, a **space** between
/// them, **no** zero-padding, and a **dropped** trailing zero unit — `"1m 1s"`, `"16m 40s"`,
/// `"1h 2m"`, but a whole `hi` reads as the single unit (`"1m"`, `"10m"`, `"1h"`, `"3d"`,
/// never `"1m 0s"`/`"10m00s"`). Both [`format_elapsed`] and [`format_took`](crate::treeview::format_took)
/// route their ≥ 60s tiers through here, handing the two components they chose, so the TOOK
/// column and the `Last Activity` cell render a byte-identical string for the same duration
/// and can never drift again. Each caller still owns its own **tier selection** (TOOK caps at
/// hours, elapsed rolls to days) and its own sub-minute band; this renderer owns only the shape.
pub(crate) fn format_two_units(hi: u64, hi_unit: char, lo: u64, lo_unit: char) -> String {
    if lo == 0 {
        format!("{hi}{hi_unit}")
    } else {
        format!("{hi}{hi_unit} {lo}{lo_unit}")
    }
}

/// Format an elapsed duration as human text, the **two largest** units: `"45s"` under
/// a minute, `"1m 2s"` under an hour, `"4h 3m"` under a day, else `"3d 4h"`. A whole unit
/// drops the trailing zero (`"1m"`, `"1h"`, `"3d"` — not `"1m 0s"`). A coarse elapsed reads
/// better as words than as a clock.
///
/// The composite (≥ 60s) shape lives in [`format_two_units`], shared with the run tree's
/// `TOOK` column so the two never diverge; this formatter only picks the tier and keeps its
/// own sub-minute `{secs}s` band. Shared (`pub(crate)`) with the info view's `total run time`
/// row (ADR-0030), the header elapsed (`● Running 9h 7m` / `■ Quitting 3s`), and — since
/// ADR-0070's §3 amendment — the FUTURE-side `Next` countdown ([`next_cell`]) and the info
/// view's `Next run` row, which gave up their own coarse single-unit formatter to read this
/// one. (The log view's own `format_elapsed` is a *different*, clock-form formatter and stays
/// separate.) Note the seconds band (`< 60s`) and minutes band (`60s–3600s`) still show
/// seconds, so the header's *uptime* is jitter-free only at the hour+ scale — accepted (no
/// worse than the retired `up 9:07:13` clock, strictly better where the header lives), and
/// likewise accepted for the countdown. The header's *drain* elapsed starts at zero and
/// therefore lives in those bands: it **wants** the per-second motion, because a drain is a
/// clock the operator sits and watches, and `Quitting 0s` is the truth about a drain that
/// just began.
///
/// Shared (`pub(crate)`) with the shell's `every_fixed_column_holds_its_widest_cell` width-pin
/// test too, so the
/// reserved `NEXT_COL_WIDTH` and the values that must fit it read the one formatter.
pub(crate) fn format_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format_two_units(secs / 60, 'm', secs % 60, 's')
    } else if secs < 86_400 {
        format_two_units(secs / 3600, 'h', (secs % 3600) / 60, 'm')
    } else {
        format_two_units(secs / 86_400, 'd', (secs % 86_400) / 3600, 'h')
    }
}

/// The selection-aware footer (ADR-0025 §footer). Resolved **highest-precedence-first
/// via early returns** (slice 5), so the three affordances coexist without ambiguity:
///
/// 1. **filter-typing** (`Filter::Typing`): the filter prompt, e.g. `/ filter: dep_`
///    — so the user sees what they are typing and that a filter is on.
/// 2. **transient flash** (`model.flash_message(now)`): a live one-line
///    [`Notice`](crate::notice::Notice) (an ack, a refusal, a reload verdict), composed by
///    [`legend::flash_footer`](crate::legend::flash_footer) exactly as the run
///    and info views compose theirs. It sits at the
///    contextual level — it replaces the contextual footer but loses to the live
///    filter-typing prompt. A flash auto-expires, at which point the
///    footer reverts to the byte-for-byte same contextual string below.
/// 3. **normal contextual** (`Filter::Active`/`Off`): the keybinding hints for the selected
///    row and nothing else — it names neither the selection nor its state, both of which the
///    row's own cells carry a line or two above under the selection bar. An `Active`
///    filter additionally shows a compact `· /needle (esc)` affordance so a confirmed
///    filter never makes the contextual footer unreachable. No rows (an empty model,
///    or a filter matching nothing) yields just the hints + that affordance.
///
/// `s`/`x`/`t`/`r` are **state-gated** by the selected service (ADR-0026, as amended
/// 2026-08-12): the cell is always printed and the gate picks its *weight* — `s` is live
/// only when the service is stopped/ERR, `x` only when it is idle/busy (or wedged, where it
/// reads `force-stop`), and an inactive control key is **dimmed, not omitted**. The gate
/// moved from composition to rendering so the block of keys under the operator's eyes stops
/// reflowing every time the daemon moves the card. `Ctrl+R` reloads the config (ADR-0028),
/// `o` opens the log view (ADR-0027), `i` opens the info/detail view (ADR-0030), `/` finds,
/// `?` opens help, `q` quits.
///
/// Those glyphs are the **stock** spellings: every one is looked up in `keys` (the
/// effective keymap) by action, so a `keys { }` rebind moves the advertised key with
/// dispatch, and an unbound action drops its hint rather than advertising a key that does
/// nothing. That holds for the two prose sites too — the filter prompt's leading glyph and
/// the `(esc)` clear affordance.
///
/// **Quitting owns no branch here.** A drain is reported once, by the header
/// (`Quitting <elapsed> (n busy)`), and a wedged service can hold one for an hour — so the
/// footer keeps its normal contextual legend rather than spending the whole line
/// duplicating the header. What it drops is exactly the hints the input side refuses
/// (`keys::REFUSED_WHILE_QUITTING`: reload — the verbs a quit serves per service stay), and it
/// drops them *through* `keys` — a refused action reads as unbound — so no branch below
/// needs to know about the drain and none can advertise a dead key.
///
/// Returns the footer as a flat `Vec<Hint>`. The filter-typing prompt and a live flash
/// (precedences 1–2) are each a single [`Hint::Bare`] — dynamic prose that never whitens;
/// the contextual / no-selection branches (precedence 3) mix the trailing `Bare` affordance
/// with `Hint::Key` hints that whiten structurally, so a `[…]` a user types into a needle
/// is never dressed up as a key.
///
/// Those three branches also mark their **category seams** with [`Hint::Break`] — actions ·
/// inspect · view · global, cut along the keymap scopes — so the shell lays them out as a
/// column grid ([`legend::grid_rows`]) instead of wrapping at whatever atom happens to fit.
/// The markers are zero-width and stripped by the flat fallback.
fn footer(
    model: &DashboardModel,
    rows: &[Row],
    selected: Option<usize>,
    now: Instant,
    keys: Keys<'_>,
) -> Vec<Hint> {
    // Precedence 1 — while typing, the prompt owns the footer. Its leading glyph is the
    // `filter` key itself (a prose-embedded key is still a key, so it tracks a rebind);
    // an unbound `filter` interpolates empty, which is unreachable anyway — this state is
    // entered only *by pressing* that key.
    if let Filter::Typing(needle) = model.ui.filter() {
        let slash = keys.primary(act::LIST_FILTER).unwrap_or_default();
        return vec![Hint::bare(format!("{slash} filter: {needle}_"))];
    }
    // Precedence 2 — a live transient flash replaces the contextual footer. Placed before
    // the contextual build so expiry reverts to the byte-for-byte same contextual footer.
    if let Some(msg) = model.flash_message(now) {
        return crate::legend::flash_footer(&msg);
    }
    // Off / Active: the contextual footer, with a compact Esc-clear affordance when
    // Active (kept short to stay near the 74-col target frame). The affordance is a glued
    // `Bare` — its leading ` · ` connector lives in the string, so wrap keeps it welded to
    // the last key.
    // Both glyphs in the affordance are keymap-sourced like every other key: the leading
    // one is `filter`, the parenthesised one `filter_clear` — lowercased, keeping the
    // affordance's deliberately-lowercase prose convention (it is a `Bare`, so the
    // Title-case key-cell guard does not apply).
    let affordance = match model.ui.filter() {
        Filter::Active(needle) => {
            let slash = keys.primary(act::LIST_FILTER).unwrap_or_default();
            // An unbound clear key drops its whole parenthetical rather than printing an
            // empty `()` — a footer never advertises an unpressable key.
            let clear = match keys.primary(act::LIST_FILTER_CLEAR) {
                Some(key) => format!(" ({})", key.to_lowercase()),
                None => String::new(),
            };
            Some(Hint::bare(format!(" · {slash}{needle}{clear}")))
        }
        _ => None,
    };
    // The busy lens's state rides its own key cell — the `f follow ●/○` convention
    // (`docs/tui-style.md` §7), the glyph in the *label* so only the key whitens. Built once
    // for all three arms: it is the last cell of the movement/view category on each, and a
    // board lensed to zero rows lands on the **no-selection** arm, where this cell is the
    // only thing naming the key that undoes it.
    let busy = keys.hint(
        act::LIST_FILTER_BUSY,
        if model.is_busy_only() {
            "busy ●"
        } else {
            "busy ○"
        },
    );
    match selected.and_then(|i| rows.get(i)) {
        // A group header is selected: no operator/log/info keys apply (they are inert on a
        // group), so its footer carries only the keys that do work there — the collapse
        // toggle (verb reflecting the current state) plus the globals. It names nothing:
        // which row is selected is carried by the row's own background bar, a line or two
        // above, and a second printing costs the line that wraps first.
        Some(Row {
            kind: RowKind::Group { collapsed, .. },
            ..
        }) => {
            // The collapse hint names both `Enter` and the directional key for the current
            // state (`h` folds an expanded group, `l` opens a collapsed one, ADR-0066) — the
            // verb flips with state exactly as `s`/`x` do. Arrows stay in the help overlay.
            let collapse = if *collapsed {
                keys.hint_pair(act::LIST_PEEK, act::LIST_GROUP_EXPAND, "expand")
            } else {
                keys.hint_pair(act::LIST_PEEK, act::LIST_GROUP_COLLAPSE, "collapse")
            };
            // Operator hints lead (mirroring the service row's order), each advertised only
            // when ≥1 member can take it (ADR-0064) over the selected group's members — the
            // same `/`-filtered, subtree-folded set the header's rollup covers and an operator
            // key fans over; then the collapse toggle and the globals.
            // The lane keys are the one pair that does **not** fan out over the members:
            // `+`/`-` act on `selected_card()`, and a group header is not a card, so they are
            // always dim here.
            let mut hints = control_hints(&model.selected_targets(), false, false, keys);
            // Category seams (`Hint::Break`) cut the same way as the service arm, minus the
            // inspect category — no log/info/peek key applies to a group.
            hints.push(Hint::Break);
            hints.extend(collapse);
            hints.extend(
                [
                    keys.hint_pair(act::LIST_COLLAPSE_ALL, act::LIST_EXPAND_ALL, "fold all"),
                    // A group header only exists in grouped view, so this arm's flat hint
                    // always names the direction it can go: `flat`.
                    keys.hint(act::LIST_VIEW, "flat"),
                    keys.hint_pair(act::LIST_FIRST, act::LIST_LAST, "first/last"),
                    busy,
                    keys.hint(act::LIST_FILTER, "find"),
                ]
                .into_iter()
                .flatten(),
            );
            push_tail(&mut hints, keys, affordance);
            hints
        }
        Some(Row {
            kind: RowKind::Service { .. },
            ..
        }) => {
            // The copies the row's keys reach: the one card of a single service, or every live
            // copy of a multi-copy family (ADR-0047 #8, as amended 2026-10-20). Each cell is
            // live when **any** of them can take its key — the reading a group header gives
            // its members — which for one card is exactly its own per-badge gate, so a single
            // service's footer is unchanged.
            //
            // The footer names nothing and restates no state: the row it controls carries
            // both — its identity in the `service` cell, its state in the `State` cell — a
            // line or two above, under a selection bar that survives every shed rung, so a
            // second printing costs the line that wraps first. The arm opens flush at column
            // 0 on `s start` — four fixed cells in the `s x t r` order the operator reaches
            // for, whatever the badge is doing.
            //
            // A force-abandoned (poisoned) `Crashed` card refuses `s` (Decision 2); read the
            // flag off the selected card so both the footer and the dispatch gate
            // (`command_for_card`) read the same source of truth. `+ widen` / `- narrow` move
            // the selected service's **queue lane**, so they are gated on the selection naming
            // one rather than on its badge.
            let poisoned = model.selected_card().is_some_and(|c| c.poisoned);
            let on_a_lane = model.selected_card().is_some_and(|c| !c.queue.is_empty());
            let mut hints = control_hints(&model.selected_targets(), poisoned, on_a_lane, keys);
            // Category seams (`Hint::Break`): act on this service · inspect it · move around
            // the list · the daemon. `grid_rows` runs each down its own column, so the
            // grouping is spatial and a gated-off category is just a missing column.
            hints.push(Hint::Break);
            hints.extend(
                [
                    keys.hint(act::LIST_OUTPUT, "output"),
                    keys.hint(act::LIST_INFO, "info"),
                    // `Enter` (also `Space`) opens this service's activity peek (the third expand
                    // level) — a service-inspection gesture alongside `o output`/`i info`. Named only
                    // on a service row; a group header's footer advertises its own collapse verb
                    // instead. Directional keys stay group-nav (ADR-0066), so the peek toggle is
                    // Enter/Space only — the hint teaches it.
                    keys.hint(act::LIST_PEEK, "peek"),
                ]
                .into_iter()
                .flatten(),
            );
            hints.push(Hint::Break);
            hints.extend(
                [
                    keys.hint_pair(act::LIST_FIRST, act::LIST_LAST, "first/last"),
                    // The label names the view the key would switch *to* (the run view's
                    // `Tab tree`/`Tab log` precedent, `docs/tui-style.md` §7), so it reads as a
                    // destination rather than a state.
                    keys.hint(
                        act::LIST_VIEW,
                        if model.is_flat() { "grouped" } else { "flat" },
                    ),
                    busy,
                    keys.hint(act::LIST_FILTER, "find"),
                ]
                .into_iter()
                .flatten(),
            );
            push_tail(&mut hints, keys, affordance);
            hints
        }
        // A queue-lane row is selected: it is not a card, so every operator verb and every
        // inspect key is inert on it (the inspect category is absent, as on the group arm).
        // What *does* work there is the pair of lane verbs, so they lead the arm; the rest is
        // movement/view and the globals. It names no lane — the selection bar does that.
        Some(Row {
            kind: RowKind::Queue { .. },
            ..
        }) => {
            let mut hints: Vec<Hint> = [
                keys.hint(act::QUEUE_ROW_NARROW, "narrow"),
                keys.hint(act::QUEUE_ROW_WIDEN, "widen"),
            ]
            .into_iter()
            .flatten()
            .collect();
            hints.push(Hint::Break);
            hints.extend(
                [
                    keys.hint_pair(act::LIST_FIRST, act::LIST_LAST, "first/last"),
                    // A lane row exists in **both** views, so the label is state-keyed like
                    // the service arm's — a fixed word would lie in one of them.
                    keys.hint(
                        act::LIST_VIEW,
                        if model.is_flat() { "grouped" } else { "flat" },
                    ),
                    busy,
                    keys.hint(act::LIST_FILTER, "find"),
                ]
                .into_iter()
                .flatten(),
            );
            push_tail(&mut hints, keys, affordance);
            hints
        }
        // No selection: start/stop/restart need a selection, so they are omitted; the
        // remaining keys are all global. A peek row, the section's blank spacer and the
        // `Queues` section header are never the selected row (the cursor skips all three), so
        // a `Some` of any of them here is unreachable — it falls back to this global footer.
        None
        | Some(Row {
            kind: RowKind::Peek { .. } | RowKind::Spacer | RowKind::QueuesHeader,
            ..
        }) => {
            // Category seams as on the service arm, minus the actions category — nothing here
            // acts on a selection.
            let mut hints: Vec<Hint> = [
                keys.hint(act::LIST_OUTPUT, "output"),
                keys.hint(act::LIST_INFO, "info"),
            ]
            .into_iter()
            .flatten()
            .collect();
            hints.push(Hint::Break);
            hints.extend(
                [
                    keys.hint_pair(act::LIST_FIRST, act::LIST_LAST, "first/last"),
                    busy,
                    keys.hint(act::LIST_FILTER, "find"),
                ]
                .into_iter()
                .flatten(),
            );
            push_tail(&mut hints, keys, affordance);
            hints
        }
    }
}

/// The globals that close every contextual footer arm — `reload`, help and quit, in a category
/// of their own — then the arm's filter `affordance`, if one is active.
fn push_tail(hints: &mut Vec<Hint>, keys: Keys<'_>, affordance: Option<Hint>) {
    hints.push(Hint::Break);
    hints.extend(
        [
            keys.hint(act::RELOAD, "reload"),
            keys.hint(act::HELP, HELP_LABEL),
            keys.hint(act::QUIT, "quit"),
        ]
        .into_iter()
        .flatten(),
    );
    hints.extend(affordance);
}

/// The operator cells for the selected row's `targets` — a service's copies, or a **group**'s
/// members (ADR-0064) — in the `s x t r` order, then the lane pair (ADR-0026 §key gating, as
/// amended 2026-08-12). Every cell is **always emitted** and the gate picks its weight — an
/// inapplicable control key is rendered dim, never dropped, so the footer's shape is a
/// constant of the arm and does not track the selection. Each is **live when at least one
/// target can take it**, folding the same `can_start`/`can_stop`/`can_run` (and the
/// not-`Stopping` restart) gates the dispatch reads — **including** the poison gate both `[s]`
/// and `[r]` carry, so a selection whose only otherwise-eligible targets are force-abandoned
/// advertises neither as live and never dispatches an empty batch — so the advertised key and
/// the fanned-out dispatch ([`top_command`](crate::top)) can never drift. A cell is missing
/// only when its action is **unbound**.
///
/// - `x` is a **single** cell for a single gesture. A `Stop` whose selection holds ≥1
///   `Stopping` target opens the force-confirm modal *instead of* writing a stop
///   (`crates/app/src/top.rs`, ahead of the fan-out arm; Decision 5 for a group), so `x` there
///   means force-stop and nothing else: the cell reads `force-stop` and is live. Otherwise it
///   reads `stop`, live exactly when a target can be stopped. One cell, one meaning — a mixed
///   group used to advertise `x stop` **and** `x force-stop` where pressing `x` could only
///   ever force.
/// - `poisoned` (the selected card is a force-abandoned `Crashed` one) adds an inert note after
///   `x`: rather than leave the operator guessing at the two muted slots (`[s]`, `[r]`), it
///   states why the card can't be started and what lifts the gate — its abandoned thread
///   finishing — under the ✕ Crashed glyph in the key column (like the orphan 🪦 marker), in
///   the same wording as the info-view `Recovery` row and the force-abandon modal so the
///   surfaces agree. It is a `Note`, not a key, and explains a state rather than holding a slot.
/// - `t run now` is live only when a run is (`can_run`, i.e. Idle), matching the `run_selected`
///   dispatch so the key is never inert when it reads live. `r restart` dims while a target is
///   draining (`Stopping`), matching the now-inert restart routing; a settled orphan keeps it
///   live (drop), and a force-abandoned card's restart is a daemon-side no-op.
/// - `+ widen` / `- narrow` are live exactly when `on_a_lane`: a card on a lane keeps them live
///   in every state — narrowing a lane a run is holding is legitimate and never interrupts it.
///   Last in the actions category, past the four per-service verbs: the lane is a level up from
///   the service.
fn control_hints(
    targets: &[&CardModel],
    poisoned: bool,
    on_a_lane: bool,
    keys: Keys<'_>,
) -> Vec<Hint> {
    let any = |pred: fn(&CardModel) -> bool| targets.iter().any(|c| pred(c));
    let mut hints = Vec::new();
    hints.extend(keys.hint_gated(
        act::LIST_START,
        "start",
        any(|c| c.badge.can_start() && !c.poisoned),
    ));
    hints.extend(if any(|c| matches!(c.badge, Badge::Stopping)) {
        keys.hint_gated(act::LIST_STOP, "force-stop", true)
    } else {
        keys.hint_gated(act::LIST_STOP, "stop", any(|c| c.badge.can_stop()))
    });
    if poisoned {
        hints.push(Hint::note("✕", crate::model::POISON_RECOVERY));
    }
    hints.extend(keys.hint_gated(act::LIST_RUN, "run now", any(|c| c.badge.can_run())));
    hints.extend(keys.hint_gated(
        act::LIST_RESTART,
        "restart",
        any(|c| !c.poisoned && !matches!(c.badge, Badge::Stopping)),
    ));
    hints.extend(keys.hint_gated(act::LIST_QUEUE_WIDEN, "widen", on_a_lane));
    hints.extend(keys.hint_gated(act::LIST_QUEUE_NARROW, "narrow", on_a_lane));
    hints
}

/// Format a token count by magnitude, so the usage counter reads compactly at any
/// scale: `<1000` verbatim (`"0"`, `"942"`), `<1_000_000` as thousands to one decimal
/// (`"1.2k"`, `"12.3k"`), else millions to one decimal (`"2.3M"`). The chosen unit is
/// the largest that keeps the leading number small (mirroring
/// [`narrate::format_duration`](afkd_engine::narrate::format_duration)'s magnitude rule).
pub(crate) fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// Format a byte count by magnitude for the host-load strip (ADR-0080), on
/// [`format_tokens`]' discipline one base over: powers of **1024**, one decimal below ten
/// (`"9.7G"`), none at or above (`"16G"`), suffixes `k`/`M`/`G`/`T`, and a bare integer
/// below `1024` (`"0"`, `"512"`).
///
/// **One** formatter for both memory and rates — the rate sites append `/s` — so a strip can
/// never spell 1.2 megabytes two ways. The rounding is applied *before* the ten-boundary
/// test, so `10 * 1024 - 1` reads `"10k"` rather than a four-cell `"10.0k"`.
pub(crate) fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["k", "M", "G", "T"];
    if n < 1024 {
        return format!("{n}");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let rounded = (value * 10.0).round() / 10.0;
    if rounded < 10.0 {
        format!("{rounded:.1}{}", UNITS[unit])
    } else {
        format!("{rounded:.0}{}", UNITS[unit])
    }
}

#[cfg(test)]
impl ListView {
    /// The footer rendered to plain text (the bracket-free `keys label` projection the
    /// shell paints) — lets the layout tests assert against a flat string with bracket-free
    /// needles. See [`crate::legend::render_text`].
    fn footer_text(&self) -> String {
        crate::legend::render_text(&self.footer)
    }

    /// The footer's key cells as `("keys label", live)`, in order — the axis a state gate
    /// moves now that it picks a cell's *weight* rather than its presence. Rendered through
    /// [`crate::legend::render_text`] so the needle a test writes is the string the shell
    /// paints; absence still reads as absence (an unbound action contributes nothing).
    fn footer_cells(&self) -> Vec<(String, bool)> {
        self.footer
            .iter()
            .filter_map(|h| match h {
                Hint::Key { live, .. } => {
                    Some((crate::legend::render_text(std::slice::from_ref(h)), *live))
                }
                _ => None,
            })
            .collect()
    }

    /// Whether the footer carries `cell` (`"s start"`), and if so whether it is live —
    /// `None` when the cell is not there at all, which is now only ever an unbound action or
    /// an arm that has no such key.
    fn footer_cell(&self, cell: &str) -> Option<bool> {
        self.footer_cells()
            .into_iter()
            .find(|(text, _)| text == cell)
            .map(|(_, live)| live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::ServiceEvent;
    use crate::keys::testkit::{keymap_of, stock, total_rebind};
    use crate::model::testkit::queue_board;
    use crate::model::CardModel;
    use crate::notice::Notice;
    use std::time::Duration;
    use unicode_width::UnicodeWidthStr;

    /// The list laid out against the **stock** keymap — what every test that is not about a
    /// rebind wants, so today's default glyphs are what they assert.
    fn list_view_stock(m: &DashboardModel, now: Instant) -> ListView {
        list_view(m, now, stock())
    }

    fn model() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "Manual", false),
                CardModel::seed("nightly_docs", "Every 1h", true),
            ],
        );
        // Stamp a real group so the seed renders as one `📜 afkd.conf` header over its two
        // members. A bare `CardModel::seed` leaves `group` empty, which now means the top
        // level (bare, un-namespaced) — an unstamped seed would drop the leading header these tests
        // pin. Production cards always carry a group.
        for card in &mut m.cards {
            card.group = "afkd.conf".to_string();
        }
        // The board boots flat (ADR-0066 amendment) and these tests read the grouped board, so
        // flip it; the groups were stamped after `seed`, so the collapse set is empty. These
        // tests read member rows and pin the historical boot selection on the first service, so
        // expand the leading header and step onto its first member.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the afkd.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
        m.apply_intent(crate::model::UiIntent::SelectDown); // land on the first service (row 1)
        m
    }

    fn view(m: &DashboardModel, now: Instant) -> ListView {
        list_view_stock(m, now)
    }

    /// The **service** rows of a view, in order — skipping the group header(s) the tree
    /// always leads with (ADR-0066). The stamped `model()`/`grouped()` seeds render one
    /// leading group header, so content assertions read `service_rows(&v)[i]` rather than
    /// `v.rows[i]` (which would land on the header). Absolute-position assertions that pin
    /// a specific row offset or the header itself stay on `v.rows`.
    fn service_rows(v: &ListView) -> Vec<&Row> {
        v.rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Service { .. }))
            .collect()
    }

    /// Park every card to `Badge::Idle` — a normal armed, waiting service. A bare
    /// `CardModel::seed` leaves the card `Badge::Starting`, which now renders the *large*
    /// executing diamond (🔷/🔶) via [`card_icon`]; structural render tests that pin the
    /// *small* 🔹/🔸 in exact strings park their cards so those glyphs stand. Applied
    /// per-test rather than in the shared `model()`/`grouped()` helpers, since the
    /// `Starting`-badge/footer assertions elsewhere depend on the seed default.
    fn park(m: &mut DashboardModel) {
        for card in &mut m.cards {
            card.badge = Badge::Idle;
        }
    }

    /// Fold an `Opened{Cmd}` for node `id` onto `service`'s run tree — a `run_cmd` leaf that
    /// starts executing (the `… | tail` buffered-command case the freeze guards). Directly
    /// applies rather than routing a whole daemon frame; the fold is what `has_open_leaf` reads.
    fn open_cmd(m: &mut DashboardModel, service: &str, id: u64) {
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        m.apply_trace(
            service,
            TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "tools/bcx 2>&1 | tail -40".into(),
                    detail: String::new(),
                },
                at: StampTime {
                    year: 2026,
                    month: 7,
                    day: 16,
                    hour: 9,
                    minute: 0,
                    second: 0,
                    millis: 0,
                },
            },
        );
    }

    /// Fold a `Closed{Ok}` for node `id` onto `service`'s run tree — the leaf finishes, so
    /// `has_open_leaf` goes false and the silent-age facet reappears.
    fn close_cmd(m: &mut DashboardModel, service: &str, id: u64) {
        use afkd_engine::trace::{NodeStatus, TraceEvent};
        m.apply_trace(
            service,
            TraceEvent::Closed {
                id,
                status: NodeStatus::Ok,
                elapsed_ms: 1,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
        );
    }

    /// The badge of a service row (panics on a group header — a test that reads a badge is
    /// asserting over a service).
    #[track_caller]
    fn badge_of(row: &Row) -> Badge {
        match row.kind {
            RowKind::Service { badge, .. } => badge,
            RowKind::Group { .. }
            | RowKind::Peek { .. }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => panic!("row has no badge"),
        }
    }

    /// Whether a service row carries the orphan flag (panics on a group header).
    #[track_caller]
    fn orphan_of(row: &Row) -> bool {
        match row.kind {
            RowKind::Service { orphan, .. } => orphan,
            RowKind::Group { .. }
            | RowKind::Peek { .. }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => panic!("row has no orphan flag"),
        }
    }

    /// Whether a service row carries the stale flag (panics on a group header).
    #[track_caller]
    fn stale_of(row: &Row) -> bool {
        match &row.kind {
            RowKind::Service { stale, .. } => *stale,
            RowKind::Group { .. }
            | RowKind::Peek { .. }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => panic!("row has no stale flag"),
        }
    }

    /// The in-flight run's elapsed a service row carries on its `▶ Busy` badge — `Some` only
    /// for a live `Busy` run, `None` otherwise (panics on a group header). The datum the
    /// `Last Activity` cell used to fold in as `busy {elapsed}`, now rendered on the badge.
    #[track_caller]
    fn elapsed_of(row: &Row) -> Option<String> {
        match &row.kind {
            RowKind::Service { elapsed, .. } => elapsed.clone(),
            RowKind::Group { .. }
            | RowKind::Peek { .. }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => panic!("row has no elapsed"),
        }
    }

    #[test]
    fn the_header_reads_identity_state_uptime_health_and_usage() {
        // The title bar as the shell paints it at a wide pane (` | ` stands for the measured
        // pad): the `afkd <daemon version>` identity, a skew segment naming this client's own
        // compile-time version only when the daemon's differs, the dot and state word, the
        // uptime through the shared two-unit `format_elapsed` (seconds dropped from an hour up,
        // so a 1s tick never jitters it), the `up`/`down` tally (no `down` while all are
        // alive), and the session's summed tokens and cost.
        const CLIENT: &str = env!("CARGO_PKG_VERSION");
        let line = |m: &DashboardModel, after: u64| {
            let p = plan_header(&view(m, m.started + Duration::from_secs(after)).header, 200);
            format!(
                "{}{}{}{} | {}",
                p.prefix,
                p.skew.unwrap_or_default(),
                p.dot,
                p.left_rest,
                p.right
            )
        };
        let skewed = |daemon: &str| {
            let mut m = model();
            m.version = daemon.into();
            m
        };
        let mut crashed = model();
        crashed.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            crashed.started,
        );
        let mut spent = model();
        for (service, tokens, cost) in [("deploy_stage", 1_200, 0.30), ("nightly_docs", 300, 0.04)]
        {
            spent.apply(
                ServiceEvent::AgentFinished {
                    service: service.into(),
                    turns: Some(1),
                    tokens: Some(tokens),
                    cost: Some(cost),
                },
                spent.started,
            );
        }
        // The right cluster names the daemon's target, here the seed's config.
        let calm = "0 tok · $0.00 · afkd.conf";
        // (case, model, seconds up → the line).
        let cases = [
            (
                "75s up",
                model(),
                75,
                format!("afkd {CLIENT} · ● Running 1m 15s · 2 up | {calm}"),
            ),
            (
                "one down",
                crashed,
                0,
                format!("afkd {CLIENT} · ● Running 0s · 1 up · 1 down | {calm}"),
            ),
            (
                "usage summed",
                spent,
                0,
                format!("afkd {CLIENT} · ● Running 0s · 2 up | 1.5k tok · $0.34 · afkd.conf"),
            ),
            (
                "under an hour",
                model(),
                330,
                format!("afkd {CLIENT} · ● Running 5m 30s · 2 up | {calm}"),
            ),
            (
                "hours drop seconds",
                model(),
                32_850,
                format!("afkd {CLIENT} · ● Running 9h 7m · 2 up | {calm}"),
            ),
            (
                "one tick later",
                model(),
                32_851,
                format!("afkd {CLIENT} · ● Running 9h 7m · 2 up | {calm}"),
            ),
            (
                "days",
                model(),
                274_320,
                format!("afkd {CLIENT} · ● Running 3d 4h · 2 up | {calm}"),
            ),
            (
                "a newer daemon",
                skewed("9.9.9"),
                0,
                format!("afkd 9.9.9 · top {CLIENT} · ● Running 0s · 2 up | {calm}"),
            ),
            (
                "an older daemon",
                skewed("0.0.1"),
                0,
                format!("afkd 0.0.1 · top {CLIENT} · ● Running 0s · 2 up | {calm}"),
            ),
        ];
        for (case, m, after, want) in cases {
            assert_eq!(line(&m, after), want, "{case}");
        }
        // No services: no rows, and a calm `0 up` (alive == total, so no `down`).
        let empty = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        let v = view(&empty, empty.started);
        assert!(v.rows.is_empty());
        assert!(plan_header(&v.header, 200).left_rest.ends_with("· 0 up"));

        // A drain measures itself, not the daemon's uptime: a daemon up 12h 7m reads that
        // while running, and the seconds-old drain once it quits — the number moves with the
        // state, and the uptime anchor is left alone.
        let mut m = model();
        let t0 = m.started;
        let up_since = t0 - Duration::from_secs(12 * 3600 + 7 * 60);
        m.up_since = up_since;
        assert_eq!(view(&m, t0).header.elapsed, "12h 7m");
        m.begin_quitting(t0);
        for (after, want) in [(0, "0s"), (45, "45s"), (90, "1m 30s"), (11_400, "3h 10m")] {
            let header = view(&m, t0 + Duration::from_secs(after)).header;
            assert_eq!(
                (header.state_word, header.elapsed.as_str()),
                ("Quitting", want)
            );
        }
        assert_eq!(m.up_since, up_since);

        for (tokens, want) in [
            (0, "0"),
            (942, "942"),
            (1_234, "1.2k"),
            (12_345, "12.3k"),
            (2_300_000, "2.3M"),
        ] {
            assert_eq!(format_tokens(tokens), want);
        }
    }

    /// A realistic/adversarial header fixture for the [`plan_header`] tests: M-scale tokens, a
    /// nonzero cost, an 11/13 tally (so `2 down` shows), and a remote endpoint.
    fn header_fixture() -> HeaderView {
        HeaderView {
            version: "0.1.238".into(),
            top_version: None,
            dot: '●',
            state_word: "Running",
            elapsed: "9h 7m".into(),
            status: HeaderStatus::Counts {
                alive: 11,
                total: 13,
            },
            tokens: "15.8M".into(),
            cost: 25.33,
            target: Some("198.51.100.4:7777".into()),
        }
    }

    #[test]
    fn plan_header_fills_the_pane_and_sheds_whole_segments() {
        // The pad is measured so the drawn spans fill the pane exactly (the dot is a `char`,
        // measured with the rest), the clusters never abut, and as the pane narrows the right
        // cluster sheds whole segments — tok, then the named target, then cost — before the
        // tally collapses to `alive/total up`. Nothing is ever cut mid-word. Below the floor
        // the line clips at the edge (pad 0) rather than panicking.
        use unicode_width::UnicodeWidthChar;
        let draining = HeaderView {
            dot: Badge::Stopping.glyph(),
            state_word: "Quitting",
            status: HeaderStatus::Draining(3),
            ..header_fixture()
        };
        let local = HeaderView {
            target: None,
            ..header_fixture()
        };
        let skewed = HeaderView {
            top_version: Some("0.1.239".into()),
            ..header_fixture()
        };
        let running = " Running 9h 7m · 11 up · 2 down";
        // (case, header, width → skew, left rest, right).
        let cases = [
            (
                "wide",
                header_fixture(),
                100,
                None,
                running,
                "15.8M tok · $25.33 · 198.51.100.4:7777",
            ),
            (
                "one cell short of the gap",
                header_fixture(),
                85,
                None,
                running,
                "$25.33 · 198.51.100.4:7777",
            ),
            (
                "tok sheds first",
                header_fixture(),
                80,
                None,
                running,
                "$25.33 · 198.51.100.4:7777",
            ),
            (
                "then the target",
                header_fixture(),
                60,
                None,
                running,
                "$25.33",
            ),
            ("then the cost", header_fixture(), 50, None, running, ""),
            (
                "then the tally",
                header_fixture(),
                45,
                None,
                " Running 9h 7m · 11/13 up",
                "",
            ),
            (
                "the default socket is unnamed",
                local,
                100,
                None,
                running,
                "15.8M tok · $25.33",
            ),
            (
                "a skewed client",
                skewed,
                120,
                Some("top 0.1.239 · "),
                running,
                "15.8M tok · $25.33 · 198.51.100.4:7777",
            ),
            (
                "a drain, wide",
                draining.clone(),
                100,
                None,
                " Quitting 9h 7m (3 busy)",
                "15.8M tok · $25.33 · 198.51.100.4:7777",
            ),
            (
                "a drain, shedding",
                draining,
                55,
                None,
                " Quitting 9h 7m (3 busy)",
                "$25.33",
            ),
        ];
        for (case, h, width, skew, left_rest, right) in cases {
            let p = plan_header(&h, width);
            assert_eq!(
                (
                    p.prefix.as_str(),
                    p.skew.as_deref(),
                    p.left_rest.as_str(),
                    p.right.as_str()
                ),
                ("afkd 0.1.238 · ", skew, left_rest, right),
                "{case}"
            );
            let drawn = UnicodeWidthStr::width(p.prefix.as_str())
                + p.skew.as_deref().map_or(0, UnicodeWidthStr::width)
                + UnicodeWidthChar::width(p.dot).unwrap_or(0)
                + UnicodeWidthStr::width(p.left_rest.as_str())
                + p.pad
                + UnicodeWidthStr::width(p.right.as_str());
            assert_eq!(drawn, width, "{case}: the spans fill the pane");
            assert!(p.pad >= HEADER_MIN_GAP, "{case}: the clusters keep a gap");
        }
        assert_eq!(plan_header(&header_fixture(), 5).pad, 0, "below the floor");
    }

    /// Each row's Service cell, `| trigger` when it has one, then `= identity` — the rendered
    /// tree and the name every selection and control dispatch matches on, side by side.
    fn cells(v: &ListView) -> Vec<String> {
        v.rows
            .iter()
            .map(|r| match r.trigger.as_str() {
                "" => format!("{} = {}", r.service, r.name),
                trigger => format!("{} | {trigger} = {}", r.service, r.name),
            })
            .collect()
    }

    #[test]
    fn the_service_cell_spells_every_row_kind() {
        // ADR-0066: a group header leads with its chevron (`⊟` open, `⊞` folded) then its icon
        // (📜 for a file-derived `.conf` group, 📦 for a package) and its name, nothing after
        // it; its members hang one `├─`…`└─` connector in, each spelling only its leaf while
        // its identity stays qualified; a top-level row spends the chevron's width as blank, so
        // its icon shares the header's column. A needle force-expands a folded group for
        // display. The flat board spells every row qualified, flush, with no header or
        // connector, and a pool's copies fold into one family row with its count. The run
        // view's pinned header, with no group above it, keeps the qualified name.
        let mut seeded = model();
        park(&mut seeded);
        let mut folded = grouped();
        park(&mut folded);
        folded.apply_intent(crate::model::UiIntent::SelectFirst);
        folded.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let mut needled = folded.clone();
        needled.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "s1".chars() {
            needled.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        let mut families = crate::model::testkit::packages();
        families.apply_intent(crate::model::UiIntent::ViewToggle);
        let cases = [
            (
                "the seed",
                seeded,
                vec![
                    "⊟ 📜 afkd.conf = afkd.conf",
                    "├─ 🔹 deploy_stage | Manual = deploy_stage",
                    "└─ 🔹 nightly_docs | Every 1h = nightly_docs",
                ],
            ),
            (
                "the grouped tree",
                grouped_open(),
                vec![
                    "⊟ 📦 afkd = afkd",
                    "├─ 🔹 builder | manual = afkd.builder",
                    "├─ 🔹 critic | manual = afkd.critic",
                    "└─ 🔹 top | manual = afkd.top",
                    "  🔹 loose | manual = loose",
                    "⊟ 📦 backup = backup",
                    "└─ 🔹 夜間 | manual = backup.夜間",
                    "⊟ 📦 selfdev = selfdev",
                    "└─ 🔹 standalone | manual = selfdev.standalone",
                ],
            ),
            (
                "a folded group",
                folded,
                vec![
                    "⊞ 📜 web.conf = web.conf",
                    "⊟ 📜 workers.conf = workers.conf",
                    "└─ 🔹 s3 | Manual = s3",
                ],
            ),
            (
                "a needle force-expands it",
                needled,
                vec!["⊟ 📜 web.conf = web.conf", "└─ 🔹 s1 | Manual = s1"],
            ),
            (
                "the flat board",
                flat_open(),
                vec![
                    "🔹 lunchbox.refine | manual = lunchbox.refine",
                    "🔹 lunchbox.promo | manual = lunchbox.promo",
                    "🔹 internal.refine | manual = internal.refine",
                    "🔹 standalone | manual = standalone",
                    "🔹 backup.夜間 | manual = backup.夜間",
                ],
            ),
            (
                "packages and pools",
                families,
                vec![
                    "⊟ 📦 alpha = alpha",
                    "└─ 🔹 svc | monthly = alpha.svc",
                    "⊟ 📦 selfdev = selfdev",
                    "└─ 🔹 develop ×2 | monthly = selfdev.develop",
                    "⊟ 📦 harbour = harbour",
                    "└─ 🔹 夜間_backup | monthly = harbour.夜間_backup",
                    "  🔹 nightly | monthly = nightly",
                    "  🔹 develop ×1 | monthly = develop",
                    "  🔹 🪦lunchbox.digest | monthly = lunchbox.digest",
                ],
            ),
        ];
        for (case, m, want) in cases {
            assert_eq!(cells(&view(&m, m.started)), want, "{case}");
        }

        let m = namespaced();
        let header = service_row(&m, &m.cards[0], "", NameStyle::Qualified, m.started);
        assert_eq!(
            header.service, "🔹 afkd.self_develop",
            "the run view's pinned header"
        );
    }

    /// A three-service, two-group model (`s1`/`s2` in `web.conf`, `s3` in `workers.conf`),
    /// seeded out of group order so first-member ordering is exercised (ADR-0066).
    fn grouped() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("s1", "Manual", false),
                CardModel::seed("s3", "Manual", false),
                CardModel::seed("s2", "Manual", false),
            ],
        );
        m.cards[0].group = "web.conf".to_string();
        m.cards[1].group = "workers.conf".to_string();
        m.cards[2].group = "web.conf".to_string();
        // Flip to the grouped board these tests are about (the boot default is flat, ADR-0066
        // amendment); the post-`seed` group stamps leave the collapse set empty. These tests
        // read member rows, so expand both headers. Expand workers first (while web is still
        // collapsed it sits at row 1), then web, leaving the selection on the leading header.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — web.conf header
        m.apply_intent(crate::model::UiIntent::SelectDown); // row 1 — workers.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand workers.conf
        m.apply_intent(crate::model::UiIntent::SelectFirst); // back to web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand web.conf
        m
    }

    /// A **packaged** seed: one `afkd` package over three members whose qualified names all
    /// lead with `afkd.` — a plain leaf, a leaf that repeats the package as a substring
    /// (`afkd_selfdev`, so a sloppier "cut at the first `afkd`" or a `replace` would show),
    /// and a wide-unicode leaf. Expanded and parked, so the members
    /// render as small 🔹 rows under their header.
    fn namespaced() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd.self_develop", "Kanban", false),
                CardModel::seed("afkd.afkd_selfdev", "Manual", false),
                CardModel::seed("afkd.宽字符服务_夜间构建", "Every 6h", true),
            ],
        );
        for card in &mut m.cards {
            card.group = "afkd".to_string();
        }
        park(&mut m);
        // Grouped, since that is the view these tests render; the boot default is flat
        // (ADR-0066 amendment) and the post-`seed` stamp leaves the collapse set empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the `afkd` group header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
        m
    }

    #[test]
    fn the_service_column_is_measured_over_the_needle_axis_alone() {
        // The content-fit Service column is measured over the fully expanded tree, filtered by
        // the needle alone: folding a group, the busy lens, or which card happens to be busy
        // can never reflow the table — while `/`, a sustained operator-chosen narrowing, still
        // resizes it and clearing it restores it. The measurement follows the view flag, so
        // the flat board reserves the qualified spellings it actually draws.
        use crate::model::UiIntent;
        let width = |m: &DashboardModel| view(m, m.started).service_content_width;

        // Folding: one group whose members carry a very long ASCII name and a wide-CJK one, so
        // a visible-only measurement would lose the widest content the instant it folds.
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("short", "Manual", false),
                CardModel::seed(
                    "a_very_long_service_name_that_would_blow_the_service_column_wide_open",
                    "Manual",
                    false,
                ),
                CardModel::seed("宽字符宽字符宽字符服务", "Manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "root.conf".to_string();
        }
        park(&mut m);
        m.apply_intent(UiIntent::ViewToggle);
        let folded = view(&m, m.started);
        assert!(service_rows(&folded).is_empty(), "the group starts folded");
        m.apply_intent(UiIntent::GroupExpandAll);
        let open = view(&m, m.started);
        let widest_member = widest_cell(&open.rows);
        assert!(
            widest_member > widest_cell(&folded.rows),
            "a member outweighs the header"
        );
        assert_eq!(folded.service_content_width, open.service_content_width);
        assert!(
            folded.service_content_width >= widest_member,
            "reserved while folded"
        );

        // The busy lens, on both boards: whichever card is busy, and however many the lens
        // leaves (one, the other, none), the measured width is the unlensed one — and never
        // short of a cell it draws.
        for grouped in [false, true] {
            let mut m = a_busy_card_beside_a_long_quiet_one();
            if grouped {
                enter_grouped(&mut m);
            }
            let unlensed = width(&m);
            m.apply_intent(UiIntent::FilterBusyToggle);
            for (busy, quiet, survivors) in [(0, 1, vec![LENS_BUSY]), (1, 0, vec![LENS_QUIET])] {
                m.cards[busy].badge = Badge::Busy;
                m.cards[quiet].badge = Badge::Idle;
                let lensed = view(&m, m.started);
                let names: Vec<&str> = service_rows(&lensed)
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect();
                assert_eq!(names, survivors, "grouped={grouped}");
                assert_eq!(lensed.service_content_width, unlensed, "grouped={grouped}");
                assert!(lensed.service_content_width >= widest_cell(&lensed.rows));
            }
            m.cards[1].badge = Badge::Idle;
            assert!(view(&m, m.started).rows.is_empty(), "every card quiet");
            assert_eq!(
                width(&m),
                unlensed,
                "an empty lensed board, grouped={grouped}"
            );
            m.apply_intent(UiIntent::FilterBusyToggle);
            assert_eq!(width(&m), unlensed);

            // The needle still narrows it, and clearing it puts the board back.
            m.apply_intent(UiIntent::FilterBegin);
            for c in "vakt".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            assert!(
                width(&m) < unlensed,
                "the needle narrows, grouped={grouped}"
            );
            m.apply_intent(UiIntent::FilterClear);
            assert_eq!(width(&m), unlensed);
        }

        // The flat board reserves its widest qualified cell — wider than the grouped board's
        // leaves and indent — and the inert group folds cannot move it.
        let mut flat = flat_open();
        let flat_width = width(&flat);
        assert!(flat_width >= widest_cell(&view(&flat, flat.started).rows));
        let mut grouped = crate::model::testkit::ambiguous_leaves();
        park(&mut grouped);
        grouped.apply_intent(UiIntent::GroupExpandAll);
        assert!(flat_width > width(&grouped), "flat is wider than grouped");
        for fold in [UiIntent::GroupCollapseAll, UiIntent::GroupExpandAll] {
            flat.apply_intent(fold);
            assert_eq!(width(&flat), flat_width);
        }
    }

    /// The short-named `Busy` card of [`a_busy_card_beside_a_long_quiet_one`] — the whole
    /// lensed board, and the narrow measurement a lens-reading column would collapse to.
    const LENS_BUSY: &str = "lunchbox.vakt";
    /// Its long, wide-unicode `Idle` group-mate: the widest Service cell on the board, and
    /// the one the lens hides.
    const LENS_QUIET: &str = "lunchbox.reports_📈_début_för_långa_abonnemang_宽字符";

    /// Two cards in one group for the busy-lens measurement tests: a short-named `Busy`
    /// service beside a long, wide-unicode (CJK + emoji) `Idle` one. The lens keeps the busy
    /// card alone, so a measurement that read it would collapse the column from the long
    /// name's width to the short one's — the reflow these tests exist to catch.
    fn a_busy_card_beside_a_long_quiet_one() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed(LENS_BUSY, "Manual", false),
                CardModel::seed(LENS_QUIET, "Every 1h", false),
            ],
        );
        park(&mut m); // seeds are `Starting`; park first, then stamp the one busy card
        for card in &mut m.cards {
            card.group = "lunchbox".to_string();
        }
        m.cards[0].badge = Badge::Busy;
        m
    }

    /// Move `m` onto the **grouped** board with every group open — the second shape every
    /// measurement assertion runs on, since [`DashboardModel::expanded_rows`] follows the view
    /// flag and the two views spell a member differently (flat: the qualified name; grouped: an
    /// indented leaf).
    fn enter_grouped(m: &mut DashboardModel) {
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
    }

    /// The widest Service-cell content over `rows` — the same fold `list_view` stamps on
    /// [`ListView::service_content_width`], run over a *rendered* row set for comparison.
    fn widest_cell(rows: &[Row]) -> u16 {
        rows.iter()
            .map(crate::shell::service_cell_content_width)
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn the_default_icon_reads_health_activity_and_off() {
        // A default-icon service's glyph is health × activity — 🔹 parked and clean, 🔸 parked
        // and faulted since its arm (a failed run or a crash; a re-arm clears it), 🔷/🔶 the
        // same while executing (a run in flight, or a `Stopping` drain's cleanup with or
        // without one) — and ▪️ once switched off, unless it faulted: trouble outranks off.
        // Each row is driven through the real folds over the grouped tree, and every glyph
        // measures two cells, so `s1` lands on display column 6 whichever it wears.
        type Event = fn(String) -> ServiceEvent;
        let armed: Event = |service| ServiceEvent::Armed { service };
        let ran: Event = |service| ServiceEvent::RunStarted { service };
        let failed: Event = |service| ServiceEvent::RunFailed {
            service,
            reason: "boom".into(),
            elapsed: Duration::from_millis(7),
        };
        let crashed: Event = |service| ServiceEvent::Crashed {
            service,
            reason: "init failed: boom".into(),
            poisoned: false,
        };
        let stopping: Event = |service| ServiceEvent::Stopping { service };
        let stopped: Event = |service| ServiceEvent::Paused {
            service,
            paused: true,
        };
        // (case, s1's (badge, running, faulted) set by hand, or `None`; the events folded onto
        // it → the one status glyph its cell wears).
        type Case<'a> = (&'a str, Option<(Badge, bool, bool)>, &'a [Event], &'a str);
        let cases: [Case; 13] = [
            (
                "parked, clean",
                Some((Badge::Idle, false, false)),
                &[],
                DEFAULT_ICON,
            ),
            (
                "parked, faulted",
                Some((Badge::Idle, false, true)),
                &[],
                WARN_ICON,
            ),
            (
                "running, clean",
                Some((Badge::Busy, true, false)),
                &[],
                EXEC_ICON,
            ),
            (
                "running, faulted",
                Some((Badge::Busy, true, true)),
                &[],
                EXEC_WARN_ICON,
            ),
            (
                "a settling drain",
                Some((Badge::Stopping, false, false)),
                &[],
                EXEC_ICON,
            ),
            (
                "a troubled drain",
                Some((Badge::Stopping, false, true)),
                &[],
                EXEC_WARN_ICON,
            ),
            ("a crash is not a run failure", None, &[crashed], WARN_ICON),
            ("a crash, re-armed", None, &[crashed, armed], DEFAULT_ICON),
            ("a failed run", None, &[armed, ran, failed], WARN_ICON),
            (
                "a failed run, re-armed",
                None,
                &[armed, ran, failed, armed],
                DEFAULT_ICON,
            ),
            (
                "a drain with a live run",
                None,
                &[armed, ran, stopping],
                EXEC_ICON,
            ),
            (
                "switched off",
                None,
                &[armed, stopping, stopped],
                STOPPED_ICON,
            ),
            (
                "off, but faulted",
                None,
                &[armed, ran, failed, stopping, stopped],
                WARN_ICON,
            ),
        ];
        let glyphs = [
            DEFAULT_ICON,
            WARN_ICON,
            EXEC_ICON,
            EXEC_WARN_ICON,
            STOPPED_ICON,
        ];
        for (case, state, events, want) in cases {
            let mut m = grouped();
            m.cards[0].icon = DEFAULT_ICON.to_string();
            if let Some((badge, running, faulted)) = state {
                m.cards[0].badge = badge;
                m.cards[0].in_flight_since = running.then_some(m.started);
                m.cards[0].faulted_since_arm = faulted;
            }
            for event in events {
                m.apply(event("s1".into()), m.started);
            }
            let v = view(&m, m.started);
            let cell = &service_rows(&v)
                .into_iter()
                .find(|r| r.name == "s1")
                .expect("s1")
                .service;
            let worn: Vec<&str> = glyphs.into_iter().filter(|g| cell.contains(g)).collect();
            assert_eq!(worn, [want], "{case}: {cell:?}");
            let prefix = cell
                .strip_suffix("s1")
                .expect("the cell ends with the name");
            assert_eq!(
                UnicodeWidthStr::width(prefix),
                6,
                "{case}: a two-cell glyph"
            );
        }
        // The off square holds the diamonds' width class only through its VS16: the bare
        // U+25AA is ambiguous-width, one cell, and would reflow every column it sits in.
        assert_eq!(UnicodeWidthStr::width(STOPPED_ICON), 2);
        assert_eq!(UnicodeWidthStr::width("\u{25AA}"), 1);

        // An empty icon (an older daemon's omitted value) reads as the default; a custom icon
        // is never repainted nor resized, in any state.
        for (badge, running, faulted) in [
            (Badge::Idle, false, true),
            (Badge::Busy, true, true),
            (Badge::Stopping, true, false),
            (Badge::Crashed, false, false),
            (Badge::Stopped, false, false),
        ] {
            let mut m = grouped();
            m.cards[0].icon = String::new();
            m.cards[1].icon = "🤖".to_string();
            for card in [0, 1] {
                m.cards[card].badge = badge;
                m.cards[card].in_flight_since = running.then_some(m.started);
                m.cards[card].faulted_since_arm = faulted;
            }
            let v = view(&m, m.started);
            let cell = |name: &str| {
                service_rows(&v)
                    .into_iter()
                    .find(|r| r.name == name)
                    .expect("rendered")
                    .service
                    .clone()
            };
            assert!(
                glyphs.iter().any(|g| cell("s1").contains(g)),
                "{badge:?}: {:?}",
                cell("s1")
            );
            let s3 = cell("s3");
            assert!(
                s3.contains("🤖") && !glyphs.iter().any(|g| s3.contains(g)),
                "{badge:?}: {s3:?}"
            );
        }
    }

    /// The status glyph a named service's rendered list cell carries, asserted to be exactly one
    /// of the five (so a leak into the wrong cell fails loudly). Shared by the stopped-icon tests
    /// below, over the real `list_view` — never `card_icon` in isolation.
    fn only_glyph(v: &ListView, name: &str) -> &'static str {
        let cell = &service_rows(v)
            .into_iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("service {name} rendered"))
            .service;
        let mut found = None;
        for icon in [
            DEFAULT_ICON,
            WARN_ICON,
            EXEC_ICON,
            EXEC_WARN_ICON,
            STOPPED_ICON,
        ] {
            if cell.contains(icon) {
                assert!(found.is_none(), "{name}: two status glyphs in {cell:?}");
                found = Some(icon);
            }
        }
        found.unwrap_or_else(|| panic!("{name}: no status glyph in {cell:?}"))
    }

    #[test]
    fn the_off_square_reaches_every_service_surface() {
        // Both default-icon spellings are covered: the literal 🔹 a current daemon sends, and the
        // older daemon's blank wire value.
        let mut m = namespaced();
        m.cards[0].icon = DEFAULT_ICON.to_string(); // a current daemon resolves the default
        m.cards[2].icon = String::new(); // an older daemon's `#[serde(default)]` blank
        for name in ["afkd.self_develop", "afkd.宽字符服务_夜间构建"] {
            for ev in [
                ServiceEvent::Stopping {
                    service: name.into(),
                },
                ServiceEvent::Paused {
                    service: name.into(),
                    paused: true,
                },
            ] {
                m.apply(ev, m.started);
            }
        }

        // (a) the grouped list, both icon spellings.
        assert_eq!(
            only_glyph(&view(&m, m.started), "afkd.self_develop"),
            STOPPED_ICON,
            "the resolved-🔹 card stops to ▪️"
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), "afkd.宽字符服务_夜间构建"),
            STOPPED_ICON,
            "the blank-icon card stops to ▪️ through the same fallback"
        );
        // The armed, idle sibling on the same board still wears 🔹 — the column now answers
        // "is anything switched off?" precisely because the two differ.
        assert_eq!(
            only_glyph(&view(&m, m.started), "afkd.afkd_selfdev"),
            DEFAULT_ICON
        );

        // (b) flat view — same cards, qualified spelling, no group header.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        let flat = view(&m, m.started);
        assert!(
            !flat
                .rows
                .iter()
                .any(|r| matches!(r.kind, RowKind::Group { .. })),
            "flat view carries no group header"
        );
        assert_eq!(only_glyph(&flat, "afkd.self_develop"), STOPPED_ICON);
        assert_eq!(only_glyph(&flat, "afkd.宽字符服务_夜间构建"), STOPPED_ICON);
        m.apply_intent(crate::model::UiIntent::ViewToggle);

        // (c) the run view's pinned header, through the shared `service_row` seam — and its
        // ▪️ still leads the cell at column 0, exactly as the list row's does after its indent.
        for card in m.cards.iter().filter(|c| c.badge == Badge::Stopped) {
            let header = service_row(&m, card, "", NameStyle::Qualified, m.started);
            assert!(
                header.service.starts_with(STOPPED_ICON),
                "the pinned header leads with ▪️: {:?}",
                header.service
            );
            assert_eq!(
                header.service,
                format!("{STOPPED_ICON} {}", card.name),
                "the header is the switched-off glyph then the qualified name",
            );
            // …and it is the *same* glyph the list row shows — the two surfaces read one
            // `service_row` seam (cell-for-cell parity is pinned by
            // `the_run_header_row_equals_its_list_row`).
            assert_eq!(only_glyph(&view(&m, m.started), &card.name), STOPPED_ICON);
        }
    }

    #[test]
    fn a_marked_row_puts_the_separator_left_of_the_marker() {
        // The row's one separating space sits *left* of the reconcile marker, so the
        // icon keeps a column of its own and the marker rides hard against the name it
        // qualifies — `🔹 🪦名前` reads as two facts, not one decorated glyph. An unmarked row's
        // cell stays byte-identical to a marker-free `icon + space + name`. Adversarial members
        // under one namespace: a wide-CJK leaf (orphan), a long leaf (stale), and an unmarked
        // control whose qualified name repeats the namespace as a substring.
        let now = Instant::now();
        let mut m = DashboardModel::seed(
            "afkd.conf",
            now,
            vec![
                CardModel::seed("afkd.宽字符服务_夜间构建", "Every 6h", true),
                CardModel::seed(
                    "afkd.a_very_long_leaf_name_that_outruns_the_service_column",
                    "Filesystem",
                    false,
                ),
                CardModel::seed("afkd.afkd_selfdev", "Kanban", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "afkd".to_string();
        }
        park(&mut m); // pin the small 🔹 (a seeded card is `Starting` → large otherwise)
        m.cards[0].orphan = true;
        m.cards[1].stale = true;
        // Grouped view (the boot default is flat, ADR-0066 amendment); the post-`seed` stamp
        // leaves the collapse set empty, so the header opens on the `ToggleCollapse` below.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the `afkd` group header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it

        let v = view(&m, now);
        let sr = service_rows(&v);
        assert_eq!(sr.len(), 3, "all three members are visible");
        for (row, connector) in
            sr.iter()
                .zip([TREE_CONNECTOR_MID, TREE_CONNECTOR_MID, TREE_CONNECTOR_LAST])
        {
            let card = m
                .cards
                .iter()
                .find(|c| c.name == row.name)
                .expect("every row has its card");
            let marker = reconcile_marker(card.orphan, card.stale);
            assert_eq!(
                row.service,
                format!(
                    "{connector}{} {marker}{}",
                    card_icon(card),
                    displayed_name(card, NameStyle::Leaf)
                ),
                "the separator sits left of the marker: {:?}",
                row.service
            );
            // The same shape read off the composed bytes rather than rebuilt from the helpers:
            // whatever precedes the name is the marker, and whatever precedes *that* ends in the
            // single separating space. On the unmarked row the marker is empty, so the two
            // clauses collapse to "the name is preceded by exactly one space".
            let prefix = &row.service[..row.name_range.start];
            assert!(
                prefix.ends_with(marker),
                "the marker abuts the name: {prefix:?}"
            );
            let icon_side = &prefix[..prefix.len() - marker.len()];
            assert!(
                icon_side.ends_with(' ') && !icon_side.ends_with("  "),
                "exactly one space separates the icon from the marker: {icon_side:?}"
            );
        }
        // A marker-free composition, byte for byte.
        assert_eq!(
            sr[2].service,
            format!("{TREE_CONNECTOR_LAST}{DEFAULT_ICON} afkd_selfdev")
        );
        // The marker is chosen once — orphan wins the tie — and the two real markers shift
        // their row's name by the same width, so a marked row never disagrees with its twin.
        for (orphan, stale, marker) in [
            (true, false, ORPHAN_MARKER),
            (false, true, STALE_MARKER),
            (true, true, ORPHAN_MARKER),
            (false, false, ""),
        ] {
            assert_eq!(reconcile_marker(orphan, stale), marker);
        }
        assert_eq!(
            UnicodeWidthStr::width(ORPHAN_MARKER),
            UnicodeWidthStr::width(STALE_MARKER)
        );

        // The same shared seam with an empty connector
        // and the *qualified* name, for both markers. (That the header equals the list row is
        // pinned by `the_run_header_row_equals_its_list_row`.)
        for card in &m.cards[..2] {
            let header = service_row(&m, card, "", NameStyle::Qualified, now);
            assert_eq!(
                header.service,
                format!(
                    "{} {}{}",
                    card_icon(card),
                    reconcile_marker(card.orphan, card.stale),
                    card.name
                ),
                "the pinned header carries the same shape"
            );
            assert_eq!(
                &header.service[header.name_range.clone()],
                card.name,
                "the header's name range still addresses the qualified name"
            );
        }
    }

    #[test]
    fn the_badge_elapsed_reads_each_badges_own_clock() {
        // The badge elapsed rides three states, each off its own clock: a live `▶ Busy` run
        // shows the *run* age (`in_flight_since`), a transitional `Starting`/`Stopping` its
        // *dwell* in that state (`state_entered_at`) — a settling drain whose run clock is
        // cleared included, which the run clock could never produce — and every other badge
        // none. It ticks with the render clock, not with navigation.
        let now = Instant::now();
        let dwell = Duration::from_secs(5 * 60 + 2);
        let run = Duration::from_secs(42);
        let (entered, started) = (now - dwell, now - run);
        let mut m = model();
        // (badge, in_flight_since → the badge elapsed).
        for (badge, in_flight, want) in [
            (Badge::Busy, Some(started), Some("42s")),
            (Badge::Starting, None, Some("5m 2s")),
            (Badge::Stopping, Some(started), Some("5m 2s")),
            (Badge::Stopping, None, Some("5m 2s")),
            (Badge::Idle, None, None),
            (Badge::Stopped, None, None),
            (Badge::Crashed, None, None),
        ] {
            m.cards[0].badge = badge;
            m.cards[0].in_flight_since = in_flight;
            m.cards[0].state_entered_at = Some(entered);
            let v = view(&m, now);
            assert_eq!(
                elapsed_of(service_rows(&v)[0]).as_deref(),
                want,
                "{badge:?}"
            );
        }
        m.cards[0].badge = Badge::Stopping;
        for (later, want) in [(0, "5m 2s"), (73, "6m 15s")] {
            let v = view(&m, now + Duration::from_secs(later));
            assert_eq!(elapsed_of(service_rows(&v)[0]).as_deref(), Some(want));
        }

        // A run in flight, driven through the real fold, carries its elapsed on the badge and
        // leaves `Last Activity` blank until it outputs; an idle, never-active card is blank on
        // both.
        let mut m = model();
        m.cards[1].badge = Badge::Idle;
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started + Duration::from_secs(134));
        let rows = service_rows(&v);
        assert_eq!(
            [
                (elapsed_of(rows[0]), rows[0].liveness.as_str()),
                (elapsed_of(rows[1]), rows[1].liveness.as_str())
            ],
            [(Some("2m 14s".to_string()), ""), (None, "")]
        );
    }

    #[test]
    fn executing_icon_agrees_with_the_in_flight_run() {
        // Parity (crates/app/src/parity.rs posture — one fixture, two assertions): the default
        // icon's size and the run clock read the one `in_flight_since` truth, not a third notion
        // of busyness. The *icon* is large ⟺ a run is in flight (any badge) **or** the card is in
        // a transitional phase — `Starting` (init) or `Stopping` (cleanup), whose code executes
        // with no run clock yet — the intentional gap called out in `is_executing`.
        let now = Instant::now();
        let is_large = |icon: &str| icon == EXEC_ICON || icon == EXEC_WARN_ICON;
        let mut m = model();
        for (badge, in_flight, want_large) in [
            (Badge::Busy, Some(now), true),     // live run
            (Badge::Stopping, Some(now), true), // drain, run still running
            (Badge::Stopping, None, true),      // settling drain: cleanup executes, no run clock
            (Badge::Starting, None, true),      // arming: init executes, no run clock yet
            (Badge::Idle, None, false),         // parked
        ] {
            m.cards[0].badge = badge;
            m.cards[0].in_flight_since = in_flight;
            assert_eq!(
                is_large(card_icon(&m.cards[0])),
                want_large,
                "{badge:?}: executing ⟺ large icon",
            );
        }
    }

    #[test]
    fn the_tree_consts_measure_the_glyphs_they_reserve() {
        // Each tree const is a width the column arithmetic assumes, so each is pinned to what
        // its glyphs actually paint. The top-level indent is a group header's chevron plus its
        // space, pure blank (a top-level row draws nothing, it only reserves), and both
        // chevrons are one cell. Both guide spellings paint `TREE_GUIDE_W`, and a variable-width
        // column — the glyph padded out to its width — reproduces the fixed bar byte for byte,
        // which holds only while the glyph itself is one cell.
        use unicode_width::UnicodeWidthChar;
        for chevron in [TREE_CHEVRON_EXPANDED, TREE_CHEVRON_COLLAPSED] {
            assert_eq!(UnicodeWidthStr::width(chevron), 1, "{chevron:?}");
        }
        assert_eq!(
            UnicodeWidthStr::width(TREE_TOP_LEVEL_INDENT),
            UnicodeWidthStr::width(TREE_CHEVRON_EXPANDED) + 1
        );
        assert!(TREE_TOP_LEVEL_INDENT.chars().all(|c| c == ' '));
        assert_eq!(UnicodeWidthStr::width(TREE_GUIDE_BAR), TREE_GUIDE_W);
        assert_eq!(UnicodeWidthStr::width(TREE_GUIDE_BLANK), TREE_GUIDE_W);
        assert!(TREE_GUIDE_BLANK.chars().all(|c| c == ' '));
        assert_eq!(UnicodeWidthChar::width(TREE_GUIDE_BAR_GLYPH), Some(1));
        let padded = format!("{TREE_GUIDE_BAR_GLYPH}{}", " ".repeat(TREE_GUIDE_W - 1));
        assert_eq!(padded, TREE_GUIDE_BAR);
    }

    /// The shared grouped fixture (`crate::model::testkit::grouped_board`), parked and fully
    /// expanded — the state every grouped render assertion below reads. Parking pins the small 🔹 so
    /// the rendered cells can be asserted byte for byte.
    fn grouped_open() -> DashboardModel {
        let mut m = crate::model::testkit::grouped_board();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        m
    }

    /// Select the row whose `Row::name` identity is `name` (a service's qualified name, or a
    /// group header's package) by **driving the real cursor keys**, and
    /// return the fresh view.
    fn select_named(m: &mut DashboardModel, name: &str) -> ListView {
        let idx = view(m, m.started)
            .rows
            .iter()
            .position(|r| r.name == name)
            .unwrap_or_else(|| panic!("no row named {name}"));
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        for _ in 0..idx {
            m.apply_intent(crate::model::UiIntent::SelectDown);
        }
        let v = view(m, m.started);
        assert_eq!(v.rows[m.selected_index()].name, name, "cursor landed off");
        v
    }

    #[test]
    fn service_tree_reuses_the_run_tree_connector_prefix() {
        // The service tree must not grow a second box-drawing implementation: every nested
        // row's prefix is exactly what the run tree's own `connector_prefix` paints for that
        // row's guides + connector, with one `TREE_GUIDE_W` column per strict ancestor below
        // the root.
        let m = grouped_open();
        let rows = m.visible_rows();
        let guides = tree_guides(&rows);
        let v = view(&m, m.started);
        for ((row, g), rendered) in rows.iter().zip(&guides).zip(&v.rows) {
            let (depth, last) = match row {
                VisibleRow::Group { depth, last, .. } | VisibleRow::Service { depth, last, .. } => {
                    (*depth, *last)
                }
                // Neither a peek nor the `Queues` section (its separator included) is a
                // tree node with a depth.
                VisibleRow::Peek { .. }
                | VisibleRow::Spacer
                | VisibleRow::QueuesHeader
                | VisibleRow::Queue { .. } => continue,
            };
            assert_eq!(
                g.len(),
                depth.saturating_sub(1),
                "one guide column per strict ancestor below the root: {:?}",
                rendered.service
            );
            let prefix = crate::treeview::connector_prefix(g, tree_connector(depth, last));
            if depth == 0 {
                assert!(prefix.is_empty(), "a root row draws no box-drawing");
            } else {
                assert!(
                    rendered.service.starts_with(&prefix),
                    "{:?} does not lead with the shared prefix {prefix:?}",
                    rendered.service
                );
            }
            assert!(
                g.iter().all(|guide| guide.width == TREE_GUIDE_W),
                "the service tree uses the run tree's fixed guide columns"
            );
        }
    }

    #[test]
    fn name_range_addresses_the_displayed_name() {
        // `Row::name_range` locates the displayed name by construction, so its one invariant — it
        // addresses *exactly* the displayed name inside the composed cell — has to hold on every
        // row kind, in both views. Driven over the grouped fixture (a wide-CJK leaf, a bare
        // top-level row, group headers) with the wide-CJK card marked an **orphan**, so its cell
        // carries the 🪦 marker immediately before the name — the composed prefix a search-based
        // range would trip over. Slicing with `[..]` is itself the char-boundary proof: a
        // mid-codepoint range panics here.
        let mut m = grouped_open();
        m.cards
            .iter_mut()
            .find(|c| c.name == "backup.夜間")
            .expect("the wide-CJK card")
            .orphan = true;
        for flat in [false, true] {
            if flat {
                m.apply_intent(crate::model::UiIntent::ViewToggle);
            }
            let v = view(&m, m.started);
            let mut services = 0;
            let mut headers = 0;
            for row in &v.rows {
                let displayed = &row.service[row.name_range.clone()];
                match row.kind {
                    RowKind::Service { .. } => {
                        services += 1;
                        let card = m
                            .cards
                            .iter()
                            .find(|c| c.name == row.name)
                            .expect("the row's card");
                        // Flat view spells every name in full; the grouped tree spells the leaf
                        // under a header and the whole name at top level — the same
                        // `displayed_name` the cell was composed from.
                        let style = if flat || card.group.is_empty() {
                            NameStyle::Qualified
                        } else {
                            NameStyle::Leaf
                        };
                        assert_eq!(
                            displayed,
                            displayed_name(card, style),
                            "flat={flat}: the range addresses the displayed name of {:?}",
                            row.service
                        );
                        assert_eq!(
                            row.name_range.end,
                            row.service.len(),
                            "a service name is the cell's tail: {:?}",
                            row.service
                        );
                    }
                    RowKind::Group { .. } => {
                        headers += 1;
                        assert_eq!(
                            displayed, row.name,
                            "flat={flat}: the header's range addresses its package: {:?}",
                            row.service
                        );
                        // Nothing trails a header's name any more, so its range ends at the
                        // cell's end — exactly the shape the service arm asserts above.
                        assert_eq!(
                            row.name_range.end,
                            row.service.len(),
                            "a header's name is the cell's tail: {:?}",
                            row.service
                        );
                    }
                    // A peek names nothing, and neither does the `Queues` section header or
                    // its blank separator, so none of them has a name region.
                    RowKind::Peek { .. } | RowKind::Spacer | RowKind::QueuesHeader => {
                        assert_eq!(row.name_range, 0..0)
                    }
                    // A lane row's range addresses the lane's displayed name — which, unlike
                    // a service's and a header's, is **not** the cell's tail: the section's
                    // four number columns follow it on the same composed line. The grouped
                    // fixture holds no lane, so the live pass is the stamped `queue_board`
                    // below.
                    RowKind::Queue { .. } => {
                        assert_eq!(
                            displayed, row.name,
                            "flat={flat}: the lane row's range addresses its lane: {:?}",
                            row.service
                        );
                    }
                }
            }
            assert_eq!(
                services, 6,
                "every card renders exactly one row (flat={flat})"
            );
            assert_eq!(
                headers,
                if flat { 0 } else { 3 },
                "flat view emits no group headers"
            );
        }
        // The lane arm, driven for real: the grouped fixture carries no queue, so run the same
        // invariant over the queue fixture — width-stamped, or the name column would floor at
        // its minimum and every lane name would render elided (which the invariant still
        // holds for, but vacuously against the *canonical* name it is meant to address).
        let mut m = crate::model::testkit::queue_board();
        m.set_list_content_width(110);
        for flat in [false, true] {
            if flat {
                m.apply_intent(crate::model::UiIntent::ViewToggle);
            }
            let v = view(&m, m.started);
            let lanes = v
                .rows
                .iter()
                .filter(|r| matches!(r.kind, RowKind::Queue { .. }));
            let mut seen = 0;
            for row in lanes {
                seen += 1;
                assert_eq!(
                    &row.service[row.name_range.clone()],
                    row.name,
                    "flat={flat}: the lane row's range addresses its lane: {:?}",
                    row.service
                );
                assert!(
                    row.name_range.end < row.service.len(),
                    "the section's number columns follow the name: {:?}",
                    row.service
                );
            }
            assert_eq!(seen, 3, "flat={flat}: the fixture's three lanes");
        }
    }

    /// The shared ambiguous-leaf fixture (`crate::model::testkit::ambiguous_leaves`), parked
    /// and flipped **flat** — the state the flat render assertions read. Parking pins the small
    /// 🔹 so the rendered cells can be asserted byte for byte.
    fn flat_open() -> DashboardModel {
        let mut m = crate::model::testkit::ambiguous_leaves();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m
    }

    /// Seat the cursor on the row named `name` with the real cursor keys, or `false` when the
    /// board shows no such row (the lens hid it, or the flat board has no header).
    fn try_select(m: &mut DashboardModel, name: &str) -> bool {
        let Some(idx) = view(m, m.started).rows.iter().position(|r| r.name == name) else {
            return false;
        };
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        for _ in 0..idx {
            m.apply_intent(crate::model::UiIntent::SelectDown);
        }
        true
    }

    #[test]
    fn the_footer_and_the_legend_name_the_same_view_lens_and_queue_keys() {
        // Parity: the contextual footer and the `?` legend read the view flag, the busy lens
        // and the lane keys through the **same** `Keys` table, so — under the stock keymap and
        // a rebind alike, on both boards, lens off and on, on every footer arm — they name the
        // same glyph, the glyph taken from the table rather than written out. The view cell
        // names the view the key switches *to*; the lens cell reports its state (`●` on, `○`
        // off, never both) as the last movement cell before `/ find`, even on the empty board
        // a lens or needle leaves; the lane cells are always present on a selection and live
        // only when the selection names a lane — never on a header, which is not a card.
        use crate::keys::act;
        use crate::model::UiIntent;
        // The lane is left off the no-selection board: its `Queues` row is never filtered, so
        // it would take the cursor.
        let board = |lane: bool| {
            let mut m = crate::model::testkit::ambiguous_leaves();
            park(&mut m);
            m.apply_intent(UiIntent::GroupExpandAll);
            let refine = &mut m.cards[0];
            assert_eq!(refine.name, "lunchbox.refine");
            refine.badge = Badge::Busy;
            if lane {
                (refine.queue, refine.queue_capacity) = ("ops.媒体-gpu".into(), Some(2));
            }
            m.cards[4].badge = Badge::Crashed;
            m
        };
        let rebound = keymap_of(
            "keys { overview { view [ \"F\" ]; filter_busy [ \"Y\" ]; \
             queue_widen [ \"W\" ]; queue_narrow [ \"N\" ] } }",
        );
        for keymap in [afkd_lang::Keymap::default(), rebound] {
            let keys = Keys::from(&keymap);
            let glyph = |action| keys.primary(action).expect("bound");
            let (view_key, lens) = (glyph(act::LIST_VIEW), glyph(act::LIST_FILTER_BUSY));
            let (widen, narrow) = (glyph(act::LIST_QUEUE_WIDEN), glyph(act::LIST_QUEUE_NARROW));
            for flat in [false, true] {
                for lensed in [false, true] {
                    for (arm, name, on_lane) in [
                        ("a group header", Some("lunchbox"), false),
                        ("a card on a lane", Some("lunchbox.refine"), true),
                        ("a card on no lane", Some("lunchbox.promo"), false),
                        ("no selection", None, false),
                    ] {
                        let mut m = board(name.is_some());
                        if flat {
                            m.apply_intent(UiIntent::ViewToggle);
                        }
                        if lensed {
                            m.apply_intent(UiIntent::FilterBusyToggle);
                        }
                        match name {
                            Some(name) if !try_select(&mut m, name) => continue,
                            Some(_) => {}
                            None => {
                                m.apply_intent(UiIntent::FilterBegin);
                                for c in "zzz".chars() {
                                    m.apply_intent(UiIntent::FilterPush(c));
                                }
                                m.apply_intent(UiIntent::FilterConfirm);
                                assert!(view(&m, m.started).rows.is_empty());
                            }
                        }
                        let ctx = format!("{arm}, flat={flat}, lensed={lensed}, {view_key}");
                        let v = list_view(&m, m.started, keys);
                        let footer = v.footer_text();
                        let legend = crate::legend::render_text(&crate::help::help_lines(
                            m.ui.view(),
                            m.is_flat(),
                            keys,
                        ));
                        let (state, other) = if lensed {
                            ("●", "○")
                        } else {
                            ("○", "●")
                        };
                        let lens_cell = format!("{lens} busy {state}");
                        assert_eq!(v.footer_cell(&lens_cell), Some(true), "{ctx}: {footer}");
                        assert_eq!(v.footer_cell(&format!("{lens} busy {other}")), None);
                        let (at_lens, at_find) = (footer.find(&lens_cell), footer.find("/ find"));
                        assert!(at_lens < at_find && at_find.is_some(), "{ctx}: {footer}");
                        assert!(
                            legend.contains(&format!("{lens} Show only busy or crashed services"))
                        );

                        let (to, legend_to) = if flat {
                            ("grouped", "Grouped view")
                        } else {
                            ("flat", "Flat view (no group headers)")
                        };
                        assert!(legend.contains(&format!("{view_key} {legend_to}")), "{ctx}");
                        if name.is_some() {
                            assert_eq!(
                                v.footer_cell(&format!("{view_key} {to}")),
                                Some(true),
                                "{ctx}"
                            );
                            for cell in [format!("{widen} widen"), format!("{narrow} narrow")] {
                                assert_eq!(v.footer_cell(&cell), Some(on_lane), "{ctx}: {cell}");
                            }
                        }
                        for (key, row) in [
                            (&widen, "Widen the service's queue lane"),
                            (&narrow, "Narrow the service's queue lane"),
                        ] {
                            assert!(legend.contains(&format!("{key} {row}")), "{ctx}: {row}");
                        }
                    }
                }
            }
        }

        // The drain never swallows a view toggle: a quitting board keeps the lens beside the
        // verbs a quit still serves per service (ADR-0026, 2026-10-07), and lensing it shows
        // exactly what has not settled `Stopped` — a `Stopping` service, a `Busy` one, and the
        // `Crashed` alarm.
        let mut m = crate::model::testkit::ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);
        for (card, badge) in m.cards.iter_mut().zip([
            Badge::Stopping,
            Badge::Stopped,
            Badge::Busy,
            Badge::Crashed,
            Badge::Stopped,
        ]) {
            card.badge = badge;
        }
        m.begin_quitting(m.started);
        m.apply_intent(UiIntent::FilterBusyToggle);
        select_named(&mut m, "lunchbox.refine");
        let v = view(&m, m.started);
        for cell in ["b busy ●", "s start", "t run now", "r restart"] {
            assert!(v.footer_cell(cell).is_some(), "{cell}: {}", v.footer_text());
        }
        let names: Vec<&str> = service_rows(&v).iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["lunchbox.refine", "internal.refine", "standalone"]);
    }

    #[test]
    fn the_group_footer_folds_its_members_gates() {
        // ADR-0064: a group header prints the same four operator cells as a service row, each
        // live when **any** member could take it — the per-service gates folded over the
        // members, poison included, so a key never fans out into an empty batch — and one `x`
        // cell, reading `force-stop` once a member is wedged. Then its own collapse toggle (the
        // verb reflecting the state) and the globals; the service-only keys are another arm's.
        // (case, s1's badge and poison, s2's → s, x, t, r live, the `x` cell).
        let cases = [
            (
                "every member starting",
                (Badge::Starting, false),
                (Badge::Starting, false),
                [false, true, false, true],
                "x stop",
            ),
            (
                "an idle and a stopped member",
                (Badge::Idle, false),
                (Badge::Stopped, false),
                [true, true, true, true],
                "x stop",
            ),
            (
                "every member force-abandoned",
                (Badge::Crashed, true),
                (Badge::Crashed, true),
                [false, false, false, false],
                "x stop",
            ),
            (
                "one of them re-armable",
                (Badge::Crashed, true),
                (Badge::Crashed, false),
                [true, false, false, true],
                "x stop",
            ),
            (
                "a wedged member beside an idle one",
                (Badge::Stopping, false),
                (Badge::Idle, false),
                [false, true, true, true],
                "x force-stop",
            ),
        ];
        for (case, s1, s2, live, stop) in cases {
            let mut m = grouped();
            for (card, (badge, poisoned)) in [(0, s1), (2, s2)] {
                (m.cards[card].badge, m.cards[card].poisoned) = (badge, poisoned);
            }
            m.apply_intent(crate::model::UiIntent::SelectFirst);
            let v = view(&m, m.started);
            let cells: Vec<(String, bool)> = v.footer_cells().into_iter().take(4).collect();
            let want: Vec<(String, bool)> = ["s start", stop, "t run now", "r restart"]
                .into_iter()
                .zip(live)
                .map(|(cell, live)| (cell.to_string(), live))
                .collect();
            assert_eq!(cells, want, "{case}");
        }

        let mut m = grouped();
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        assert_eq!(
            view(&m, m.started).footer_text(),
            "s start  x stop  t run now  r restart  + widen  - narrow  Enter/h collapse  \
             H/L fold all  v flat  g/G first/last  b busy ○  / find  Ctrl+R reload  ? help  q quit"
        );
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        assert!(view(&m, m.started).footer_text().contains("Enter/l expand"));
    }

    #[test]
    fn every_layout_label_set_is_title_case() {
        // Column headers, the `Queues` section's headers and the host-load strip's segment
        // labels are all *labels* (ADR-0032 and its 2026-09-10 amendment), so they answer to
        // the one shared casing source — the strip's trimmed to the word, since its consts
        // carry the whole drawn run. Those runs still measure what every rung's width
        // arithmetic was built on, so a respelling that re-slices the four lanes fails here.
        crate::legend::assert_title_case_labels(&COLUMN_ORDER.map(Column::label));
        crate::legend::assert_title_case_labels(&QUEUE_COLUMN_ORDER.map(QueueColumn::label));
        let runs = [LOAD_CPU_LABEL, LOAD_MEM_LABEL, LOAD_NET_LABEL];
        crate::legend::assert_title_case_labels(&runs.map(|r| r.trim_end_matches(['↓', ' '])));
        assert_eq!(runs.map(UnicodeWidthStr::width), [4, 4, 5]);
    }

    #[test]
    fn every_column_declares_its_edge() {
        // The alignment axis itself: the two **duration** columns flush right so their
        // magnitudes stack on one screen column (the run tree's `TOOK` rule), everything else
        // left. Keyed by variant through an exhaustive `match` — no `_` arm — so a sixth column
        // fails to compile this test until it chooses an edge, and the `COLUMN_ORDER` length
        // pin proves the iteration really covered every variant.
        assert_eq!(COLUMN_ORDER.len(), 5, "the whole vocabulary is walked here");
        for col in COLUMN_ORDER {
            let want = match col {
                Column::Liveness | Column::Next => Align::Right,
                Column::Service | Column::State | Column::Trigger => Align::Left,
            };
            assert_eq!(col.align(), want, "the {:?} column's edge", col.label());
        }
    }

    /// A one-card model whose single service is a top-level (bare, un-namespaced) row, so the
    /// service row is `v.rows[0]` — the fixture for the `Next`-cell tests, which set the
    /// card's badge / `next_run_at` / `is_poller` by hand (the same posture as the
    /// `in_flight_since` tests above).
    fn next_model(badge: Badge) -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "Every 30m", false)],
        );
        m.cards[0].badge = badge;
        m
    }

    /// The `next` cell of the lone service row.
    fn next_of(m: &DashboardModel, now: Instant) -> String {
        let v = view(m, now);
        service_rows(&v)[0].next.clone()
    }

    #[test]
    fn the_next_cell_counts_down_only_for_a_parked_scheduled_row() {
        // ADR-0070: an `Idle` row with a next-run deadline reads its bare countdown — a poller's
        // exactly like a scheduler's — in the board's two-largest-unit form, an overdue one
        // saturating to `0s`. Every other row is blank, never a `—`: one running a run (which
        // carries the live elapsed instead, so exactly one timing cell is live, even under a
        // stale deadline), a stopped or crashed one, and an idle one nothing schedules. Past
        // `NEXT_SOON_WINDOW` (strictly) the cell recedes; a blank or due one never does.
        let window = NEXT_SOON_WINDOW.as_secs();
        // (case, badge, poller, deadline in seconds from now → text, far).
        type Case = (&'static str, Badge, bool, Option<i64>, &'static str, bool);
        let cases: [Case; 17] = [
            ("now", Badge::Idle, false, Some(0), "0s", false),
            ("under a minute", Badge::Idle, false, Some(40), "40s", false),
            (
                "the sub-minute ceiling",
                Badge::Idle,
                false,
                Some(59),
                "59s",
                false,
            ),
            ("a whole minute", Badge::Idle, false, Some(60), "1m", false),
            ("two units", Badge::Idle, false, Some(100), "1m 40s", false),
            ("a poller", Badge::Idle, true, Some(100), "1m 40s", false),
            (
                "the window's edge",
                Badge::Idle,
                false,
                Some(window as i64),
                "10m",
                false,
            ),
            (
                "just past it",
                Badge::Idle,
                false,
                Some(window as i64 + 1),
                "10m 1s",
                true,
            ),
            (
                "the minutes ceiling",
                Badge::Idle,
                false,
                Some(3_599),
                "59m 59s",
                true,
            ),
            ("hours", Badge::Idle, false, Some(6_000), "1h 40m", true),
            (
                "the hours ceiling",
                Badge::Idle,
                false,
                Some(86_340),
                "23h 59m",
                true,
            ),
            ("days", Badge::Idle, false, Some(169_200), "1d 23h", true),
            ("overdue", Badge::Idle, false, Some(-5), "0s", false),
            ("nothing scheduled", Badge::Idle, false, None, "", false),
            (
                "running, a stale deadline",
                Badge::Busy,
                false,
                Some(600),
                "",
                false,
            ),
            ("stopped", Badge::Stopped, false, None, "", false),
            ("crashed", Badge::Crashed, false, None, "", false),
        ];
        for (case, badge, poller, deadline, text, far) in cases {
            let mut m = next_model(badge);
            let now = m.started + Duration::from_secs(60);
            m.cards[0].is_poller = poller;
            m.cards[0].next_run_at = deadline.map(|secs| {
                let offset = Duration::from_secs(secs.unsigned_abs());
                if secs < 0 {
                    now - offset
                } else {
                    now + offset
                }
            });
            if badge == Badge::Busy {
                m.cards[0].in_flight_since = Some(now - Duration::from_secs(5));
            }
            let v = view(&m, now);
            let row = service_rows(&v)[0];
            assert_eq!((row.next.as_str(), row.next_far), (text, far), "{case}");
            let live = elapsed_of(row);
            assert_eq!(live.is_some(), badge == Badge::Busy, "{case}: {live:?}");
        }

        // A group header aggregates no `Next` (no min-of-members), even over an armed member.
        let mut m = grouped();
        m.cards[0].badge = Badge::Idle;
        m.cards[0].next_run_at = Some(m.started + Duration::from_secs(300));
        let v = view(&m, m.started);
        assert!(matches!(v.rows[0].kind, RowKind::Group { .. }));
        assert_eq!(v.rows[0].next, "");
    }

    #[test]
    fn next_run_countdown_matches_the_list_next_cell() {
        // Parity (duplicated surface): the info view's `Next run` row and the list's `Next`
        // cell render the **same** countdown datum, routed through the one `format_elapsed`
        // formatter — so a change to one can never silently diverge from the other. Read both
        // off a single fixture at one `now` and assert the list cell is exactly the countdown
        // embedded in the info value, not two hand-written strings. The fixture is 100 s on
        // purpose: it is the shortest distance whose two-unit form (`1m 40s`) differs from the
        // coarse one (`1m`), so a surface that fell back to the old shape fails here — a whole
        // number of minutes would read the same either way and prove nothing.
        let mut m = next_model(Badge::Idle);
        m.started_tod = 14 * 3600 + 40 * 60; // launch reads 14:40
        let now = m.started;
        m.cards[0].next_run_at = Some(now + Duration::from_secs(100));
        // The list cell.
        let list_next = next_of(&m, now);
        assert_eq!(list_next, "1m 40s");
        // The info row for the same card + `now`.
        m.apply_intent(crate::model::UiIntent::InfoToggle);
        let info = crate::infoview::info_view(&m, now, stock()).unwrap();
        let next_run = info
            .rows()
            .find(|(l, _)| l == "Next run")
            .map(|(_, v)| v.clone())
            .expect("the info view carries a Next run row");
        assert_eq!(next_run, "14:41 (in 1m 40s)");
        assert!(
            next_run.contains(&format!("(in {list_next})")),
            "the info Next run must embed the list Next countdown verbatim: {next_run:?} vs \
             {list_next:?}",
        );
    }

    #[test]
    fn a_queued_run_reads_queued_with_a_blank_next_and_re_anchors_on_acquire() {
        //
        // While it waits it is `▷ Queued <dwell>`, not `▶ Busy`: its `Next` countdown is
        // gone (the run is due, so there is nothing to count down to), its icon stays the
        // *small* 🔹 (nothing is executing) and the header's busy tally never counts it.
        // At the instant it acquires, the run clock **re-anchors** — `▶ Busy 0s`, not
        // `Busy 10m 12s` — so `Busy <elapsed>` keeps meaning "has been running for".
        let mut m = next_model(Badge::Idle);
        let t0 = Instant::now();
        m.cards[0].next_run_at = Some(t0 + Duration::from_secs(30 * 60));
        // A namespaced lane, which is what the resolver stamps on a cross-namespace
        // reference — the shape the info view has to render.
        m.cards[0].queue = "ops.heavy".to_string();

        m.apply(
            crate::event::ServiceEvent::Queued {
                service: "svc".into(),
                queue: "ops.heavy".into(),
            },
            t0,
        );
        let card = &m.cards[0];
        assert_eq!(card.badge, Badge::Queued);
        assert_eq!(
            card.state_entered_at,
            Some(t0),
            "the dwell anchors at the wait"
        );
        assert_eq!(card.next_run_at, None, "a run that is due has no next run");
        assert_eq!(
            card.in_flight_since, None,
            "nothing is in flight: the wait is not a run"
        );
        assert_eq!(card.queue, "ops.heavy", "the lane the engine named");
        assert!(!card.is_executing(), "a parked run is not executing");
        assert_eq!(m.in_flight_count(), 0, "the header must not count it busy");

        let waited = t0 + Duration::from_secs(10 * 60 + 12);
        let row = view(&m, waited).rows[0].clone();
        assert_eq!(elapsed_of(&row), Some("10m 12s".to_string()));
        assert!(
            matches!(
                row.kind,
                RowKind::Service {
                    badge: Badge::Queued,
                    ..
                }
            ),
            "the row renders the `Queued` badge: {:?}",
            row.kind
        );
        assert_eq!(row.next, "", "a queued row's Next is blank");
        assert!(
            row.service.contains(DEFAULT_ICON) && !row.service.contains(EXEC_ICON),
            "a queued row keeps the small parked diamond: {:?}",
            row.service
        );

        // The lane frees and the run begins, at that same instant.
        m.apply(
            crate::event::ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            waited,
        );
        let row = view(&m, waited).rows[0].clone();
        assert!(
            matches!(
                row.kind,
                RowKind::Service {
                    badge: Badge::Busy,
                    ..
                }
            ),
            "the acquire moves the card to Busy: {:?}",
            row.kind
        );
        assert_eq!(
            elapsed_of(&row),
            Some("0s".to_string()),
            "the run clock re-anchors at acquire — it must not continue through the wait",
        );
        assert_eq!(m.in_flight_count(), 1, "now it really is busy");
    }

    #[test]
    fn the_liveness_cell_reads_the_last_output_age() {
        // `Last Activity` is the age of a service's last output, through the shared two-unit
        // `format_elapsed`, ticking off the render clock between emissions: blank until the
        // service was ever active, `now` (never the meaningless `0s`) under a second. Past
        // `ACTIVITY_FRESH_WINDOW` (strictly) it recedes. While a run is in flight and a command
        // leaf is open the age is dropped for `now`, forced fresh — an executing command is not
        // dead air, however long it stays quiet; the open leaf is inert with no run in flight.
        // The run's own elapsed rides the badge, never this cell.
        let w = ACTIVITY_FRESH_WINDOW;
        let s = Duration::from_secs;
        // (case, a run in flight, an open command leaf, the last output's age → text, stale).
        let cases = [
            ("never active", false, false, None, String::new(), false),
            (
                "active right now",
                false,
                false,
                Some(s(0)),
                "now".into(),
                false,
            ),
            (
                "under a second",
                false,
                false,
                Some(Duration::from_millis(700)),
                "now".into(),
                false,
            ),
            ("a second", false, false, Some(s(1)), "1s".into(), false),
            (
                "past a minute",
                false,
                false,
                Some(s(61)),
                "1m 1s".into(),
                false,
            ),
            (
                "inside the window",
                false,
                false,
                Some(w - s(1)),
                format_elapsed(w - s(1)),
                false,
            ),
            (
                "the window's edge",
                false,
                false,
                Some(w),
                format_elapsed(w),
                false,
            ),
            (
                "past the window",
                false,
                false,
                Some(w + s(1)),
                format_elapsed(w + s(1)),
                true,
            ),
            (
                "an idle service hours on",
                false,
                false,
                Some(s(7_200)),
                "2h".into(),
                true,
            ),
            ("a quiet run", true, false, Some(s(5)), "5s".into(), false),
            (
                "a quiet run under a second",
                true,
                false,
                Some(Duration::from_millis(700)),
                "now".into(),
                false,
            ),
            (
                "a run silent for hours",
                true,
                false,
                Some(s(7_200)),
                "2h".into(),
                true,
            ),
            (
                "a command executing quietly",
                true,
                true,
                Some(s(884)),
                "now".into(),
                false,
            ),
            (
                "a command with no output yet",
                true,
                true,
                None,
                String::new(),
                false,
            ),
            (
                "a leaf with no run in flight",
                false,
                true,
                Some(s(884)),
                "14m 44s".into(),
                true,
            ),
        ];
        for (case, running, leaf, age, text, stale) in cases {
            let mut m = next_model(if running { Badge::Busy } else { Badge::Idle });
            let now = m.started + s(10_000);
            if running {
                m.cards[0].in_flight_since = Some(now - s(900));
            }
            if leaf {
                open_cmd(&mut m, "svc", 1);
            }
            m.cards[0].last_activity_at = age.map(|age| now - age);
            let v = view(&m, now);
            let row = service_rows(&v)[0];
            assert_eq!(
                (row.liveness.as_str(), row.liveness_stale),
                (text.as_str(), stale),
                "{case}"
            );
            assert_eq!(
                elapsed_of(row).is_some(),
                running,
                "{case}: the badge carries the run"
            );
        }

        // A group header folds its members to the **most recent** output (a never-active member
        // contributes nothing), through the same cell and the same window.
        // (case, s1's age, s2's age → the web.conf header's text, stale).
        let group_cases = [
            ("no member ever active", None, None, String::new(), false),
            (
                "the newer member wins",
                Some(s(300)),
                Some(s(60)),
                "1m".into(),
                false,
            ),
            ("one member active", Some(s(60)), None, "1m".into(), false),
            (
                "inside the window",
                Some(w - s(60)),
                Some(s(3_600)),
                format_elapsed(w - s(60)),
                false,
            ),
            (
                "past the window",
                Some(w + s(60)),
                Some(s(3_600)),
                format_elapsed(w + s(60)),
                true,
            ),
        ];
        for (case, s1, s2, text, stale) in group_cases {
            let mut m = grouped();
            let now = m.started + s(10_000);
            m.cards[0].last_activity_at = s1.map(|age| now - age);
            m.cards[2].last_activity_at = s2.map(|age| now - age);
            let v = view(&m, now);
            assert!(matches!(v.rows[0].kind, RowKind::Group { .. }));
            assert_eq!(
                (v.rows[0].liveness.as_str(), v.rows[0].liveness_stale),
                (text.as_str(), stale),
                "{case}"
            );
            assert_eq!(
                v.rows[3].liveness, "",
                "{case}: workers.conf has no active member"
            );
        }
    }

    #[test]
    fn the_group_and_service_liveness_read_one_value() {
        // Parity (crates/app/src/parity.rs posture — one fixture, both surfaces): the group
        // header (through its rollup) and its member (through its card) read the one
        // `liveness_cell` seam, so neither can drift — `now` while the member's only command
        // runs quietly, the gap age once it closes, and `now` again for a resting sub-second age.
        let mut m = grouped();
        let t0 = m.started;
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since = Some(t0);
        open_cmd(&mut m, "s1", 1);
        m.cards[0].last_activity_at = Some(t0);
        let both = |m: &DashboardModel, now: Instant| {
            let v = view(m, now);
            let member = service_rows(&v)
                .into_iter()
                .find(|r| r.name == "s1")
                .expect("s1");
            (v.rows[0].liveness.clone(), member.liveness.clone())
        };
        let quiet = t0 + Duration::from_secs(884);
        assert_eq!(
            both(&m, quiet),
            ("now".into(), "now".into()),
            "a command executing"
        );
        close_cmd(&mut m, "s1", 1);
        m.cards[0].last_activity_at = Some(quiet);
        let gap = quiet + Duration::from_secs(30);
        assert_eq!(
            both(&m, gap),
            ("30s".into(), "30s".into()),
            "the gap after it"
        );

        m.cards[0].badge = Badge::Idle;
        m.cards[0].in_flight_since = None;
        m.cards[0].last_activity_at = Some(gap);
        let resting = gap + Duration::from_millis(700);
        assert_eq!(
            both(&m, resting),
            ("now".into(), "now".into()),
            "a sub-second rest"
        );
    }

    #[test]
    fn state_glyphs_are_pinned_to_codepoints() {
        // Alignment is load-bearing (ADR-0025): this is a REGRESSION PIN — it ties each
        // state-cell glyph to a known codepoint and its Title-case label, so a careless swap is
        // caught. This set is the deliberate authored vocabulary and is NOT uniformly East
        // Asian Width Narrow: `▶`(U+25B6), `▷`(U+25B7), `■`(U+25A0), `□`(U+25A1), `◎`(U+25CE)
        // and `●`(U+25CF) are EAW=Ambiguous, so a CJK-wide / emoji-first terminal *may* render
        // them double-width. The single-width guarantee is therefore best-effort (holds on
        // non-CJK / ambiguous=narrow terminals, the common default); `✕`(U+2715) and
        // `◌`(U+25CC) are unambiguously Narrow. The old `►`(U+25BA) / `◓`(U+25D3) /
        // `◒`(U+25D2) / `✗`(U+2717) forms are gone.
        let pinned = [
            (Badge::Idle, '●', 0x25CF, "Idle"),
            (Badge::Busy, '▶', 0x25B6, "Busy"),
            // `Busy`'s hollow twin.
            (Badge::Queued, '▷', 0x25B7, "Queued"),
            // A circle, so it arms; a hollow target, so it looks.
            (Badge::Checking, '◎', 0x25CE, "Checking"),
            (Badge::Crashed, '✕', 0x2715, "Crashed"),
            (Badge::Stopping, '■', 0x25A0, "Stopping"),
            (Badge::Stopped, '□', 0x25A1, "Stopped"),
            (Badge::Starting, '◌', 0x25CC, "Starting"),
        ];
        for (badge, glyph, codepoint, label) in pinned {
            assert_eq!(
                (badge.glyph(), badge.glyph() as u32, badge.label()),
                (glyph, codepoint, label),
                "{badge:?} drifted from its pin"
            );
        }
        // A freshly seeded card reads `Starting` until `service_armed` lands it idle.
        let m = model();
        assert_eq!(
            badge_of(service_rows(&view(&m, m.started))[0]),
            Badge::Starting
        );
    }

    #[test]
    fn the_reconcile_flags_ride_the_row_and_hide_while_quitting() {
        // ADR-0028: an orphaned or staled card surfaces its flag on its own row, whatever its
        // badge (the shell draws the marker from it), and while quitting both are suppressed
        // so the drain frame is not cluttered with config-state hints.
        let mut m = model();
        for event in [
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            ServiceEvent::Orphaned {
                service: "nightly_docs".into(),
            },
            ServiceEvent::Staled {
                service: "nightly_docs".into(),
            },
        ] {
            m.apply(event, m.started);
        }
        let flags = |m: &DashboardModel| -> Vec<(bool, bool)> {
            let v = view(m, m.started);
            service_rows(&v)
                .iter()
                .map(|r| (orphan_of(r), stale_of(r)))
                .collect()
        };
        assert_eq!(flags(&m), [(false, false), (true, true)]);
        m.begin_quitting(m.started);
        assert_eq!(flags(&m), [(false, false), (false, false)]);
    }

    #[test]
    fn contextual_footer_opens_at_a_key_and_names_nothing() {
        // The service arm is hotkeys only. It opens on a key — no icon, no qualified
        // name, no `(orphan)`/`(stale)` word, no state readout, no cursor glyph — because the
        // row it controls carries all of that a line or two above, under a selection bar that
        // survives every shed rung. Run over every badge, both icon axes (clean/troubled,
        // parked/executing) and all three config states, so the no-elapsed shape, the
        // composite (`… 1m 47s`) one and both reconcile words are exercised and no arm may
        // keep a stale copy — with a wide-glyph, non-ASCII, namespace-qualified name.
        for (badge, faulted, want_icon) in [
            (Badge::Idle, false, DEFAULT_ICON),
            (Badge::Stopped, false, STOPPED_ICON),
            (Badge::Crashed, false, WARN_ICON),
            (Badge::Idle, true, WARN_ICON),
            (Badge::Starting, false, EXEC_ICON),
            (Badge::Busy, false, EXEC_ICON),
            (Badge::Stopping, true, EXEC_WARN_ICON),
        ] {
            for config_state in [None, Some("orphan"), Some("stale")] {
                let mut m = DashboardModel::seed(
                    "lunchbox.conf",
                    Instant::now(),
                    vec![CardModel::seed(
                        "lunchbox.stäubchen-north",
                        "Every 5m",
                        false,
                    )],
                );
                for card in &mut m.cards {
                    card.group = "lunchbox".to_string();
                    card.badge = badge;
                    card.faulted_since_arm = faulted;
                }
                // A `Busy` card is executing only by virtue of a live run clock, so drive the
                // real event rather than stamping the badge — that is what grows the icon.
                if matches!(badge, Badge::Busy) {
                    m.apply(
                        ServiceEvent::RunStarted {
                            service: "lunchbox.stäubchen-north".into(),
                        },
                        m.started,
                    );
                }
                // The config state is driven through the same reconcile events that raise the
                // row's 🪦/🕸️ marker, so the words the footer used to spell are live here.
                match config_state {
                    Some("orphan") => m.apply(
                        ServiceEvent::Orphaned {
                            service: "lunchbox.stäubchen-north".into(),
                        },
                        m.started,
                    ),
                    Some("stale") => m.apply(
                        ServiceEvent::Staled {
                            service: "lunchbox.stäubchen-north".into(),
                        },
                        m.started,
                    ),
                    _ => {}
                }
                m.select_initial();
                m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand the group
                m.apply_intent(crate::model::UiIntent::SelectDown); // onto the service
                let v = view(&m, m.started);
                let leg = format!("{badge:?}/{config_state:?}");

                // The row's own elapsed is the datum the `State` cell composes from — read it
                // off the neutral row rather than re-deriving it, so the footer's *absence* of
                // the whole composite is checked piece by piece against the live values.
                let (elapsed, orphan, stale) = v
                    .rows
                    .iter()
                    .find_map(|r| match &r.kind {
                        RowKind::Service {
                            elapsed,
                            orphan,
                            stale,
                            ..
                        } => Some((elapsed.clone(), *orphan, *stale)),
                        _ => None,
                    })
                    .expect("the service row is in the view");
                // Both `State`-cell shapes are covered: the composite `{glyph} {label}
                // {elapsed}` for a live run or a transitional dwell, the bare two-token one
                // for the rest — so the sweep cannot silently degenerate to seven
                // no-elapsed cases.
                assert_eq!(
                    matches!(badge, Badge::Busy | Badge::Starting | Badge::Stopping),
                    elapsed.is_some(),
                    "{leg}: the composite shape is the live/transitional badges'"
                );
                // …and the config-state axis really is live on the row it was driven onto,
                // so the two word negatives below are not vacuous.
                assert_eq!(
                    (orphan, stale),
                    (
                        config_state == Some("orphan"),
                        config_state == Some("stale")
                    ),
                    "{leg}: the reconcile flag reached the row"
                );

                // Structurally: the very first hint is a key — and it is the *same* key on
                // every badge. The actions category is four fixed cells now, so no leading
                // seam marker precedes it and the arm's opening cell is a constant.
                let want = if badge.can_start() {
                    Hint::key("s", "start")
                } else {
                    Hint::dim_key("s", "start")
                };
                assert_eq!(
                    v.footer.first(),
                    Some(&want),
                    "{leg}: the footer opens on `s start`, weighted by the gate: {:?}",
                    v.footer_cells()
                );

                // …and on the rendered footer: nothing of the row's identity or state.
                let ft = v.footer_text();
                for absent in [
                    want_icon.to_string(),
                    "lunchbox.stäubchen-north".to_string(),
                    "stäubchen".to_string(),
                    "(orphan)".to_string(),
                    "(stale)".to_string(),
                    badge.glyph().to_string(),
                    badge.label().to_string(),
                ]
                .into_iter()
                .chain(elapsed.clone())
                {
                    assert!(
                        !ft.contains(&absent),
                        "{leg}: the footer restates the row's {absent:?}: {ft:?}"
                    );
                }
                // Nothing leads it either: the list has had no selection cursor since
                // `9a41833` (selection is the row bar), so re-introducing one — a `▸`, which
                // is a scaled `▶` sitting two cells from the real state glyph — fails here.
                assert!(!ft.contains('▸'), "{leg}: a cursor glyph is back: {ft:?}");
            }
        }
    }

    #[test]
    fn group_selected_footer_opens_at_a_key_and_names_nothing() {
        // Selecting a header opens the footer at
        // a key too — no folder icon, no package name, no worded member count, and (it is not
        // a tree row) no connector, guide or chevron. The row itself keeps all of those, and
        // the collapse hint words the chevron's state.
        let mut m = grouped_open();
        for path in ["afkd", "backup", "selfdev"] {
            let v = select_named(&mut m, path);
            // The group arm's four operator cells are fixed too, so its opening hint is the
            // same constant — dim here, since a header's members are all `Starting`.
            assert_eq!(
                v.footer.first(),
                Some(&Hint::dim_key("s", "start")),
                "{path}: the footer opens on `s start`: {:?}",
                v.footer_cells()
            );
            let ft = v.footer_text();
            for absent in ["📦", "📜", path, "service"] {
                assert!(
                    !ft.contains(absent),
                    "{path}: the footer names {absent:?}: {ft:?}"
                );
            }
            for glyph in ['├', '└', '│', '⊞', '⊟', '▸'] {
                assert!(
                    !ft.contains(glyph),
                    "{path}: a tree glyph leaked into the footer: {ft:?}"
                );
            }
            // The row it describes is the tree, and keeps every one of them.
            let row = &v.rows[m.selected_index()];
            assert!(
                row.service.contains(path) && row.service.contains('⊟'),
                "{path}: the row still spells its package under a chevron: {:?}",
                row.service
            );
        }
    }

    /// The footer's action category — everything before the first seam — as `(cell, live)`;
    /// the poisoned card's `✕` note rides there too but is a `Note`, not a key, so it is
    /// skipped.
    fn action_cells(v: &ListView) -> Vec<(String, bool)> {
        v.footer
            .iter()
            .take_while(|h| !matches!(h, Hint::Break))
            .filter_map(|h| match h {
                Hint::Key { live, .. } => {
                    Some((crate::legend::render_text(std::slice::from_ref(h)), *live))
                }
                Hint::Note { .. } => None,
                other => panic!("the actions category is keys and the ✕ note, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn the_service_footer_lives_exactly_the_keys_its_state_can_take() {
        // The selected-service footer prints the same six action cells in the same `s x t r +
        // -` order whatever the card's state — `x` reading `force-stop` on a wedged `Stopping`
        // card, the one relabel — so the block never reflows under the operator; only the
        // weights move, and they are the dispatch gates `crates/app` folds for real. A
        // force-abandoned crash refuses a re-arm, so it dims `s`/`r` too and explains itself
        // with the shared recovery note.
        type Event = fn(String) -> ServiceEvent;
        let armed: Event = |service| ServiceEvent::Armed { service };
        let queued: Event = |service| ServiceEvent::Queued {
            service,
            queue: "ops.heavy".into(),
        };
        let checking: Event = |service| ServiceEvent::Checking { service };
        let ran: Event = |service| ServiceEvent::RunStarted { service };
        let stopping: Event = |service| ServiceEvent::Stopping { service };
        let stopped: Event = |service| ServiceEvent::Paused {
            service,
            paused: true,
        };
        let crashed: Event = |service| ServiceEvent::Crashed {
            service,
            reason: "on_start faulted".into(),
            poisoned: false,
        };
        let abandoned: Event = |service| ServiceEvent::Crashed {
            service,
            reason: "force-stopped; thread abandoned".into(),
            poisoned: true,
        };
        let orphaned: Event = |service| ServiceEvent::Orphaned { service };
        // (case, the events folded onto the selected card → s, x, t, r live).
        let cases: [(&str, &[Event], [bool; 4]); 10] = [
            (
                "starting, its init still running",
                &[],
                [false, true, false, true],
            ),
            ("idle", &[armed], [false, true, true, true]),
            (
                "a settled orphan",
                &[armed, orphaned],
                [false, true, true, true],
            ),
            ("queued on a lane", &[queued], [false, true, false, true]),
            (
                "checking its board",
                &[checking],
                [false, true, false, true],
            ),
            ("busy", &[armed, ran], [false, true, false, true]),
            (
                "a wedged drain",
                &[armed, stopping],
                [false, true, false, false],
            ),
            ("stopped", &[stopped], [true, false, false, true]),
            ("crashed", &[crashed], [true, false, false, true]),
            (
                "force-abandoned",
                &[abandoned],
                [false, false, false, false],
            ),
        ];
        let note = format!("✕ {}", crate::model::POISON_RECOVERY);
        for (case, events, live) in cases {
            let mut m = model();
            for event in events {
                m.apply(event("deploy_stage".into()), m.started);
            }
            let v = view(&m, m.started);
            let stop = if *events == [armed, stopping] {
                "x force-stop"
            } else {
                "x stop"
            };
            let lane = events.contains(&queued);
            let want: Vec<(String, bool)> = [
                "s start",
                stop,
                "t run now",
                "r restart",
                "+ widen",
                "- narrow",
            ]
            .into_iter()
            .zip(live.into_iter().chain([lane, lane]))
            .map(|(cell, live)| (cell.to_string(), live))
            .collect();
            assert_eq!(action_cells(&v), want, "{case}");
            assert_eq!(
                v.footer_text().contains(&note),
                *events == [abandoned],
                "{case}"
            );
        }

        // `t` forces a run of any idle service, whatever its trigger kind.
        let mut m = model();
        m.apply(armed("nightly_docs".into()), m.started);
        m.apply_intent(crate::model::UiIntent::SelectDown);
        assert_eq!(view(&m, m.started).footer_cell("t run now"), Some(true));

        // The whole arm, on an idle card: the actions, then movement and the views (no
        // half-page key on the short list), then the globals — bracket-free, one key a cell.
        let mut m = model();
        m.apply(armed("deploy_stage".into()), m.started);
        assert_eq!(
            view(&m, m.started).footer_text(),
            "s start  x stop  t run now  r restart  + widen  - narrow  o output  i info  \
             Enter peek  g/G first/last  v flat  b busy ○  / find  Ctrl+R reload  ? help  q quit"
        );
    }

    #[test]
    fn poisoned_recovery_wording_is_shared_across_footer_and_info_view() {
        // Parity: the footer note and the info-view `Recovery` row explain the same poisoned
        // dead-end, so they must render byte-identical text — not two hand-copied literals
        // that can drift. Fold one poisoned `Crashed` fixture, pull the value each surface
        // emits, and assert they match (and match the shared source of truth). `crate::parity`
        // proves the same for the trace surfaces.
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
            m.started,
        );
        // The footer note's label (the `✕`-glyph `Hint::Note` the selected-service branch adds).
        let footer = view(&m, m.started).footer;
        let footer_note = footer
            .iter()
            .find_map(|h| match h {
                Hint::Note { glyph, label } if glyph == "✕" => Some(label.clone()),
                _ => None,
            })
            .expect("poisoned footer carries a ✕ recovery note");
        // The info view's `Recovery` row value for the same card.
        m.apply_intent(crate::model::UiIntent::InfoToggle);
        let info = crate::infoview::info_view(&m, m.started, stock()).unwrap();
        let info_row = info
            .rows()
            .find(|(l, _)| l == "Recovery")
            .map(|(_, v)| v.clone())
            .expect("poisoned info view carries a Recovery row");
        assert_eq!(footer_note, info_row, "the two surfaces must not drift");
        assert_eq!(footer_note, crate::model::POISON_RECOVERY);
    }

    #[test]
    fn an_empty_visible_set_carries_no_selection_and_a_plain_footer() {
        let mut m = model();
        // A filter matching nothing.
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        let v = view(&m, m.started);
        assert!(v.rows.is_empty());
        // Still typing → the prompt shows.
        assert_eq!(v.footer_text(), "/ filter: zzz_");
        // Clearing the filter with no rows would leave selected None for an empty model.
        let empty = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        let ev = view(&empty, empty.started);
        assert_eq!(ev.selected, None);
        assert!(ev.footer_text().contains("q quit"));
        // ADR-0030/ADR-0068: the no-selection footer also advertises `[o] output` and `[i] info`.
        assert!(
            ev.footer_text().contains("o output"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            ev.footer_text().contains("i info"),
            "got {:?}",
            ev.footer_text()
        );
        // The selection-requiring keys are omitted entirely — not printed dim, and not in
        // the retired `(…)` parenthetical form either: start, stop and restart all need a
        // selection, and this arm composes no actions category at all (a *different* rule
        // from the state gate, which dims a cell the selected row cannot take right now).
        assert!(
            !ev.footer_text().contains("(s) start"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("(x) stop"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("(r) restart"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("s start"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("x stop"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("r restart"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("(s)"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("(x)"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("(r)"),
            "got {:?}",
            ev.footer_text()
        );
        // Still shows the global keys, with clean spacing (no doubled-gap run).
        assert!(
            ev.footer_text().contains("Ctrl+R reload"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            ev.footer_text().contains("/ find"),
            "got {:?}",
            ev.footer_text()
        );
        assert!(
            ev.footer_text().contains("? help"),
            "got {:?}",
            ev.footer_text()
        );
        // The no-selection footer whitens its keys structurally — no bracket survives.
        assert!(
            !ev.footer_text().contains('['),
            "no bracket in the footer: {:?}",
            ev.footer_text()
        );
        assert!(
            !ev.footer_text().contains("    "),
            "no four-space gap: {:?}",
            ev.footer_text()
        );
    }

    #[test]
    fn flash_replaces_then_reverts_to_the_exact_footer() {
        // Run over every line shape that reaches this channel — the notice census: every
        // ack, report and refusal, with wide-glyph and combining-mark names, the plural
        // fan-out and the daemon's own multi-clause prose.
        for notice in crate::notice::census() {
            let message = notice.text();
            let message = message.as_str();
            let mut m = model();
            let t0 = m.started;
            // The baseline is the *same* model with no flash set, read at the **same** instant
            // as the reverted footer, so the comparison isolates the flash: what must hold is
            // that expiry leaves nothing of the flash behind, not that a hand-typed contextual
            // footer still matches.
            let unflashed = m.clone();
            m.flash(notice, t0);
            // Live for the whole window, reverting byte-for-byte at the boundary (A3/A4).
            assert_eq!(view(&m, t0).footer_text(), message);
            assert_eq!(
                view(
                    &m,
                    t0 + crate::model::FLASH_TIMEOUT - Duration::from_secs(1)
                )
                .footer_text(),
                message
            );
            assert_eq!(
                view(&m, t0 + crate::model::FLASH_TIMEOUT).footer_text(),
                view(&unflashed, t0 + crate::model::FLASH_TIMEOUT).footer_text(),
                "{message}: expiry reverts to the exact contextual footer of an unflashed model"
            );
        }
    }

    /// The flash the precedence tests post: a refusal naming a wide-glyph service, as a gated
    /// `s` would post it.
    fn a_flash() -> Notice {
        Notice::Refused(crate::notice::Refusal::CardState {
            service: "lunchbox.デプロイ".into(),
            badge: Badge::Idle,
        })
    }

    /// [`a_flash`]'s line.
    const A_FLASH: &str = "✕ lunchbox.デプロイ is idle";

    // ---- ADR-0026 slice 5: quitting-mode render + footer precedence -----------

    #[test]
    fn a_quit_drain_renders_each_card_in_its_real_state() {
        // ADR-0026: a quit frame remaps nothing — each row reads the badge the engine's folds
        // put in the model. A card the drain has reached (`ServiceEvent::Draining`) reads
        // `Stopping` with its dwell on the badge (not the run clock) and a blank `Last
        // Activity`, still counted alive, until the engine settles it (`Paused(true)`) to
        // `Stopped`; a card in a later band, which the engine has not reached yet, keeps its
        // own `Idle` (ADR-0026, 2026-10-07: bands stop slowest first).
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "Manual", false),
                CardModel::seed("nightly_docs", "Every 1h", true),
                CardModel::seed("weekly_report", "Every 1w", true),
            ],
        );
        let fold = |m: &mut DashboardModel, event: fn(String) -> ServiceEvent, names: &[&str]| {
            for name in names {
                m.apply(event(name.to_string()), m.started);
            }
        };
        let all = ["deploy_stage", "nightly_docs", "weekly_report"];
        fold(&mut m, |service| ServiceEvent::Armed { service }, &all);
        fold(
            &mut m,
            |service| ServiceEvent::RunStarted { service },
            &["deploy_stage"],
        );
        m.begin_quitting(m.started);
        let draining = |service| ServiceEvent::Draining { service };
        let settled = |service| ServiceEvent::Paused {
            service,
            paused: true,
        };
        let frame = |m: &DashboardModel| -> Vec<(Badge, Option<String>, String)> {
            let v = view(m, m.started + Duration::from_secs(134));
            service_rows(&v)
                .into_iter()
                .map(|r| (badge_of(r), elapsed_of(r), r.liveness.clone()))
                .collect()
        };
        let dwell = || Some("2m 14s".to_string());
        fold(&mut m, draining, &["deploy_stage"]);
        assert_eq!(
            frame(&m),
            [
                (Badge::Stopping, dwell(), String::new()),
                (Badge::Idle, None, String::new()),
                (Badge::Idle, None, String::new()),
            ],
            "the drain reached the busy card's band only"
        );
        assert!(Badge::Stopping.is_alive());
        fold(&mut m, draining, &["nightly_docs", "weekly_report"]);
        fold(&mut m, settled, &["weekly_report"]);
        assert_eq!(
            frame(&m),
            [
                (Badge::Stopping, dwell(), String::new()),
                (Badge::Stopping, dwell(), String::new()),
                (Badge::Stopped, None, String::new()),
            ],
            "every unsettled card is stopping until the engine settles it"
        );
        assert_eq!(
            m.cards[1].badge,
            Badge::Stopping,
            "the stored badge, not a remap"
        );
    }

    #[test]
    fn the_quitting_header_reads_the_drain() {
        // A drain is reported in the header and only there: the `Stopping` badge's own glyph
        // (re-glyphing the badge moves the header with it), the capitalized `Quitting`, and a
        // `(n busy)` count of the runs a forced shutdown would interrupt — a `Stopping` card
        // whose run is still live included — omitted outright at zero. The footer keeps its
        // contextual legend and restates none of it: its one `busy` is the lens key.
        type Event = fn(String) -> ServiceEvent;
        let armed: Event = |service| ServiceEvent::Armed { service };
        let ran: Event = |service| ServiceEvent::RunStarted { service };
        let stopping: Event = |service| ServiceEvent::Stopping { service };
        let cases: [(&str, &[Event], HeaderStatus, &str); 3] = [
            (
                "a run in flight",
                &[armed, ran],
                HeaderStatus::Draining(1),
                " Quitting 0s (1 busy)",
            ),
            (
                "a stopping card with a live run",
                &[armed, ran, stopping],
                HeaderStatus::Draining(1),
                " Quitting 0s (1 busy)",
            ),
            (
                "nothing in flight",
                &[armed],
                HeaderStatus::Draining(0),
                " Quitting 0s",
            ),
        ];
        for (case, events, status, left_rest) in cases {
            let mut m = model();
            for event in events {
                m.apply(event("deploy_stage".into()), m.started);
            }
            m.begin_quitting(m.started);
            let v = view(&m, m.started);
            let p = plan_header(&v.header, 200);
            assert_eq!(
                (&v.header.status, p.dot, p.left_rest.as_str()),
                (&status, Badge::Stopping.glyph(), left_rest),
                "{case}"
            );
            let footer = v.footer_text();
            for prose in ["Quitting", "draining", "busy)", "in-flight"] {
                assert!(!footer.contains(prose), "{case}: {prose:?} in {footer}");
            }
            assert_eq!(
                footer.matches("busy").count(),
                1,
                "{case}: only the lens cell"
            );
        }
        let m = model();
        assert_eq!(
            view(&m, m.started).header.dot,
            '●',
            "the running dot is its own fact"
        );
    }

    #[test]
    fn quitting_keeps_the_selection_in_either_connectivity_state() {
        // A live drain still navigates, so the bar tracks the cursor — and an `afkd top` client
        // that then loses the socket redraws the frozen board with the bar still there: it no
        // longer flips on connectedness at all.
        let mut m = model();
        assert_eq!(view(&m, m.started).selected, Some(1), "the boot selection");
        m.begin_quitting(m.started);
        assert_eq!(view(&m, m.started).selected, Some(1));
        m.apply_intent(crate::model::UiIntent::SelectDown);
        assert_eq!(
            view(&m, m.started).selected,
            Some(2),
            "the bar follows a mid-drain move"
        );
        m.mark_disconnected();
        assert_eq!(
            view(&m, m.started).selected,
            Some(2),
            "the frozen board keeps the cursor"
        );
    }

    /// The drain fixture the quitting-footer tests share: two groups, adversarial names (a
    /// long ASCII one, a wide-unicode one), and a badge spread that between them would
    /// advertise **every** refused hint — an `Idle` (`stop`/`trigger`/`restart`), a stopped
    /// one (`start`), one wedged in `Stopping` (`force-stop`) and a force-abandoned
    /// `Crashed` (poisoned, whose `start` is state-gated off anyway) — plus one live run so
    /// the header has a real `(n busy)` to report.
    fn draining() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "Manual", false),
                CardModel::seed(
                    "a_very_long_nightly_documentation_rebuild_service",
                    "Every 1h",
                    true,
                ),
                CardModel::seed("宽字符备份服务", "Manual", false),
                CardModel::seed("wedged_worker", "Manual", false),
                CardModel::seed("poisoned_worker", "Manual", false),
            ],
        );
        for (i, group) in [
            "web.conf",
            "web.conf",
            "workers.conf",
            "workers.conf",
            "workers.conf",
        ]
        .into_iter()
        .enumerate()
        {
            m.cards[i].group = group.to_string();
        }
        let t = m.started;
        // Idle + a live run on the first, stopped on the second, `Stopping` on the wedged
        // one, and a force-abandoned crash on the last.
        for event in [
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            ServiceEvent::Armed {
                service: "宽字符备份服务".into(),
            },
            ServiceEvent::RunStarted {
                service: "宽字符备份服务".into(),
            },
            ServiceEvent::Paused {
                service: "a_very_long_nightly_documentation_rebuild_service".into(),
                paused: true,
            },
            ServiceEvent::Stopping {
                service: "wedged_worker".into(),
            },
            ServiceEvent::Crashed {
                service: "poisoned_worker".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
        ] {
            m.apply(event, t);
        }
        // Grouped view (the boot default is flat — ADR-0066 amendment); the post-`seed` stamp
        // leaves the collapse set empty, so expand both so a cursor can reach a member.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — web.conf header
        m.apply_intent(crate::model::UiIntent::SelectDown); // row 1 — workers.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        m
    }

    #[test]
    fn quitting_footer_is_the_contextual_footer_minus_refused() {
        // The "cannot advertise a refused key, cannot hide a live one" proof, computed
        // rather than hand-listed. Over `total_rebind` every action owns a unique glyph, so
        // each rendered key cell can be attributed to its action: the quitting footer must be
        // the ordinary footer with exactly the `REFUSED_WHILE_QUITTING` cells removed.
        //
        // Only the `Key` cells are compared, deliberately: `is_quitting()` independently
        // suppresses the row's own `(orphan)`/`(stale)` markers, which is a different
        // surface from this card's.
        let km = total_rebind();
        let refused: Vec<String> = crate::keys::REFUSED_WHILE_QUITTING
            .iter()
            .map(|&a| {
                Keys::from(&km)
                    .primary(a)
                    .expect("a total rebind binds every action")
            })
            .collect();
        // A key cell survives the drain iff none of its `/`-joined glyphs names a refused
        // action (a pair cell drops whole when either half is refused).
        let survives = |cell: &str| !cell.split('/').any(|g| refused.iter().any(|r| r == g));

        let mut m = draining();
        m.begin_quitting(m.started);
        // Every cursor position the drain footer can describe, plus the filter branches.
        let rows = view(&m, m.started).rows.len();
        for row in 0..rows {
            m.apply_intent(crate::model::UiIntent::SelectFirst);
            for _ in 0..row {
                m.apply_intent(crate::model::UiIntent::SelectDown);
            }
            for needle in ["", "宽字符"] {
                if !needle.is_empty() {
                    m.apply_intent(crate::model::UiIntent::FilterBegin);
                    for c in needle.chars() {
                        m.apply_intent(crate::model::UiIntent::FilterPush(c));
                    }
                    m.apply_intent(crate::model::UiIntent::FilterConfirm);
                }
                // `footer()` directly, so the *same* model (same rows, same cursor) is
                // rendered under both bits — the only difference is the suppression under
                // test.
                let rows = list_view(&m, m.started, Keys::from(&km)).rows;
                let cursor = (!rows.is_empty()).then(|| m.selected_index());
                let cells = |quitting: bool| -> Vec<(String, String)> {
                    footer(
                        &m,
                        &rows,
                        cursor,
                        m.started,
                        Keys::from(&km).quitting(quitting),
                    )
                    .into_iter()
                    .filter_map(|h| match h {
                        Hint::Key { keys, label, .. } => Some((keys, label)),
                        _ => None,
                    })
                    .collect()
                };
                let plain = cells(false);
                let drained = cells(true);
                let expected: Vec<_> = plain
                    .iter()
                    .filter(|(cell, _)| survives(cell))
                    .cloned()
                    .collect();
                assert_eq!(
                    drained, expected,
                    "row {row} (filter {needle:?}): the drained footer is the contextual \
                     footer minus exactly the refused cells"
                );
                m.apply_intent(crate::model::UiIntent::FilterClear);
            }
        }
        // Sanity, twofold: the fixture really does exercise the suppression (so an all-empty
        // diff can never pass this vacuously), and `list_view` derives the bit from the model
        // — the drained footer is what a caller handing in a plain `Keys` actually gets.
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        m.apply_intent(crate::model::UiIntent::SelectDown);
        let rows = list_view(&m, m.started, Keys::from(&km)).rows;
        let cursor = Some(m.selected_index());
        let plain = footer(
            &m,
            &rows,
            cursor,
            m.started,
            Keys::from(&km).quitting(false),
        );
        let drained = list_view(&m, m.started, Keys::from(&km)).footer;
        assert!(
            drained.len() < plain.len(),
            "the fixture must lose hints to the drain: {drained:?} vs {plain:?}"
        );
        // And on the stock keymap the drained legend is the operator's whole contextual
        // footer bar the reload — never a drain report, which is the header's alone.
        let stock_footer = view(&m, m.started).footer_text();
        assert!(stock_footer.starts_with("s start"), "{stock_footer}");
        for gone in ["reload", "Ctrl+R", "Quitting", "draining"] {
            assert!(!stock_footer.contains(gone), "{gone:?} in {stock_footer}");
        }
    }

    #[test]
    fn footer_precedence_is_typing_over_flash_over_contextual() {
        // Precedence (slice 5), three levels deep: filter-typing > transient flash > normal
        // contextual. Quitting owns no level — the drain is the header's report — and a flash
        // never flips the header's run state.
        let mut m = model();
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dep".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        assert_eq!(view(&m, m.started).footer_text(), "/ filter: dep_");
        m.flash(a_flash(), m.started);
        assert_eq!(
            view(&m, m.started).footer_text(),
            "/ filter: dep_",
            "typing beats a live flash"
        );
        // Confirming the filter ends the typing; the still-live flash takes the line, and the
        // header still reads the daemon's state.
        m.apply_intent(crate::model::UiIntent::FilterConfirm);
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_text(),
            A_FLASH,
            "a flash beats the contextual footer"
        );
        assert_eq!(v.header.state_word, "Running");
        // Once it expires the contextual footer returns — never stuck on the typing prompt —
        // with the active needle and the key that clears it.
        let expired = view(&m, m.started + crate::model::FLASH_TIMEOUT).footer_text();
        assert!(
            expired.starts_with("s start") && expired.contains("/dep") && expired.contains("(esc)"),
            "{expired:?}"
        );

        // Quitting changes none of that: with a live flash the flash still owns the footer,
        // and once it expires the contextual legend returns rather than a drain banner.
        m.begin_quitting(m.started);
        assert_eq!(view(&m, m.started).footer_text(), A_FLASH);
        let ft = view(&m, m.started + crate::model::FLASH_TIMEOUT).footer_text();
        assert!(
            ft.contains("o output") && ft.contains("? help") && !ft.contains("deploy_stage"),
            "the expired flash reverts to the contextual legend, not a drain prompt: {ft:?}"
        );
    }

    #[test]
    fn format_elapsed_spells_two_units() {
        // The one duration vocabulary: the two largest units, a space between them, no zero
        // padding, and a whole higher unit dropping its trailing zero.
        for (secs, want) in [
            (45, "45s"),
            (62, "1m 2s"),
            (134, "2m 14s"),
            (600, "10m"),
            (1_000, "16m 40s"),
            (3_600, "1h"),
            (3_720, "1h 2m"),
            (14_589, "4h 3m"),
            (86_400, "1d"),
            (273_600, "3d 4h"),
        ] {
            assert_eq!(format_elapsed(Duration::from_secs(secs)), want, "{secs}s");
        }
    }

    /// Open the activity peek on a single top-level (bare, un-namespaced) service carrying one trace
    /// node labelled `label`, returning the model ready to lay out.
    fn peeked_service(label: &str) -> DashboardModel {
        peeked_service_detail(label, "")
    }

    /// [`peeked_service`], but the node also carries `detail` — so the peek line is the composed
    /// `<glyph> <label> <detail>` (a tool node's shape).
    fn peeked_service_detail(label: &str, detail: &str) -> DashboardModel {
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "Manual", false)], // empty group ⇒ top-level row
        );
        m.apply_trace(
            "svc",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: label.into(),
                    detail: detail.into(),
                },
                at: StampTime {
                    year: 2026,
                    month: 7,
                    day: 16,
                    hour: 9,
                    minute: 0,
                    second: 0,
                    millis: 0,
                },
            },
        );
        m.select_initial(); // row 0 — the top-level service
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek it
        m
    }

    /// Open the peek on a single top-level service carrying one **closed** node of `kind`/
    /// `status` with the given rail facts (elapsed/out/cost), so a layout test can assert the
    /// peek line's metadata rail (result/duration/output/cost) matches the run tree.
    #[allow(clippy::too_many_arguments)]
    fn peeked_closed(
        kind: afkd_engine::trace::NodeKind,
        label: &str,
        detail: &str,
        status: afkd_engine::trace::NodeStatus,
        elapsed_ms: u64,
        out: Option<afkd_engine::trace::OutSize>,
        cost: Option<f64>,
    ) -> DashboardModel {
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "Manual", false)],
        );
        m.apply_trace(
            "svc",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind,
                    label: label.into(),
                    detail: detail.into(),
                },
                at: StampTime {
                    year: 2026,
                    month: 7,
                    day: 16,
                    hour: 9,
                    minute: 0,
                    second: 0,
                    millis: 0,
                },
            },
        );
        m.apply_trace(
            "svc",
            TraceEvent::Closed {
                id: 1,
                status,
                elapsed_ms,
                out,
                cost,
                turns: None,
                tokens: None,
            },
        );
        m.select_initial();
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek it
        m
    }

    #[test]
    fn the_peek_line_reads_the_trees_rail_and_sheds_its_label() {
        // The activity peek is a compact slice of the `o` tree: one row per node carrying the
        // same OUT / TOOK / ST rail the tree draws — an agent's cost, a command's line count,
        // empty cells (never a fabricated `0`/`$0.00`) where a node has no metric — right-
        // flushed so the line fills the stamped width exactly. A label too long for it,
        // `label detail` included, sheds to `…` on one row and never pushes ST off the end.
        // Every other cell of a peek row is empty.
        use afkd_engine::trace::{NodeKind, NodeStatus, OutSize};
        let closed = |kind, label, detail, status, ms, out, cost| {
            peeked_closed(kind, label, detail, status, ms, out, cost)
        };
        let (lines, cost) = (OutSize::Lines, Some(0.42));
        let cases = [
            (
                "a closed command",
                closed(
                    NodeKind::Cmd,
                    "cargo test",
                    "",
                    NodeStatus::Ok,
                    1_200,
                    Some(lines(14)),
                    None,
                ),
                80,
                "▏ ⚙\u{fe0e} cargo test 14 ln 1.2s ✓\u{fe0e}",
            ),
            (
                "an agent's cost",
                closed(
                    NodeKind::Agent,
                    "builder",
                    "20-plan-build.md",
                    NodeStatus::Ok,
                    243_000,
                    None,
                    cost,
                ),
                80,
                "▏ 🤖 builder 20-plan-build.md $0.42 4m 3s ✓\u{fe0e}",
            ),
            (
                "a failed guard",
                closed(
                    NodeKind::Guard,
                    "test -f blocked",
                    "",
                    NodeStatus::Failed,
                    0,
                    None,
                    None,
                ),
                60,
                "▏ ⊘\u{fe0e} test -f blocked 0.0s ✗\u{fe0e}",
            ),
            (
                "a long label",
                peeked_service("a-very-long-command-line-that-overruns-the-narrow-column"),
                14,
                "▏ ⚙\u{fe0e} a-ver… ⋯\u{fe0e}",
            ),
            (
                "a label and its detail",
                peeked_service_detail("Bash", "cargo test -p afkd-lang --all-features"),
                14,
                "▏ ⚙\u{fe0e} Bash … ⋯\u{fe0e}",
            ),
        ];
        for (case, mut m, width, want) in cases {
            m.set_list_content_width(width);
            let v = list_view_stock(&m, Instant::now());
            let peeks: Vec<&Row> = v
                .rows
                .iter()
                .filter(|r| matches!(r.kind, RowKind::Peek { .. }))
                .collect();
            let [peek] = peeks[..] else {
                panic!("{case}: one peek row, got {peeks:?}");
            };
            // The rail's spacing is the shared `rail_line`'s (pinned by the tree's parity test);
            // here the cells it carries, and that the line fills the stamped width exactly.
            let cells = peek
                .service
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(cells, want, "{case}");
            assert_eq!(
                UnicodeWidthStr::width(peek.service.as_str()),
                width,
                "{case}"
            );
            assert!(peek.trigger.is_empty() && peek.liveness.is_empty() && peek.next.is_empty());
        }
    }

    #[test]
    fn the_peek_bar_sits_under_its_service_icons_last_cell() {
        // The peek gutter repeats its service row's lead — the flat board's none, the grouped
        // board's chevron lead-in for a top-level row, a member's guide column — then reserves
        // the icon's width less one, so the `▏` bar hangs off the icon's **last** cell at either
        // icon width; no reconcile-marker slot is reserved. A member's lead is its guides, so
        // the top-level lead is inert there.
        let (bar, blank) = (Guide::fixed(true), Guide::fixed(false));
        // (case, the row's lead, its guides, the icon's width → the gutter).
        let cases = [
            (
                "flat, top level",
                "",
                vec![],
                2,
                format!(" {TREE_BODY_BAR}"),
            ),
            (
                "flat, a one-cell icon",
                "",
                vec![],
                1,
                TREE_BODY_BAR.to_string(),
            ),
            (
                "grouped, top level",
                TREE_TOP_LEVEL_INDENT,
                vec![],
                2,
                format!("{TREE_TOP_LEVEL_INDENT} {TREE_BODY_BAR}"),
            ),
            (
                "grouped, a one-cell icon",
                TREE_TOP_LEVEL_INDENT,
                vec![],
                1,
                format!("{TREE_TOP_LEVEL_INDENT}{TREE_BODY_BAR}"),
            ),
            (
                "a mid member",
                TREE_TOP_LEVEL_INDENT,
                vec![bar],
                2,
                format!("{TREE_GUIDE_BAR} {TREE_BODY_BAR}"),
            ),
            (
                "a mid member, one-cell icon",
                TREE_TOP_LEVEL_INDENT,
                vec![bar],
                1,
                format!("{TREE_GUIDE_BAR}{TREE_BODY_BAR}"),
            ),
            (
                "a last member",
                TREE_TOP_LEVEL_INDENT,
                vec![blank],
                2,
                format!("{TREE_GUIDE_BLANK} {TREE_BODY_BAR}"),
            ),
            (
                "a member ignores the lead",
                "",
                vec![bar],
                2,
                format!("{TREE_GUIDE_BAR} {TREE_BODY_BAR}"),
            ),
        ];
        for (case, lead, guides, icon_width, want) in cases {
            assert_eq!(peek_gutter(lead, &guides, icon_width), want, "{case}");
        }

        // End to end, over a wide-CJK label with a long detail and both views of one model: the
        // bar column, read off the rendered strings, is the icon's last cell, and the gutter
        // ends at the name column — except under a marked row, whose name the marker pushes
        // right while the peek stays put.
        let mut m = peeked_service_detail(
            "日本語のラベル",
            "/home/marisa/Projects/afkd/crates/tui/src/layout.rs --check --very-long-flag",
        );
        let columns = |m: &DashboardModel| {
            let v = list_view_stock(m, Instant::now());
            let row = |peek: bool| {
                v.rows
                    .iter()
                    .find(|r| matches!(r.kind, RowKind::Peek { .. }) == peek)
                    .expect("the service and its peek")
                    .clone()
            };
            let (svc, peek) = (row(false), row(true));
            let icon = card_icon(&m.cards[0]);
            let col = |s: &str, at: usize| UnicodeWidthStr::width(&s[..at]);
            let icon_col = col(&svc.service, svc.service.find(icon).expect("the icon"));
            let bar_col = col(&peek.service, peek.service.find('▏').expect("the bar"));
            let gutter_end = bar_col + UnicodeWidthStr::width(TREE_BODY_BAR);
            let name_col = col(&svc.service, svc.name_range.start);
            (icon_col, bar_col - icon_col, name_col - gutter_end)
        };
        assert_eq!(columns(&m), (0, 1, 0), "flat: the icon at column 0");
        m.cards[0].orphan = true;
        assert_eq!(
            columns(&m),
            (0, 1, UnicodeWidthStr::width(ORPHAN_MARKER)),
            "a marked row's name sits marker-width right of its peek"
        );
        m.cards[0].orphan = false;
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        assert_eq!(
            columns(&m),
            (UnicodeWidthStr::width(TREE_TOP_LEVEL_INDENT), 1, 0),
            "grouped: the peer row keeps the chevron lead-in"
        );
    }

    #[test]
    fn the_run_header_row_equals_its_list_row() {
        // ADR-0071 header↔list **parity**: the run view's pinned header is built by the shared
        // `service_row` seam, so it equals — cell for cell — the `Row` `list_view` emits for
        // the same service. Over a rich busy top-level row (a wide-unicode name, a live `▶ Busy`
        // elapsed, a recent activity age), where the flat board's row carries no prefix at all,
        // and over both families of the family board, whose header pins the family's row card
        // with the very count and busy share the list row shows.
        let now = Instant::now();
        let mut m = DashboardModel::seed(
            "afkd.conf",
            now,
            vec![CardModel::seed("宽字符服务_afkd_selfdev", "Kanban", false)],
        );
        let card = &mut m.cards[0];
        card.badge = Badge::Busy;
        card.in_flight_since = Some(now - Duration::from_secs(712));
        card.last_activity_at = Some(now - Duration::from_secs(1));
        let header = service_row(&m, &m.cards[0], "", NameStyle::Qualified, now);
        assert_eq!(&header, view(&m, now).rows.first().expect("the row"));
        assert!(matches!(
            header.kind,
            RowKind::Service {
                badge: Badge::Busy,
                elapsed: Some(_),
                ..
            }
        ));
        assert_eq!(header.liveness, "1s");

        let mut m = crate::model::testkit::family_board();
        let now = m.started + Duration::from_secs(250);
        for name in ["selfdev.develop", "harbour.夜間_backup"] {
            let list = list_view_stock(&m, now);
            let list_row = list.rows.iter().find(|r| r.name == name).expect("the row");
            while m.selected_card().map(|c| c.name.as_str()) != Some(name) {
                m.apply_intent(crate::model::UiIntent::SelectDown);
            }
            m.apply_intent(crate::model::UiIntent::TreeOpen);
            let card = m.tree_card().expect("the run view's row card");
            let header = service_row(&m, card, "", NameStyle::Qualified, now);
            assert_eq!(&header, list_row, "{name}");
            assert!(matches!(
                header.kind,
                RowKind::Service {
                    badge: Badge::Busy,
                    busy: Some(_),
                    elapsed: Some(_),
                    ..
                }
            ));
            m.apply_intent(crate::model::UiIntent::TreeExit);
        }
    }

    /// The realistic host-load reading the strip tests print: a busy-but-not-pegged box,
    /// 9.7G of 16G resident, asymmetric traffic — real magnitudes, not round placeholders.
    /// The newest entry of [`window`], so it is the reading whose numbers the strip carries.
    fn load() -> HostLoad {
        HostLoad {
            cpu_pct: 38,
            mem_used: 10_415_140_044,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps: 1_258_291,
            tx_bps: 90_112,
        }
    }

    /// The depth of the module's fixtures, deliberately **not** [`TREND_MAX_CELLS`]: the
    /// goldens below are 13-cell lanes at a hundred columns, and a fixture whose values are a
    /// function of the index rewrites every one of them when the cap moves. Pinned here so the
    /// cap is free to grow.
    const WINDOW_CELLS: usize = 32;

    /// The 32 seconds behind that reading — a box that pulled a large clone and settled.
    /// cpu wobbles through the thirties (a wobble, not a ramp: a lane that read as one slope
    /// would prove nothing about the ladder), memory drifts a few hundred MB, the receive
    /// rate decays from exactly 4 MiB/s to [`load`]'s 1.2M/s, and the transmit rate sits flat
    /// at the ack rate throughout — the asymmetry the two net lanes exist to show. Oldest →
    /// newest, `load()` last.
    fn window() -> Vec<HostLoad> {
        let mut window: Vec<HostLoad> = (0..WINDOW_CELLS - 1)
            .map(|i| HostLoad {
                cpu_pct: 30 + (i as u8 * 7) % 11,
                mem_used: 10_415_140_044 - (i as u64 % 5) * 41_943_040,
                // 4 MiB/s at the head, halving every four seconds toward the settled rate.
                rx_bps: 1_258_291 + (2_936_013 >> (i / 4)),
                ..load()
            })
            .collect();
        window.push(load());
        window
    }

    /// The same box, [`TREND_MAX_CELLS`] seconds deep — the fixture for the widths that fill a
    /// lane to the cap. cpu keeps [`window`]'s wobble (computed in `usize` and cast after, so
    /// the arithmetic does not overflow a `u8` at any depth) and the receive rate walks the
    /// same halving decay on an eight-second cycle, so a 256-cell lane carries shape across its
    /// whole length rather than a flat tail. Its peak is [`window`]'s, which keeps the net
    /// autoscale — and so the drawn ladder — comparable between the two. Oldest → newest,
    /// `load()` last.
    fn deep_window() -> Vec<HostLoad> {
        let mut window: Vec<HostLoad> = (0..TREND_MAX_CELLS - 1)
            .map(|i| HostLoad {
                cpu_pct: 30 + ((i * 7) % 11) as u8,
                mem_used: 10_415_140_044 - (i as u64 % 5) * 41_943_040,
                rx_bps: 1_258_291 + (2_936_013 >> (i % 8)),
                ..load()
            })
            .collect();
        window.push(load());
        window
    }

    /// A strip's drawn text — the spans concatenated, i.e. exactly what the shell paints.
    fn strip_text(strip: &LoadStrip) -> String {
        strip.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// A strip's drawn width, measured the way the terminal measures it.
    fn strip_width(strip: &LoadStrip) -> usize {
        unicode_width::UnicodeWidthStr::width(strip_text(strip).as_str())
    }

    /// The strip's lit runs, in paint order — the four newest trend cells and the four values
    /// at the trend rung, the values alone once the trends shed.
    fn strip_lit(strip: &LoadStrip) -> Vec<&str> {
        strip
            .spans
            .iter()
            .filter(|s| s.lit)
            .map(|s| s.text.as_str())
            .collect()
    }

    /// Each lane's drawn text, read off the **drawn spans** rather than recomputed from the
    /// allocator: the runs between a label and the value it feeds, in lane order (cpu, mem,
    /// net down, net up). A shed rung yields none.
    fn lanes(strip: &LoadStrip) -> Vec<String> {
        let is_lane = |text: &str| text.chars().all(|c| c == ' ' || TREND_LADDER.contains(&c));
        let mut lanes = Vec::new();
        let mut cells = String::new();
        let mut lane = false;
        for span in &strip.spans {
            match span.text.as_str() {
                LOAD_CPU_LABEL | LOAD_MEM_LABEL | LOAD_NET_LABEL | " ↑" => {
                    (lane, cells) = (true, String::new())
                }
                text if lane && is_lane(text) => cells.push_str(text),
                // The value the label feeds closes its lane — and a shed rung, whose label is
                // followed straight by its value, contributes none.
                _ if lane => {
                    if !cells.is_empty() {
                        lanes.push(std::mem::take(&mut cells));
                    }
                    lane = false;
                }
                _ => {}
            }
        }
        lanes
    }

    /// Each lane's width in cells — every glyph the ladder and the blank head draw is width 1.
    fn lane_widths(strip: &LoadStrip) -> Vec<usize> {
        lanes(strip).iter().map(|l| l.chars().count()).collect()
    }

    #[test]
    fn format_bytes_switches_its_decimal_at_ten() {
        // The magnitude ladder, across every boundary that decides a spelling — including the
        // one that rounds *up* across the ten-boundary (10 * 1024 − 1 is 9.999k, which must
        // read `10k` rather than a four-cell `10.0k`) and `u64::MAX`, which must neither
        // panic nor overflow past the `T` suffix.
        for (n, want) in [
            (0u64, "0"),
            (1, "1"),
            (1023, "1023"),
            (1024, "1.0k"),
            (10 * 1024 - 1, "10k"),
            (10 * 1024, "10k"),
            (90_112, "88k"),
            (1_258_291, "1.2M"),
            (10_415_140_044, "9.7G"),
            (16 * 1024 * 1024 * 1024, "16G"),
            (1024u64.pow(4), "1.0T"),
            (u64::MAX, "16777216T"),
        ] {
            assert_eq!(format_bytes(n), want, "format_bytes({n})");
        }
    }

    #[test]
    fn the_strip_draws_four_trend_lanes_over_the_house_connector() {
        // The trend rung at a roomy width: four lanes — cpu, mem, net down, net up — each its
        // own last seconds with the oldest cell left and the newest hard against the number it
        // produced, joined by the house ` · ` (§6, never a bare gap). Every variable value keeps
        // its four-cell pad so nothing right of it jitters as the reading moves — the `88k` tail
        // reads `  88k/s` — and memory reads used/total rather than a second percentage. The row
        // opens on `CPU` at column 0, exactly where the title above it and the rows below it
        // open.
        let strip = plan_load_strip(&window(), 100).expect("a wide pane draws the full strip");
        assert_eq!(
            strip_text(&strip),
            "CPU ▃▄▃▃▄▃▄▄▃▄▃▃▄  38% · Mem ▅▅▅▅▅▅▅▅▅▅▅▅▅ 9.7G/16G · Net ↓▆▆▆▆▅▅▅▅▅▅▅▅ 1.2M/s ↑▁▁▁▁▁▁▁▁▁▁▁▁  88k/s"
        );
        // The trends took every cell the text left bar one: the fixed-width text leaves the
        // pane an odd cell that four equal lanes cannot divide, and it goes undrawn on the
        // right rather than parked on the left, where it would read as an indent.
        assert_eq!(strip_width(&strip), 99);
        // Read off the drawn spans, not off the allocator: the two net lanes are always equal,
        // cpu and mem differ by at most one, and every share is inside the clamp.
        let lanes = lane_widths(&strip);
        assert_eq!(lanes, vec![13, 13, 12, 12]);
        assert_eq!(lanes[2], lanes[3], "the net lanes are equal: {lanes:?}");
        assert!(lanes[0].abs_diff(lanes[1]) <= 1, "cpu vs mem: {lanes:?}");
        assert!(
            lanes
                .iter()
                .all(|n| (TREND_MIN_CELLS..=TREND_MAX_CELLS).contains(n)),
            "a share left the clamp: {lanes:?}"
        );
        // Exactly eight lit runs: each lane's newest cell and the value it produced, adjacent,
        // so the eye lands on "now" without a second hue. Nothing else leaves the dim line.
        assert_eq!(
            strip_lit(&strip),
            [
                "▄",
                "  38%",
                "▅",
                " 9.7G/16G",
                "▅",
                " 1.2M/s",
                "▁",
                "  88k/s"
            ]
        );
        // Every glyph the row draws is the one eighths ladder — no bar survives.
        assert!(
            !strip_text(&strip).contains('░'),
            "a fill bar cell survived: {:?}",
            strip_text(&strip)
        );
    }

    #[test]
    fn the_trend_floor_is_a_visible_mark_never_a_blank() {
        // The guard/zero-output case: an idle box with no traffic and no memory reading at all
        // (a peer could send one). Every lane draws the ladder's floor rather than a blank —
        // a blank cell means "no history yet" and nothing else — and nothing divides by zero,
        // neither `mem_pct`'s ratio nor the net lanes' scale (`0u64` has no next power of two
        // above it, so the floor is what they land on).
        let idle = HostLoad {
            cpu_pct: 0,
            mem_used: 0,
            mem_total: 0,
            rx_bps: 0,
            tx_bps: 0,
        };
        // A zero reads `   0` in every value, not `0`: the four-cell pad is what keeps this row
        // the same shape as a busy one, so the lanes do not re-slice as the traffic starts.
        let strip = plan_load_strip(&vec![idle; TREND_MAX_CELLS], 80).unwrap();
        assert_eq!(
            strip_text(&strip),
            "CPU ▁▁▁▁▁▁▁▁▁   0% · Mem ▁▁▁▁▁▁▁▁    0/0 · Net ↓▁▁▁▁▁▁▁▁    0/s ↑▁▁▁▁▁▁▁▁    0/s"
        );
        // 1% reads the floor too: the ladder's bottom rung is already a visible mark, which
        // retires the old bar's never-round-a-live-reading-down-to-empty rule.
        assert_eq!(pct_level(0), pct_level(1));
        // …and a pegged box tops the ladder out rather than overshooting it. `█` now means
        // "top rung", never "the bar is full".
        let pegged = HostLoad {
            cpu_pct: 100,
            mem_used: 16 * 1024 * 1024 * 1024,
            ..load()
        };
        let strip = plan_load_strip(&vec![pegged; TREND_MAX_CELLS], 100).unwrap();
        assert!(
            strip_text(&strip).starts_with("CPU █████████████ 100% · Mem █████████████  16G/16G"),
            "a pegged box tops both lanes: {:?}",
            strip_text(&strip)
        );
        // cpu and mem index an absolute `0..=100`, never the window: a box flat at 28% all day
        // must *look* flat, and must not be lifted to the ladder's top by autoscaling.
        let flat = HostLoad {
            cpu_pct: 28,
            mem_used: 4 * 1024 * 1024 * 1024,
            ..load()
        };
        let strip = plan_load_strip(&vec![flat; TREND_MAX_CELLS], 100).unwrap();
        assert!(
            strip_text(&strip).starts_with("CPU ▃▃▃▃▃▃▃▃▃▃▃▃▃  28% · Mem ▃▃▃▃▃▃▃▃▃▃▃▃▃ 4.0G/16G"),
            "an absolute scale draws a flat box flat and low: {:?}",
            strip_text(&strip)
        );
    }

    #[test]
    fn the_strip_sheds_the_trends_as_a_group_then_net_then_mem_and_never_overruns() {
        // The ladder, swept exhaustively rather than sampled: at **every** width from 1 to 1100
        // — past the width that fills four lanes to the cap — the drawn spans must fit the pane
        // (never wrap, never clip), and each thing, once shed, must stay shed as the pane
        // narrows, so a rung can never come back and re-overrun a width below the one that
        // dropped it. Over `deep_window`, the only fixture deep enough to fill the wide half.
        const SWEEP: usize = 1100;
        let window = deep_window();
        // The widest row the lanes can draw: this fixture's text plus four capped lanes.
        let full = 49 + 4 * TREND_MAX_CELLS;
        let planned: Vec<Option<LoadStrip>> =
            (0..=SWEEP).map(|w| plan_load_strip(&window, w)).collect();
        let (mut had_trends, mut had_net, mut had_mem) = (false, false, false);
        for w in (1..=SWEEP).rev() {
            let Some(strip) = &planned[w] else {
                // Below the last rung there is nothing to draw — and once nothing fits,
                // nothing wider is being asserted here (the sweep runs widest-first).
                continue;
            };
            let text = strip_text(strip);
            assert!(
                strip_width(strip) <= w,
                "the strip overran a {w}-column pane: {text:?}"
            );
            assert!(
                !text.contains('░'),
                "a fill-bar cell survived at {w}: {text:?}"
            );
            let lanes = lane_widths(strip);
            let (trends, net, mem) = (
                !lanes.is_empty(),
                text.contains(LOAD_NET_LABEL),
                text.contains(LOAD_MEM_LABEL),
            );
            if w < SWEEP {
                assert!(
                    !(trends && !had_trends),
                    "a trend came back at {w}: {text:?}"
                );
                assert!(!(net && !had_net), "`net` came back at {w}: {text:?}");
                assert!(!(mem && !had_mem), "`mem` came back at {w}: {text:?}");
            }
            (had_trends, had_net, had_mem) = (trends, net, mem);
            if trends {
                // At the trend rung the row starts at column 0 and fills the pane to within
                // the one cell four equal lanes cannot divide — and above the cap it is the
                // capped row, still anchored left and simply ending short. The two net lanes
                // are equal, cpu and mem one cell apart at most, every share inside the clamp.
                assert!(
                    !text.starts_with(' '),
                    "the trend rung opens on a pad at {w}: {text:?}"
                );
                assert!(
                    strip_width(strip) >= (w - 1).min(full),
                    "the trend rung floats at {w}: {text:?}"
                );
                assert_eq!(lanes.len(), 4, "four lanes or none at {w}: {lanes:?}");
                assert_eq!(lanes[2], lanes[3], "the net lanes differ at {w}: {lanes:?}");
                assert!(
                    lanes[0].abs_diff(lanes[1]) <= 1,
                    "cpu vs mem at {w}: {lanes:?}"
                );
                assert!(
                    lanes
                        .iter()
                        .all(|n| (TREND_MIN_CELLS..=TREND_MAX_CELLS).contains(n)),
                    "a share left the clamp at {w}: {lanes:?}"
                );
                // …and no lane is narrower than it was one column *narrower*: a lane that
                // shrank as the terminal grew would read as a bug in the row.
                if let Some(previous) = planned[w - 1].as_ref().map(lane_widths) {
                    if !previous.is_empty() {
                        assert!(
                            lanes
                                .iter()
                                .zip(&previous)
                                .all(|(now, before)| now >= before),
                            "a lane shrank between {} and {w}: {previous:?} → {lanes:?}",
                            w - 1
                        );
                    }
                }
            }
        }
        // The exact rung boundaries for this reading — `deep_window`'s newest sample is
        // `load()`, so the shed rungs read exactly as they always have — pinned so a future
        // width change fails loudly rather than silently shedding a segment one column
        // earlier. Below four lanes of `TREND_MIN_CELLS` the trends go **as one group**: a row
        // where cpu has history and net does not is worse than a row with none. The boundary
        // is `text + 4 × TREND_MIN_CELLS`, and it sits one column higher than it once did
        // because the values are now their widest selves always (49 + 24, never 48 + 24).
        let at = |w: usize| planned[w].as_ref().map(strip_text);
        assert!(!lane_widths(planned[73].as_ref().unwrap()).is_empty());
        assert!(lane_widths(planned[72].as_ref().unwrap()).is_empty());
        assert_eq!(
            at(71).as_deref(),
            Some("CPU  38% · Mem 9.7G/16G · Net ↓1.2M/s ↑88k/s")
        );
        assert_eq!(at(44).as_deref().map(|t| t.contains("Net ")), Some(true));
        assert_eq!(at(43).as_deref().map(|t| t.contains("Net ")), Some(false));
        assert_eq!(at(43).as_deref().map(|t| t.contains("Mem ")), Some(true));
        assert_eq!(at(22).as_deref().map(|t| t.contains("Mem ")), Some(false));
        assert_eq!(at(8).as_deref(), Some("CPU  38%"));
        assert_eq!(
            at(7),
            None,
            "below the bare percent there is nothing honest"
        );
    }

    #[test]
    fn the_net_lanes_share_one_scale_at_the_windows_peak_octave() {
        // **One** scale over rx and tx together: a download ten times its upload is drawn ten
        // times taller. Scaling the lanes apart would draw a 2 MiB/s download and a 200 KiB/s
        // upload at the same height, throwing away the asymmetry the split exists to show.
        let asymmetric = HostLoad {
            rx_bps: 2_000_000,
            tx_bps: 200_000,
            ..load()
        };
        let strip = plan_load_strip(&vec![asymmetric; TREND_MAX_CELLS], 100).unwrap();
        let text = strip_text(&strip);
        assert!(
            text.contains("↓████████████ 1.9M/s") && text.contains("↑▂▂▂▂▂▂▂▂▂▂▂▂ 195k/s"),
            "the two lanes did not share one scale: {text:?}"
        );

        // The floor is a **noise** floor, not a guess at the link's speed: a host whose own
        // ceiling is 12 kB/s still draws its own shape against it…
        let trickle: Vec<HostLoad> = (0..TREND_MAX_CELLS)
            .map(|i| HostLoad {
                rx_bps: if i % 2 == 1 { 12_288 } else { 0 },
                tx_bps: 0,
                ..load()
            })
            .collect();
        let text = strip_text(&plan_load_strip(&trickle, 100).unwrap());
        assert!(
            text.contains("↓▁▆▁▆▁▆▁▆▁▆▁▆  12k/s"),
            "a 12 kB/s link lost its shape against the floor: {text:?}"
        );
        // …while a few hundred bytes a second of keepalives cannot paint a lane that looks
        // saturated, whatever the window's own peak is.
        for peak in [0u64, 200, 1_000, 9_000, NET_SCALE_MIN - 1] {
            let dribble = HostLoad {
                rx_bps: peak,
                tx_bps: 0,
                ..load()
            };
            assert_eq!(
                net_scale(&vec![dribble; TREND_MAX_CELLS], TREND_MAX_CELLS),
                NET_SCALE_MIN,
                "a peak of {peak} B/s moved the scale off its floor"
            );
        }
        assert_eq!(
            net_scale(
                &[HostLoad {
                    rx_bps: NET_SCALE_MIN + 1,
                    tx_bps: 0,
                    ..load()
                }],
                1
            ),
            2 * NET_SCALE_MIN,
            "past the floor the scale is the peak's own octave"
        );

        // The quantization to a doubling is what holds a lane still: inside one octave the
        // glyphs do not re-level as the window scrolls. Two consecutive seconds of the same
        // link — the second having dropped the oldest reading and gained a new one — agree on
        // every second they share.
        let rates = [
            1_100_000u64,
            1_900_000,
            1_600_000,
            1_300_000,
            1_500_000,
            1_200_000,
            1_700_000,
            1_400_000,
            1_250_000,
            1_800_000,
            1_350_000,
            1_450_000,
            1_550_000,
        ];
        let sample = |rx: u64| HostLoad {
            rx_bps: rx,
            tx_bps: rx / 8,
            ..load()
        };
        let before: Vec<HostLoad> = rates[..12].iter().map(|&r| sample(r)).collect();
        let after: Vec<HostLoad> = rates[1..].iter().map(|&r| sample(r)).collect();
        let (before, after) = (
            lanes(&plan_load_strip(&before, 100).unwrap()).remove(2),
            lanes(&plan_load_strip(&after, 100).unwrap()).remove(2),
        );
        assert_eq!(before.chars().count(), 12);
        assert_eq!(
            before.chars().skip(1).collect::<String>(),
            after.chars().take(11).collect::<String>(),
            "the lane re-levelled as it scrolled inside one octave"
        );

        // The scale comes off the **drawn** window, so the lane explains itself from what is
        // on screen: at 177 columns the clone's 4 MiB/s head is still in view and the settled
        // traffic reads low against it; at 73 the head has scrolled off, the scale falls an
        // octave and the very same rate reads higher. The printed rate is the anchor either
        // way. 177 is an ordinary width that happens to give 32-cell lanes — wide enough to
        // keep the head in the drawn window — against 73 = `text + 4 × TREND_MIN_CELLS`, the
        // group-shed floor, where it has scrolled off. Both are one column up on what they
        // were: the values are fixed-width now, so the text is 49 rather than 48.
        let window = window();
        for (w, glyph) in [(177usize, '▃'), (73, '▅')] {
            let strip = plan_load_strip(&window, w).unwrap();
            let cells = lane_widths(&strip);
            let scale = net_scale(&window, cells[2]);
            // Each newest cell agrees
            // with the number beside it *at the scale the row drew with*.
            assert_eq!(
                lanes(&strip)[2].chars().last(),
                Some(TREND_LADDER[rate_level(load().rx_bps, scale)]),
                "the newest down cell disagrees with 1.2M/s at {w} columns"
            );
            assert_eq!(
                lanes(&strip)[3].chars().last(),
                Some(TREND_LADDER[rate_level(load().tx_bps, scale)]),
                "the newest up cell disagrees with 88k/s at {w} columns"
            );
            assert_eq!(
                lanes(&strip)[2].chars().last(),
                Some(glyph),
                "the drawn window's own peak did not set the scale at {w} columns"
            );
        }
    }

    #[test]
    fn the_history_is_cut_at_a_gap_and_never_fabricated() {
        // The client's own ring, through `list_view` — the surface that owns both the
        // freshness gate and the window it hands the planner.
        let now = Instant::now();
        let mut m = model();
        m.set_list_content_width(100);

        // A fresh client has exactly one sample (ADR-0080 §3 seeds it on attach): one lit cell
        // per lane, blanks behind it, and the row already its final width — the lane is
        // deliberately *not* sized to the history it has, or the row would reflow for the
        // first half minute of every session.
        m.set_host_load(load(), now);
        let first = view(&m, now).load.expect("one sample draws a strip");
        assert_eq!(strip_width(&first), 99);
        assert_eq!(lane_widths(&first), vec![13, 13, 12, 12]);
        assert_eq!(
            lanes(&first),
            vec![
                "            ▄".to_string(),
                "            ▅".to_string(),
                "           ▅".to_string(),
                "           ▁".to_string()
            ],
            "a one-sample client draws one cell and blanks"
        );

        // A hole longer than three heartbeats — a suspended laptop, a daemon restart, a
        // reattach — is **cut**, never bridged: nothing before it is drawn, and no slope is
        // fabricated across it. The pre-hole box was pegged, so a leaked cell would show.
        let mut m = model();
        m.set_list_content_width(100);
        for age in (12..=16).rev() {
            m.set_host_load(
                HostLoad {
                    cpu_pct: 90,
                    ..load()
                },
                now - Duration::from_secs(age),
            );
        }
        for age in (0..=2).rev() {
            m.set_host_load(load(), now - Duration::from_secs(age));
        }
        let cut = view(&m, now).load.expect("the post-hole samples draw");
        assert_eq!(
            lanes(&cut)[0],
            "          ▄▄▄",
            // Ten blanks and the three seconds since the hole — nothing older is drawn.
            "the walk drew across a ten-second hole"
        );
        assert!(
            !strip_text(&cut).contains('▇'),
            "a pre-hole reading survived the cut: {:?}",
            strip_text(&cut)
        );

        // The ring is bounded at `TREND_MAX_CELLS` and evicts oldest-first: one sample past its
        // depth drops the head, and the deepest lane a pane can ask for still draws only what
        // is retained. That pane is `text + 4 × TREND_MAX_CELLS` — 1073 cells, the width at
        // which four lanes reach the cap — so this is the ring's depth read off the drawn row.
        let mut m = model();
        let deepest = 49 + 4 * TREND_MAX_CELLS;
        m.set_list_content_width(deepest);
        let oldest = TREND_MAX_CELLS as u64;
        for age in (0..=oldest).rev() {
            m.set_host_load(
                HostLoad {
                    cpu_pct: if age == oldest { 100 } else { 30 },
                    ..load()
                },
                now - Duration::from_secs(age),
            );
        }
        assert_eq!(m.host_load_history().count(), TREND_MAX_CELLS);
        let full = view(&m, now).load.expect("a full ring draws");
        assert_eq!(strip_width(&full), deepest);
        assert_eq!(lane_widths(&full), vec![TREND_MAX_CELLS; 4]);
        assert_eq!(
            lanes(&full)[0],
            "▃".repeat(TREND_MAX_CELLS),
            "the sample past the ring's depth did not evict the oldest"
        );
    }

    #[test]
    fn the_strip_advances_on_the_render_clock_not_on_the_repaint() {
        // The board repaints on every badge flip — `top::event_repaint` returns `Repaint::Now`
        // for eleven lifecycle events — and the strip must not step with them: it is drawn
        // against the **held** render clock, like every other `now`-fed cell on the board. Five
        // seconds of history in a thirteen-cell lane, deliberately shorter than the lane, which
        // is the shape a stolen step visibly extends.
        let now = Instant::now();
        let mut m = model();
        m.set_list_content_width(100);
        for age in (1..=5u64).rev() {
            m.set_host_load(
                HostLoad {
                    cpu_pct: 30,
                    ..load()
                },
                now - Duration::from_secs(age),
            );
        }
        let before = view(&m, now).load.expect("five readings draw a strip");
        assert_eq!(
            lanes(&before)[0],
            "        ▃▃▃▃▃",
            "five seconds of history in a thirteen-cell lane"
        );

        // A reading lands 200 ms into the bucket and a badge flip repaints the board against the
        // *same* held instant. The repaint must redraw the identical strip.
        m.set_host_load(
            HostLoad {
                cpu_pct: 100,
                ..load()
            },
            now + Duration::from_millis(200),
        );
        let repaint = view(&m, now)
            .load
            .expect("the repaint still draws the strip");
        assert_eq!(
            lanes(&repaint),
            lanes(&before),
            "a mid-second repaint stepped the lanes"
        );
        assert_eq!(
            strip_width(&repaint),
            strip_width(&before),
            "a mid-second repaint resized the row"
        );
        assert_eq!(
            repaint, before,
            "a mid-second repaint drew a different strip"
        );

        // The boundary is inclusive: the heartbeat that rolls the clock *to* an arrival draws
        // it, so a reading is never held back a whole cadence by a sub-millisecond ordering.
        let rolled = view(&m, now + Duration::from_millis(200))
            .load
            .expect("the rolled clock draws");
        assert_eq!(
            lanes(&rolled)[0],
            "       ▃▃▃▃▃█",
            "a reading stamped exactly at the render instant was not drawn"
        );

        // …and a whole cadence on, the extra cell is there: the lane advances on the clock and
        // on nothing else. `Duration::from_secs(1)` is `shell::HEARTBEAT_CADENCE`, which is
        // private to that module — `STRIP_MAX_AGE`'s doc states the tie in prose.
        let stepped = view(&m, now + Duration::from_secs(1))
            .load
            .expect("the next heartbeat draws");
        assert_eq!(lanes(&stepped)[0], "       ▃▃▃▃▃█");
        assert_ne!(
            lanes(&stepped),
            lanes(&before),
            "the lane never advanced at all"
        );
    }

    #[test]
    fn the_strip_is_left_anchored_and_stretches_to_the_pane_at_every_width() {
        // The guard, in three parts.
        //
        // **1. Left-anchored at every width, on two hosts.** The drawn row starts on `C` —
        // never a dim space — whatever the pane and whatever the host. Swept, not sampled: the
        // budget's leftover cell appeared at one width in four, and the text the budget is
        // measured against is `46 + width(mem_total)` cells, so a host whose memory spells four
        // cells (`7.7G`) shifts the whole set by one against a three-cell one (`16G`). Both are
        // walked, out past the width that fills four lanes to the cap.
        for (mem_total, spelling) in [(16 * 1024 * 1024 * 1024, "16G"), (8_246_337_208, "7.7G")] {
            // The two hosts are only worth sweeping if their totals really do spell a
            // different number of cells — that width is what moves the leftover cell.
            assert_eq!(format_bytes(mem_total), spelling);
            let window: Vec<HostLoad> = deep_window()
                .into_iter()
                .map(|load| HostLoad { mem_total, ..load })
                .collect();
            for w in 1..=1200usize {
                let Some(strip) = plan_load_strip(&window, w) else {
                    continue;
                };
                let text = strip_text(&strip);
                assert!(
                    text.starts_with('C'),
                    "the strip opens on a pad at {w} on a {spelling} host: {text:?}"
                );
                assert!(
                    strip_width(&strip) <= w,
                    "the strip overran a {w}-column pane on a {spelling} host: {text:?}"
                );
            }
        }

        // **2. The lanes stretch.** 177 is an ordinary width that happens to give 32-cell
        // lanes, not a ceiling: at 200 the lanes are wider still, and they keep growing to
        // `TREND_MAX_CELLS` — the ring's depth, so the deepest lane is still one a reading can
        // fill — at `text + 4 × TREND_MAX_CELLS`.
        let window = deep_window();
        assert_eq!(
            lane_widths(&plan_load_strip(&window, 177).unwrap()),
            vec![32, 32, 32, 32]
        );
        assert_eq!(
            lane_widths(&plan_load_strip(&window, 200).unwrap()),
            vec![38, 38, 37, 37],
            "the lanes stopped growing below the cap"
        );
        let deepest = 49 + 4 * TREND_MAX_CELLS;
        let capped = plan_load_strip(&window, deepest).unwrap();
        assert_eq!(lane_widths(&capped), vec![TREND_MAX_CELLS; 4]);
        assert_eq!(strip_width(&capped), deepest);

        // **3. Past the cap the row is the capped row, ending short.** No lane grows further,
        // and the surplus is not spent on a pad of any kind: the drawn text at a wider pane is
        // *identical*, character for character, to the capped row's — which is the no-pad claim
        // stated as an equality — and it still opens on `C`.
        let wide = plan_load_strip(&window, 1100).unwrap();
        assert_eq!(
            lane_widths(&wide),
            vec![TREND_MAX_CELLS; 4],
            "a lane grew past the cap"
        );
        assert_eq!(
            strip_text(&wide),
            strip_text(&capped),
            "the surplus above the cap was drawn"
        );
        assert!(strip_text(&wide).starts_with('C'));

        // **4. The geometry holds still under the traffic.** A rate spells in anything from
        // one cell (`0`) to five (`9.9T`), and an unpadded value would shift the row sideways
        // and re-slice all four lanes every time a rate crossed an octave — so from silent to
        // gigabit the lanes, the leading label and the row's width do not move. The pad is a
        // minimum, never a clip: an absurd rate overruns it, and the shed loop shortens the
        // lanes rather than cutting the value.
        for rate in [0u64, 999, 458_752, 1_258_291, 2_147_483_648] {
            let window = vec![
                HostLoad {
                    rx_bps: rate,
                    tx_bps: rate,
                    ..load()
                };
                TREND_MAX_CELLS
            ];
            let strip = plan_load_strip(&window, 100).expect("a wide pane draws the full strip");
            let head = strip.spans.first().map(|s| s.text.as_str());
            assert_eq!(
                (lane_widths(&strip), head, strip_width(&strip)),
                (vec![13, 13, 12, 12], Some(LOAD_CPU_LABEL), 99),
                "the row moved at {rate} B/s"
            );
        }
        let absurd = vec![
            HostLoad {
                rx_bps: u64::MAX,
                tx_bps: u64::MAX,
                ..load()
            };
            TREND_MAX_CELLS
        ];
        let strip = plan_load_strip(&absurd, 100).expect("an absurd reading still draws");
        assert!(strip_width(&strip) <= 100 && strip_text(&strip).contains("16777216T/s"));
    }

    #[test]
    fn the_strip_draws_only_a_fresh_reading() {
        // Blank, never stale and never frozen: no sample yet, a reading past three cadences, or
        // a frozen board whose daemon went away (its pinned clock would make a second-old
        // reading look live forever) all resolve to `None`, the row the shell reserves anyway;
        // two heartbeats old still draws, so a dropped frame does not blank the strip. And
        // ADR-0080 §3's attach seed, stamped just past the render instant `drive_top` sampled
        // before it folded, draws at once — one lit cell behind blanks, as any one-sample
        // client draws — rather than sitting blank for a cadence.
        let now = Instant::now();
        let mut m = model();
        m.set_list_content_width(100);
        let drawn = |m: &DashboardModel| view(m, now).load.is_some();
        assert!(!drawn(&m), "no sample yet");
        for (age, fresh) in [(2, true), (4, false)] {
            m.set_host_load(load(), now - Duration::from_secs(age));
            assert_eq!(drawn(&m), fresh, "{age}s old");
        }
        m.set_host_load(load(), now);
        assert!(drawn(&m), "a fresh reading");
        m.mark_disconnected();
        assert!(!drawn(&m), "the frozen board carries no live-looking load");

        let mut m = model();
        m.set_list_content_width(100);
        m.set_host_load(load(), now + Duration::from_millis(5));
        let seed = view(&m, now).load.expect("the attach seed draws");
        assert_eq!(
            (strip_width(&seed), lane_widths(&seed)),
            (99, vec![13, 13, 12, 12])
        );
        assert_eq!(
            lanes(&seed),
            [
                "            ▄",
                "            ▅",
                "           ▅",
                "           ▁"
            ]
        );
    }

    /// The window the three documentation fences quote — thirteen seconds of a box pulling a
    /// large repo, settling at 34% cpu, 5.9G of 16G resident, 1.4M/s down and 620k/s up.
    /// Thirteen entries because thirteen is the widest lane at the fences' hundred cells; the
    /// net lanes draw the newest twelve of them.
    fn documented_window() -> Vec<HostLoad> {
        // cpu %, resident MiB, rx B/s, tx B/s — oldest → newest.
        [
            (15, 5850, 40_960, 8_192),
            (16, 5870, 61_440, 10_240),
            (18, 5890, 92_160, 12_288),
            (20, 5900, 122_880, 14_336),
            (26, 5920, 307_200, 18_432),
            (30, 5930, 604_160, 204_800),
            (33, 5950, 1_198_080, 471_040),
            (36, 5960, 1_402_880, 552_960),
            (34, 5980, 1_536_000, 604_160),
            (35, 5990, 1_599_078, 645_120),
            (33, 6010, 1_505_280, 583_680),
            (36, 6020, 1_290_240, 512_000),
            (34, 6039, 1_468_006, 634_880),
        ]
        .iter()
        .map(|&(cpu_pct, mem_mib, rx_bps, tx_bps)| HostLoad {
            cpu_pct,
            mem_used: mem_mib * 1024 * 1024,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps,
            tx_bps,
        })
        .collect()
    }

    #[test]
    fn the_documented_strip_line_is_one_the_layout_can_draw() {
        // The three documentation fences quote **one** strip line, and this is what keeps it
        // the renderer's own rather than a sketch that can drift from it: the fixture is
        // planned at the fences' hundred cells and the drawn line is looked up in each file.
        let strip = plan_load_strip(&documented_window(), 100).expect("the fences' pane");
        let line = strip_text(&strip);
        assert_eq!(
            line,
            "CPU ▂▂▂▂▃▃▃▄▃▃▃▄▃  34% · Mem ▄▄▄▄▄▄▄▄▄▄▄▄▄ 5.9G/16G · Net ↓▁▁▁▂▃▅▆▆▆▆▅▆ 1.4M/s ↑▁▁▁▁▂▃▃▃▃▃▃▃ 620k/s"
        );
        // One cell short of the frame it sits in, whose title row is a hundred cells: this
        // text leaves the pane an odd cell that four equal lanes cannot divide, and it is left
        // undrawn on the right rather than quoted into three markdown files as a trailing
        // space. The line starts at column 0, under the `a` of `afkd` on the title above it.
        assert_eq!(strip_width(&strip), 99);
        for (doc, text) in [
            (
                "README.md",
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md")),
            ),
            (
                "docs/getting-started.md",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../docs/getting-started.md"
                )),
            ),
            (
                "docs/cli.md",
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/cli.md")),
            ),
        ] {
            // Matched as a **whole line**, not a substring: the indent this change removed is a
            // leading space, and an un-indented golden is a substring of the indented line, so
            // a `contains` would be satisfied by the very defect the fences are here to pin.
            assert!(
                text.lines().any(|l| l == line),
                "{doc} does not quote the drawn strip line flush at column 0"
            );
        }
        // Nothing on the row is newer than Unicode 1.1: the site ships no webfont, so the
        // hero renders in whatever mono stack the visitor has.
        assert!(
            line.chars()
                .all(|c| c.is_ascii() || "·↓↑".contains(c) || TREND_LADDER.contains(&c)),
            "the documented line carries a glyph the visitor's font may not have: {line:?}"
        );
    }

    /// The `Queues` section's lane rows off a rendered view, each as
    /// `(lane name, the whole composed line)` — the line is the row now, so there is no second
    /// field to read.
    fn queue_cells(v: &ListView) -> Vec<(String, String)> {
        v.rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Queue { .. } => Some((row.name.clone(), row.service.clone())),
                _ => None,
            })
            .collect()
    }

    /// The section's own column-header line off a rendered view.
    #[track_caller]
    fn queue_header(v: &ListView) -> String {
        v.rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::QueuesHeader))
            .map(|r| r.service.clone())
            .expect("the section's header row")
    }

    /// The **display column** `needle` starts at inside a composed section line — the offsets
    /// every alignment assertion here is written in. `🧵`/`▮`/`▯`/`╎`/`∙` are multi-byte, so
    /// `str::find` returns a byte index and the prefix has to be measured, never counted.
    #[track_caller]
    fn cell_at(line: &str, needle: &str) -> usize {
        UnicodeWidthStr::width(
            &line[..line
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} in {line:?}"))],
        )
    }

    /// The display column `col` starts at, at the section's elastic widths `cols` — folded
    /// through `QUEUE_COLUMN_ORDER` the way `queue_compose` lays it, so an assertion cannot pin
    /// an origin the composer does not actually use.
    #[track_caller]
    fn queue_col_x(cols: QueueCols, col: QueueColumn) -> usize {
        let mut x = 0;
        for c in QUEUE_COLUMN_ORDER {
            if c == col {
                return x;
            }
            x += c.width(cols) + crate::shell::COLUMN_SPACING as usize;
        }
        panic!("{col:?} is not one of the section's columns");
    }

    /// What actually sits **under** `col`'s header on a composed section line: its display-cell
    /// slice `[x, x + width)`, **untrimmed** — so a cell standing one column right of its own
    /// origin keeps the leading pad that says so. The composed line is right-trimmed, so the
    /// last column's slice simply reads short.
    fn queue_cell(line: &str, cols: QueueCols, col: QueueColumn) -> String {
        use unicode_width::UnicodeWidthChar;
        let (x, w) = (queue_col_x(cols, col), col.width(cols));
        let mut out = String::new();
        let mut at = 0usize;
        for ch in line.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if at >= x && at + cw <= x + w {
                out.push(ch);
            }
            at += cw;
        }
        out
    }

    /// The **count** under `col`'s header: its column slice with the *trailing* pad taken off
    /// and nothing else — so a count that still stands one cell right of its own origin keeps
    /// a leading space and fails every equality below (the card's first fault).
    fn queue_number(line: &str, cols: QueueCols, col: QueueColumn) -> String {
        queue_cell(line, cols, col).trim_end().to_string()
    }

    /// The section's two elastic widths for `m`'s **own** board — the fold `list_view` does at
    /// its one call site, re-derived here so an assertion reads the very ladder the view was
    /// laid on rather than a hand-picked pair.
    fn cols_of(m: &DashboardModel) -> QueueCols {
        queue_cols(m.list_content_width(), widest_lane(m))
    }

    /// The widest lane name on `m`'s board, in display cells — the section's only content
    /// input.
    fn widest_lane(m: &DashboardModel) -> usize {
        m.queue_lanes()
            .iter()
            .map(|lane| UnicodeWidthStr::width(lane.lane))
            .max()
            .unwrap_or(0)
    }

    /// The queue fixture stamped at the section's **own content floor** — the width at which
    /// the widest lane name (`ops.gpu`) exactly fits past the floor's 47, the very number
    /// ADR-0025 quotes. Here the section has no slack at all, so `Usage` sits at
    /// `QUEUE_USAGE_MIN` and every golden below is the section's narrow-end picture
    /// (`the_stretch_is_purely_additive_below_its_floor` pins that it is the pre-stretch one,
    /// modulo the counts' retired leading pad). An **unstamped** model reads 0 and floors the
    /// name column at `QUEUE_NAME_COL_MIN`, which
    /// `an_unstamped_model_still_composes_a_whole_line` pins.
    fn stamped_queue_board() -> DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        m.set_list_content_width(
            QUEUE_LANE_PREFIX_W + UnicodeWidthStr::width("ops.gpu") + queue_floor_cols(),
        );
        m
    }

    /// The same fixture on a **wide** terminal, where the stretch has slack to spend: `Usage`
    /// takes every cell past the name column's content fit and the floor's 47, so the section
    /// reaches column 110.
    fn stretched_queue_board() -> DashboardModel {
        stretched_at(110)
    }

    /// The queue fixture stamped at content width `w`.
    fn stretched_at(w: usize) -> DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        m.set_list_content_width(w);
        m
    }

    #[test]
    fn the_documented_lane_lines_are_ones_the_layout_can_draw() {
        // The three lanes between them cover what breaks a sample: a one-digit capacity with one
        // waiter, a lane of capacity 1 with nine stacked behind it, and a 32-wide lane whose bar
        // the floor's field has to cut — so both marks are documented.
        let cols = queue_cols(
            QUEUE_LANE_PREFIX_W + UnicodeWidthStr::width("ops.gpu") + queue_floor_cols(),
            UnicodeWidthStr::width("ops.gpu"),
        );
        assert_eq!(
            cols,
            QueueCols {
                name: 10,
                usage: QUEUE_USAGE_MIN
            }
        );
        let line = |lane: &str, capacity: Option<u32>, held: usize, waiting: usize| {
            queue_lane_line(cols, lane, capacity, held, waiting).0
        };
        let header = queue_header_line(cols);
        let gpu = line("ops.gpu", Some(3), 2, 1);
        // The over-held lane: capacity 1, two runs holding it, five stacked behind — the
        // bar past its own capacity, so neither manual's mock can drift back to a clamped one.
        let cpu = line("ops.cpu", Some(1), 2, 5);
        let io = line("ops.io", Some(1), 1, 9);
        let bulk = line("bulk", Some(32), 0, 0);
        let configuration = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/configuration.md"
        ));
        let llms = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../llms.txt"));
        // Both manuals quote the same section, fenced, so both answer for every row of it.
        for want in [&header, &gpu, &cpu, &io, &bulk] {
            assert!(
                configuration.contains(want.as_str()),
                "docs/configuration.md quotes a section the layout does not draw: {want:?}"
            );
            assert!(
                llms.contains(want.as_str()),
                "llms.txt quotes a section the layout does not draw: {want:?}"
            );
        }
    }

    #[test]
    fn a_lane_row_reads_its_bar_its_capacity_and_who_holds_it() {
        let m = stamped_queue_board();
        let v = view(&m, m.started);
        assert_eq!(
            queue_header(&v),
            "Queue        Usage              Capacity   Held   Waiting"
        );
        let lines: Vec<String> = queue_cells(&v).into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            [
                "🧵 ops.gpu   ▮▮▯ ╎ ∙            3          2      1",
                "🧵 ops.io    ▯                  1          0      0",
                "🧵 wide      ▯▯▯▯▯ +7           12         0      0",
            ]
        );

        // The separator is a blank line, not a row about anything: it names nothing, spells
        // nothing in any column, and — because the `Service` column is content-fit over the
        // rendered rows — measures 0 there, so the column never reflows for it.
        let m = stamped_queue_board();
        let v = view(&m, m.started);
        let spacer = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Spacer))
            .expect("the separator row");
        assert_eq!(spacer.service, "");
        assert_eq!(spacer.name, "");
        assert_eq!(spacer.name_range, 0..0);
        for cell in [&spacer.trigger, &spacer.liveness, &spacer.next] {
            assert!(cell.is_empty(), "the separator fills no cell: {cell:?}");
        }
        assert!(!spacer.liveness_stale && !spacer.next_far, "nothing dims");
        assert_eq!(
            crate::shell::service_cell_content_width(spacer),
            0,
            "the Service column never widens for the separator"
        );
        // It sits immediately above the header, and is the only one on the board.
        let header = v
            .rows
            .iter()
            .position(|r| matches!(r.kind, RowKind::QueuesHeader))
            .expect("the header row");
        assert!(matches!(v.rows[header - 1].kind, RowKind::Spacer));
        assert_eq!(
            v.rows
                .iter()
                .filter(|r| matches!(r.kind, RowKind::Spacer))
                .count(),
            1
        );

        // The section's title is now its **column header** — five Title-case labels at
        // column 0, no `🧵`, no chevron, and the bare word `Queues` gone from the screen
        // entirely. It still names no row: no identity, no name region, no other cell.
        let m = stamped_queue_board();
        let v = view(&m, m.started);
        let header = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::QueuesHeader))
            .expect("the header row");
        for col in QUEUE_COLUMN_ORDER {
            assert!(
                header.service.contains(col.label()),
                "the header row drops {:?}: {:?}",
                col.label(),
                header.service
            );
        }
        assert!(
            !header.service.contains("Queues"),
            "the retired section word survives: {:?}",
            header.service
        );
        assert!(!header.service.contains(QUEUE_LANE_GLYPH));
        assert!(
            !header.service.contains(TREE_CHEVRON_COLLAPSED)
                && !header.service.contains(TREE_CHEVRON_EXPANDED)
        );
        assert_eq!(header.name, "");
        assert_eq!(header.name_range, 0..0);
        for cell in [&header.trigger, &header.liveness, &header.next] {
            assert!(cell.is_empty(), "the header fills no other cell: {cell:?}");
        }
        // And no row of the whole rendered board spells it either.
        for row in &v.rows {
            assert!(
                !row.service.contains("Queues"),
                "a row still spells the section word: {:?}",
                row.service
            );
        }
    }

    #[test]
    fn every_lane_cell_starts_under_its_header_in_both_views() {
        // The section is one table, so every lane's cell sits under the header label above
        // it — asserted by slicing each line at the origins `QUEUE_COLUMN_ORDER` folds, not
        // against a hand-written expectation — and the whole section is **byte-identical**
        // across the `v` toggle, which is only true because the section is folded over the
        // section's own lanes (view-blind) *and* the lane rows spend no view-keyed lead. Run at
        // the section's own floor and at a width with slack to spend, so the alignment is
        // pinned in both regimes of `queue_cols`.
        for build in [stamped_queue_board, stretched_queue_board] {
            every_lane_cell_starts_under_its_header(build());
        }

        // The lead is gone: the section is its own table, so nothing about it is keyed to the
        // list's view-dependent top-level indent. Both kinds start at column 0 in either view,
        // and a lane's name sits exactly `QUEUE_LANE_PREFIX_W` cells in — no connector, no
        // chevron, no icon. Kept (inverted) from the test that used to pin a lane name to a
        // top-level *service* name's origin, because it is what stops a view-keyed lead from
        // creeping back in.
        let mut m = stamped_queue_board();
        for view_name in ["grouped", "flat"] {
            let v = view(&m, m.started);
            let mut rows = 0;
            for row in &v.rows {
                match row.kind {
                    RowKind::QueuesHeader => {
                        rows += 1;
                        assert!(
                            row.service.starts_with(QueueColumn::Queue.label()),
                            "{view_name}: the header row is indented: {:?}",
                            row.service
                        );
                        assert!(
                            !row.service.contains(QUEUE_LANE_GLYPH)
                                && !row.service.contains(TREE_CHEVRON_COLLAPSED)
                                && !row.service.contains(TREE_CHEVRON_EXPANDED),
                            "{view_name}: the header row wears a row glyph: {:?}",
                            row.service
                        );
                    }
                    RowKind::Queue { .. } => {
                        rows += 1;
                        assert!(
                            row.service.starts_with(QUEUE_LANE_GLYPH),
                            "{view_name}: a lane row is indented: {:?}",
                            row.service
                        );
                        assert_eq!(
                            UnicodeWidthStr::width(&row.service[..row.name_range.start]),
                            QUEUE_LANE_PREFIX_W,
                            "{view_name}: the lane name sits off the prefix: {:?}",
                            row.service
                        );
                    }
                    _ => {}
                }
            }
            assert_eq!(rows, 4, "{view_name}: the header row and three lanes");
            m.apply_intent(crate::model::UiIntent::ViewToggle);
        }

        // The card's fix at the pure layer, over the five capacities that used to disagree: a
        // lane of capacity 1, a lane filling the cells this field's floor pays for, a 32-wide lane
        // whose bar the floor has to cut and mark, a lane of
        // capacity **zero**, and a lane of unknown capacity. Every one of them puts its `Usage`,
        // `Capacity`, `Held` and `Waiting` cells at the same column, so widening one lane
        // cannot move another lane's.
        //
        // Each capacity is swept across the **pip field's** every regime too — nobody waiting, one
        // waiter, its floor's own four, one past that, and far past it — because a run queuing or
        // being admitted must move no column beside it, and the pips now share the `Usage`
        // field with the bar, so the sweep proves it over the merged field.
        let cols = QueueCols {
            name: 12,
            usage: QUEUE_USAGE_MIN,
        };
        for (capacity, held) in [
            (Some(1), 0),
            (Some(8), 8),
            (Some(32), 3),
            (Some(0), 0),
            (None, 0),
        ] {
            for waiting in [0, 1, QUEUE_WAIT_MAX, QUEUE_WAIT_MAX + 1, 9] {
                let (line, name, _) = queue_lane_line(cols, "ops.gpu", capacity, held, waiting);
                assert_eq!(&line[name], "ops.gpu", "{line:?}");
                // Slicing at the column origins the order folds yields each cell's own value —
                // which *is* the claim that every cell stands at the same column on every lane,
                // whatever the capacities and however many wait.
                assert_eq!(
                    queue_cell(&line, cols, QueueColumn::Queue).trim_end(),
                    format!("{QUEUE_LANE_GLYPH} ops.gpu")
                );
                let number = match capacity {
                    Some(n) => n.to_string(),
                    None => "?".to_string(),
                };
                for (col, want) in [
                    (QueueColumn::Capacity, number),
                    (QueueColumn::Held, held.to_string()),
                    (QueueColumn::Waiting, waiting.to_string()),
                ] {
                    assert_eq!(
                        queue_number(&line, cols, col),
                        want,
                        "{col:?} moved on {line:?}"
                    );
                    // The column's **first** cell carries the value, so a
                    // one-digit count and the two-digit `Some(32)` case start alike. The
                    // retired field right-aligned into two cells and indented every one-digit
                    // count by one.
                    assert!(
                        !queue_cell(&line, cols, col).starts_with(' '),
                        "{col:?} is indented inside its own column: {line:?}"
                    );
                }
                assert!(
                    UnicodeWidthStr::width(line.as_str()) <= cols.name + queue_floor_cols(),
                    "the line outgrew its own table: {line:?}"
                );
            }
        }
        // A count of three or more digits is the one deliberate exception: it widens its **own**
        // row's tail and nothing before it, because folding the section's widest count back in
        // would reintroduce the very float this removes.
        let (long, _, _) = queue_lane_line(cols, "ops.gpu", Some(4), 1, 128);
        assert_eq!(
            cell_at(&long, "128"),
            queue_col_x(cols, QueueColumn::Waiting),
            "{long:?}"
        );
        // …and the column before it still starts on its own origin — read through the column
        // slice, not a `find`, because a run's own `+N` can spell that digit too.
        assert_eq!(
            queue_number(&long, cols, QueueColumn::Capacity),
            "4",
            "the wide count moved the column before it: {long:?}"
        );
    }

    #[track_caller]
    fn every_lane_cell_starts_under_its_header(mut m: DashboardModel) {
        let cols = cols_of(&m);
        let mut first: Option<(String, Vec<String>)> = None;
        for view_name in ["grouped", "flat"] {
            let v = view(&m, m.started);
            let header = queue_header(&v);
            // Every header label starts at its own column's origin.
            for col in QUEUE_COLUMN_ORDER {
                assert_eq!(
                    cell_at(&header, col.label()),
                    queue_col_x(cols, col),
                    "{view_name}: {:?} sits off its column in {header:?}",
                    col.label()
                );
            }
            let lanes = queue_cells(&v);
            assert_eq!(lanes.len(), 3, "{view_name}: the fixture's three lanes");
            // The lanes' own numbers, read off the model rather than hand-written, so the
            // assertion is "each cell holds this lane's value at this column", not a literal.
            let data: Vec<(String, Option<u32>, usize, usize)> = m
                .queue_lanes()
                .iter()
                .map(|l| (l.lane.to_string(), l.capacity, l.held, l.waiting))
                .collect();
            for (lane, capacity, held, waiting) in &data {
                let (_, line) = lanes
                    .iter()
                    .find(|(name, _)| name == lane)
                    .unwrap_or_else(|| panic!("{view_name}: no row for {lane}"));
                assert_eq!(
                    queue_cell(line, cols, QueueColumn::Queue).trim_end(),
                    format!("{QUEUE_LANE_GLYPH} {lane}"),
                    "{view_name}: the identity cell is the whole `Queue` column"
                );
                // Each count **begins** at its own column's first cell — the digit itself
                // is what stands under the header's first letter, with no leading pad in front
                // of it.
                let number = match capacity {
                    Some(n) => n.to_string(),
                    None => "?".to_string(),
                };
                for (col, want) in [
                    (QueueColumn::Capacity, number),
                    (QueueColumn::Held, held.to_string()),
                    (QueueColumn::Waiting, waiting.to_string()),
                ] {
                    assert_eq!(
                        queue_number(line, cols, col),
                        want,
                        "{view_name}: {lane}'s {col:?} count: {line:?}"
                    );
                }
            }
            let painted = (
                header,
                lanes.into_iter().map(|(_, line)| line).collect::<Vec<_>>(),
            );
            match &first {
                None => first = Some(painted),
                Some(before) => assert_eq!(
                    before, &painted,
                    "the section is not byte-identical across the `v` toggle"
                ),
            }
            m.apply_intent(crate::model::UiIntent::ViewToggle);
        }
    }

    #[test]
    fn the_sections_columns_cost_the_forty_seven_the_docs_quote() {
        // The section's own geometry, pinned where the docs and the width fold both read it: a
        // lane needs `name column + 47` cells for its row to paint whole. Folded from the
        // column order rather than typed, so a sixth column moves this number instead of
        // leaving it stale — and every column, at the name column's own floor, still holds its
        // header label.
        assert_eq!(QUEUE_COLUMN_ORDER.len(), 5);
        assert_eq!(queue_floor_cols(), 47);
        assert_eq!(
            QUEUE_COLUMN_ORDER.map(QueueColumn::label),
            ["Queue", "Usage", "Capacity", "Held", "Waiting"]
        );
        let floor = QueueCols {
            name: QUEUE_NAME_COL_MIN,
            usage: QUEUE_USAGE_MIN,
        };
        for col in QUEUE_COLUMN_ORDER {
            assert!(
                col.width(floor) >= UnicodeWidthStr::width(col.label()),
                "{col:?} is too narrow for its own header"
            );
        }
        // The floor is the label plus one cell of breathing room, the list's own rule.
        assert_eq!(
            QUEUE_NAME_COL_MIN,
            UnicodeWidthStr::width(QueueColumn::Queue.label()) + 1
        );
    }

    /// The widths the stretch is swept over, the first three folded from the section's own
    /// floor rather than picked: `QUEUE_NAME_COL_MIN + queue_floor_cols()` (**53**, the absolute
    /// floor, where the name column sits at its minimum and the two arms of the `max` swap),
    /// `QUEUE_LANE_PREFIX_W + width("ops.gpu") + queue_floor_cols()` (**57**, the fixture's own
    /// content floor) and one column above it (**58**); then a stock terminal, the shell
    /// fixtures' 110, and two wide ones — 200 and a 400-column ultrawide, where the slack is
    /// larger than the whole rest of the table. They stay literals so the sweep reads as a
    /// ladder; the folds above are the recipe the next floor move follows.
    const STRETCH_WIDTHS: [usize; 7] = [53, 57, 58, 80, 110, 200, 400];

    /// The queue fixture stamped at content width `w`, with its `ops.io` lane renamed to
    /// `lane` — how the adversarial lane names (long, wide-CJK, one cell) are put through the
    /// whole fold → view → row path rather than only through the composer.
    fn queue_board_named(w: usize, lane: &str) -> DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.io") {
            card.queue = lane.to_string();
        }
        m.set_list_content_width(w);
        m
    }

    /// The lane names the section has to lay whatever its width: the fixture's own
    /// package-qualified and short ones, a name far longer than any column, a **wide-CJK** one
    /// whose every char is two cells, and a single-cell one.
    const ADVERSARIAL_LANES: [&str; 4] = [
        "ops.io",
        "ops.an-extremely-long-lane-name-indeed-yes",
        "ops.監視サービス夜間",
        "q",
    ];

    #[test]
    fn the_section_fills_the_content_width_it_is_given() {
        // Past its floor the section spends the width it is given — the five columns and
        // their four gutters sum to `content_w` exactly, so the header line *is* that width and
        // the last column (`Waiting`) opens 7 cells from the right edge instead of the section
        // stopping wherever the longest lane name happened to end. Swept over every adversarial
        // lane name, because the sink is `Usage` now: the name column moves with the board, and
        // the sum has to come out the same anyway.
        for w in STRETCH_WIDTHS {
            for lane in ADVERSARIAL_LANES {
                let m = queue_board_named(w, lane);
                let cols = cols_of(&m);
                let header = queue_header_line(cols);
                let v = view(&m, m.started);
                assert_eq!(
                    queue_header(&v),
                    header,
                    "{w} cols/{lane}: the view laid the header on another ladder"
                );
                assert_eq!(
                    UnicodeWidthStr::width(header.as_str()),
                    w,
                    "{w} cols/{lane}: the section stops short of the screen: {header:?}"
                );
                // Read off `QUEUE_COLUMN_ORDER` rather than as a literal, so a sixth column
                // moves this with the rest of the table.
                assert_eq!(
                    queue_col_x(cols, QueueColumn::Waiting),
                    w - QueueColumn::Waiting.width(cols),
                    "{w} cols/{lane}: the last column does not end on the right edge"
                );
                assert_eq!(
                    cell_at(&header, QueueColumn::Waiting.label()),
                    w - 7,
                    "{w} cols/{lane}: the header's last label is off its column: {header:?}"
                );
                let lanes = queue_cells(&v);
                assert_eq!(lanes.len(), 3, "{w} cols/{lane}: the fixture's three lanes");
                for (name, line) in &lanes {
                    assert!(
                        UnicodeWidthStr::width(line.as_str()) <= w,
                        "{w} cols/{name}: the line outgrew the screen: {line:?}"
                    );
                    let waiting = m
                        .queue_lanes()
                        .iter()
                        .find(|l| l.lane == name)
                        .map(|l| l.waiting)
                        .expect("the lane");
                    assert_eq!(
                        queue_number(line, cols, QueueColumn::Waiting),
                        waiting.to_string(),
                        "{w} cols/{name}: the count is off the right edge: {line:?}"
                    );
                }
            }
        }
        // One column below the floor the section still overruns its width, exactly as it did
        // before the stretch: the floor is a floor, not a second regime — the name column
        // squeezes to its own minimum and `Usage` stops at its.
        let cols = queue_cols(52, UnicodeWidthStr::width("ops.gpu"));
        assert_eq!(
            cols,
            QueueCols {
                name: QUEUE_NAME_COL_MIN,
                usage: QUEUE_USAGE_MIN
            }
        );
        let narrow = queue_header_line(cols);
        assert!(
            UnicodeWidthStr::width(narrow.as_str()) > 52,
            "the floor stopped being a floor: {narrow:?}"
        );
    }

    #[test]
    fn the_section_fills_a_fixed_screen_through_a_lane_handover() {
        // The stretch over time rather than over widths: one fixed screen, and a one-wide lane
        // whose slot is taken, waited on, released and granted again. The section folds what
        // the lanes hold into every frame, so each frame has to come out at the screen's width
        // whatever the counts read — a section that went back to fitting its own content would
        // draw a short line into a full-width band and nothing else on the screen would notice.
        const FIXED_SCREEN: usize = 97;
        let mut m = stretched_at(FIXED_SCREEN);
        // A second member for the one-wide `ops.io` lane, so its slot has someone to hand to.
        let mut backfill = CardModel::seed("shipping.io-backfill", "Every 5m", false);
        backfill.group = "shipping".to_string();
        backfill.queue = "ops.io".to_string();
        backfill.queue_capacity = Some(1);
        m.cards.push(backfill);
        let run = Duration::from_secs(42);
        let reel = [
            ServiceEvent::RunStarted {
                service: "shipping.io-sync".to_string(),
            },
            ServiceEvent::Queued {
                service: "shipping.io-backfill".to_string(),
                queue: "ops.io".to_string(),
            },
            // The handover gap: the slot is free and one member is still waiting at the door.
            ServiceEvent::RunOk {
                service: "shipping.io-sync".to_string(),
                elapsed: run,
            },
            ServiceEvent::RunStarted {
                service: "shipping.io-backfill".to_string(),
            },
            ServiceEvent::RunOk {
                service: "shipping.io-backfill".to_string(),
                elapsed: run,
            },
        ];
        let mut held_waiting = Vec::new();
        let mut frame = |m: &DashboardModel, step: &str| {
            let cols = cols_of(m);
            let v = view(m, m.started);
            let header = queue_header(&v);
            assert_eq!(
                header,
                queue_header_line(cols),
                "{step}: the view laid the header on another ladder"
            );
            assert_eq!(
                UnicodeWidthStr::width(header.as_str()),
                FIXED_SCREEN,
                "{step}: the section stops short of the screen: {header:?}"
            );
            assert_eq!(
                cell_at(&header, QueueColumn::Waiting.label()),
                FIXED_SCREEN - 7,
                "{step}: the header's last label is off its column: {header:?}"
            );
            let lanes = queue_cells(&v);
            assert_eq!(lanes.len(), 3, "{step}: the fixture's three lanes");
            for (name, line) in &lanes {
                assert!(
                    UnicodeWidthStr::width(line.as_str()) <= FIXED_SCREEN,
                    "{step}: {name}'s line outgrew the screen: {line:?}"
                );
            }
            let io = m
                .queue_lanes()
                .iter()
                .find(|l| l.lane == "ops.io")
                .map(|l| (l.held, l.waiting))
                .expect("the ops.io lane");
            let (_, line) = lanes
                .iter()
                .find(|(name, _)| name == "ops.io")
                .expect("an ops.io row");
            for (col, want) in [(QueueColumn::Held, io.0), (QueueColumn::Waiting, io.1)] {
                assert_eq!(
                    queue_number(line, cols, col),
                    want.to_string(),
                    "{step}: ops.io's {col:?} count: {line:?}"
                );
            }
            held_waiting.push(io);
        };
        frame(&m, "the base board");
        for event in reel {
            let step = format!("after {event:?}");
            m.apply(event, m.started);
            frame(&m, &step);
        }
        // The reel really moved what the lane holds, so the width held across every count
        // rather than over one frame drawn six times.
        assert_eq!(
            held_waiting,
            [(0, 0), (1, 0), (1, 1), (0, 1), (1, 0), (0, 0)]
        );
    }

    #[test]
    fn the_stretch_lands_only_on_the_usage_column() {
        // `Usage` is the sole sink. Every other column keeps its named width at every
        // width the section is given — `Queue` exactly the content fit over the board's own
        // lane names, and the three counted ones exactly their own labels — the gutters stay
        // `COLUMN_SPACING`, and on a real line every count opens at its column's first cell
        // whatever the slack.
        let spacing = crate::shell::COLUMN_SPACING as usize;
        let widest = UnicodeWidthStr::width("ops.gpu");
        for w in STRETCH_WIDTHS {
            let m = stretched_at(w);
            assert_eq!(widest_lane(&m), widest, "the fixture's widest lane");
            let cols = cols_of(&m);
            // The name column is the content fit, re-derived here rather than read back: the
            // prefix plus the widest lane name, capped by what the floor leaves of the width.
            assert_eq!(
                cols.name,
                (QUEUE_LANE_PREFIX_W + widest).min(w - queue_floor_cols()),
                "{w} cols: the name column is not the content fit"
            );
            assert_eq!(QueueColumn::Queue.width(cols), cols.name);
            assert_eq!(QueueColumn::Usage.width(cols), cols.usage);
            for (col, want) in [
                (QueueColumn::Capacity, 8),
                (QueueColumn::Held, 4),
                (QueueColumn::Waiting, 7),
            ] {
                assert_eq!(col.width(cols), want, "{w} cols: {col:?} took slack");
                assert_eq!(
                    col.width(cols),
                    UnicodeWidthStr::width(col.label()),
                    "{w} cols: {col:?} stopped being its own label"
                );
            }
            // The ladder itself: each origin is the one before it plus that column's width plus
            // one gutter, so no gutter widened either.
            let mut x = 0;
            for col in QUEUE_COLUMN_ORDER {
                assert_eq!(
                    queue_col_x(cols, col),
                    x,
                    "{w} cols: {col:?} is off the ladder"
                );
                x += col.width(cols) + spacing;
            }
            // …and on a real line every count begins at its own column's first cell — the
            // retired two-cell field would leave a one-digit one a column right of it.
            let (line, _, _) = queue_lane_line(cols, "ops.gpu", Some(3), 2, 1);
            for (col, want) in [
                (QueueColumn::Capacity, "3"),
                (QueueColumn::Held, "2"),
                (QueueColumn::Waiting, "1"),
            ] {
                assert_eq!(
                    queue_number(&line, cols, col),
                    want,
                    "{w} cols: {col:?} is not flush at its column: {line:?}"
                );
            }
        }
        // The slack lands on `Usage` **cell for cell**: a wider terminal buys that field
        // exactly what it added and nothing else — the name column, being a content fit, has
        // stopped growing by 59.
        for pair in STRETCH_WIDTHS.windows(2) {
            let (narrow, wide) = (pair[0], pair[1]);
            let (a, b) = (queue_cols(narrow, widest), queue_cols(wide, widest));
            assert_eq!(
                b.usage + b.name - (a.usage + a.name),
                wide - narrow,
                "{narrow} → {wide} cols: the slack went somewhere else"
            );
            if narrow >= QUEUE_LANE_PREFIX_W + widest + queue_floor_cols() {
                assert_eq!(
                    a.name, b.name,
                    "{narrow} → {wide} cols: the name column kept growing past its content"
                );
                assert_eq!(
                    b.usage - a.usage,
                    wide - narrow,
                    "{narrow} → {wide} cols: `Usage` did not take the slack"
                );
            }
        }

        // The number column is headed `Capacity`, eight cells, three fewer than its old label
        // took, and the layout rule did not move: at the section's floor the three freed cells
        // come off the section, so `Held` and `Waiting` open three cells further left; past it the
        // `Usage` sink takes them, so the bar is three cells wider and `Held` stays put. Pinned
        // as absolute origins over the fixture's widest lane, so the old widths fail each one.
        let lane = UnicodeWidthStr::width("ops.gpu");
        let floor = queue_cols(QUEUE_LANE_PREFIX_W + lane + queue_floor_cols(), lane);
        assert_eq!(
            floor,
            QueueCols {
                name: 10,
                usage: 16
            }
        );
        let header = queue_header_line(floor);
        for (col, x) in [
            (QueueColumn::Usage, 13),
            (QueueColumn::Capacity, 32),
            (QueueColumn::Held, 43),
            (QueueColumn::Waiting, 50),
        ] {
            assert_eq!(queue_col_x(floor, col), x, "{col:?} at the floor");
            assert_eq!(
                cell_at(&header, col.label()),
                x,
                "{col:?} label at the floor"
            );
        }

        let wide = queue_cols(100, lane);
        assert_eq!(
            wide,
            QueueCols {
                name: 10,
                usage: 59
            }
        );
        let header = queue_header_line(wide);
        for (col, x) in [
            (QueueColumn::Usage, 13),
            (QueueColumn::Capacity, 75),
            (QueueColumn::Held, 86),
            (QueueColumn::Waiting, 93),
        ] {
            assert_eq!(queue_col_x(wide, col), x, "{col:?} at 100 cols");
            assert_eq!(
                cell_at(&header, col.label()),
                x,
                "{col:?} label at 100 cols"
            );
        }
        assert_eq!(
            header,
            format!(
                "Queue{}Usage{}Capacity   Held   Waiting",
                " ".repeat(8),
                " ".repeat(57)
            )
        );
    }

    #[test]
    fn a_lane_moves_only_the_bar_and_a_service_moves_nothing() {
        // A lane name reaches the section's **first** column and nothing else. At 200
        // columns, four boards that differ in every way the section could plausibly read — a
        // lane renamed far past every other lane name, a lane dropped, a lane added, and a
        // service renamed past every lane name — leave the three counts' **origins** and their
        // **cells** exactly where the base board put them; only the `Usage` field's x may
        // slide, and the service-renamed board moves nothing at all.
        let w = 200;
        let lines = |m: &DashboardModel| -> (String, Vec<(String, String)>) {
            let v = view(m, m.started);
            (queue_header(&v), queue_cells(&v))
        };
        let counted = [
            QueueColumn::Capacity,
            QueueColumn::Held,
            QueueColumn::Waiting,
        ];
        let base = stretched_at(w);
        let base_cols = cols_of(&base);
        let (header, want) = lines(&base);

        let renamed_lane = queue_board_named(w, "ops.a-lane-name-fully-forty-two-cells-wide");
        let mut dropped = stretched_at(w);
        dropped.cards.retain(|c| c.queue != "ops.io");
        let mut added = stretched_at(w);
        let mut extra = CardModel::seed("ops.new-hand", "Every 5m", false);
        extra.group = "ops".to_string();
        extra.queue = "ops.an-added-lane".to_string();
        extra.queue_capacity = Some(4);
        added.cards.push(extra);
        let mut renamed_service = stretched_at(w);
        for card in renamed_service
            .cards
            .iter_mut()
            .filter(|c| c.name == "lonely")
        {
            card.name = "a-service-name-far-longer-than-every-lane-name-on-this-board".to_string();
        }

        // The two boards whose widest lane name really did change: their `Usage` field **must**
        // have slid, or every assertion below would hold on a build where nothing was elastic.
        for (what, m) in [("a lane renamed", &renamed_lane), ("a lane added", &added)] {
            assert_ne!(
                queue_col_x(cols_of(m), QueueColumn::Usage),
                queue_col_x(base_cols, QueueColumn::Usage),
                "{what} left the bar where it was — the name column stopped reading its lanes"
            );
        }

        for (what, m) in [
            ("a lane renamed", renamed_lane),
            ("a lane dropped", dropped),
            ("a lane added", added),
        ] {
            let cols = cols_of(&m);
            let (_, got) = lines(&m);
            for col in counted {
                assert_eq!(
                    queue_col_x(cols, col),
                    queue_col_x(base_cols, col),
                    "{what} moved {col:?}'s origin"
                );
            }
            for (name, line) in &want {
                let Some((_, after)) = got.iter().find(|(n, _)| n == name) else {
                    continue; // the dropped lane has no row to compare
                };
                for col in counted {
                    assert_eq!(
                        queue_number(after, cols, col),
                        queue_number(line, base_cols, col),
                        "{what} moved {name}'s {col:?} cell: {after:?}"
                    );
                }
            }
        }

        // A **service** is the absolute half: it reaches no column of the section at all, so
        // the header and every lane line are byte-identical.
        let (got_header, got) = lines(&renamed_service);
        assert_eq!(
            got_header, header,
            "a service renamed moved the section's header"
        );
        assert_eq!(got, want, "a service renamed moved a lane's line");
    }

    #[test]
    fn the_stretch_is_purely_additive_below_its_floor() {
        // The stretch only ever *adds* cells, and it adds them to `Usage` alone. The name
        // column **is** the 2026-09-06 content fit again — equal to it at every width, not
        // merely no smaller — while `Usage` never drops below its own floor and sits exactly on
        // it at and below the board's own content floor. There the composed header and every
        // composed lane line are byte-identical to the pre-stretch ones, elisions included, so
        // the narrow end of the section is the same picture it always was — asserted as a
        // property rather than at one width.
        //
        // The rule, spelled out here rather than called, so the assertion is a re-derivation
        // and not a tautology: the widest lane name plus the lane prefix, clamped into
        // `[QUEUE_NAME_COL_MIN, content_w − 47]`.
        let content_fit_name_col = |m: &DashboardModel, w: usize| -> usize {
            let widest = m
                .queue_lanes()
                .iter()
                .map(|lane| UnicodeWidthStr::width(lane.lane))
                .max()
                .unwrap_or(0);
            let cap = w.saturating_sub(queue_floor_cols());
            (QUEUE_LANE_PREFIX_W + widest).clamp(QUEUE_NAME_COL_MIN, cap.max(QUEUE_NAME_COL_MIN))
        };
        for lane in ADVERSARIAL_LANES {
            let m = queue_board_named(0, lane);
            let widest = m
                .queue_lanes()
                .iter()
                .map(|l| UnicodeWidthStr::width(l.lane))
                .max()
                .expect("the fixture's lanes");
            let floor = QUEUE_LANE_PREFIX_W + widest + queue_floor_cols();
            for w in 0..=400 {
                let before = content_fit_name_col(&m, w);
                let cols = queue_cols(w, widest);
                assert_eq!(
                    cols.name, before,
                    "{lane} at {w} cols: the name column stopped being the content fit"
                );
                assert!(
                    cols.usage >= QUEUE_USAGE_MIN,
                    "{lane} at {w} cols: `Usage` fell through its floor ({})",
                    cols.usage
                );
                if w > floor {
                    // Past the board's own floor every cell of the stretch is the sink's.
                    assert_eq!(
                        cols.usage,
                        QUEUE_USAGE_MIN + (w - floor),
                        "{lane} at {w} cols: `Usage` did not take the whole stretch"
                    );
                    continue;
                }
                assert_eq!(
                    cols.usage, QUEUE_USAGE_MIN,
                    "{lane} at {w} cols: the narrow end grew a slack sink"
                );
                // …and the lines themselves, not just the numbers they are laid at.
                let pre = QueueCols {
                    name: before,
                    usage: QUEUE_USAGE_MIN,
                };
                let m = queue_board_named(w, lane);
                let v = view(&m, m.started);
                assert_eq!(queue_header(&v), queue_header_line(pre));
                for (name, line) in queue_cells(&v) {
                    let want = m
                        .queue_lanes()
                        .iter()
                        .find(|l| l.lane == name)
                        .map(|l| queue_lane_line(pre, l.lane, l.capacity, l.held, l.waiting))
                        .expect("the lane");
                    assert_eq!(line, want.0, "{lane} at {w} cols: {name}'s line moved");
                }
            }
        }
    }

    #[test]
    fn a_lane_draws_its_bar_and_its_pips_in_one_usage_field() {
        // Over the bar's every regime crossed with the pip field's: nobody waiting draws
        // neither fence nor pip, one waiter one pip, nine waiters nine pips, and a run the
        // field cannot hold whole ends in a `+N` naming exactly what it did not draw.
        let cols = QueueCols {
            name: 12,
            usage: QUEUE_USAGE_MIN,
        };
        let cells = |capacity: Option<u32>, held: usize, waiting: usize, col: QueueColumn| {
            let (line, _, _) = queue_lane_line(cols, "ops.gpu", capacity, held, waiting);
            queue_cell(&line, cols, col).trim_end().to_string()
        };
        // The fold itself: all of them when they fit, as many as fit beside their own count
        // when they do not — and nothing at all where there is neither capacity nor a holder
        // to picture.
        assert_eq!(queue_bar_cells(Some(32), 0, 40), (32, None));
        assert_eq!(queue_bar_cells(Some(32), 0, 32), (32, None));
        assert_eq!(queue_bar_cells(Some(32), 0, 8), (4, Some(28)));
        assert_eq!(queue_bar_cells(Some(0), 0, 8), (0, None));
        assert_eq!(queue_bar_cells(None, 0, 8), (0, None));
        // …and the holders are the other half of the target: a lane draining a narrow targets
        // what it **holds**, so its bar cannot come back shorter than the `Held` cell. A capacity
        // of `0` and an unknown capacity are no carve-out — both resolve to a capacity of `0`, so
        // a holder is all it takes to draw a bar there too.
        assert_eq!(queue_bar_cells(Some(1), 2, 8), (2, None));
        assert_eq!(queue_bar_cells(Some(0), 1, 8), (1, None));
        assert_eq!(queue_bar_cells(None, 2, 8), (2, None));
        assert_eq!(queue_bar_cells(None, 0, 8), (0, None));
        // An over-hold past the field is cut like any other run, never dropped: five cells and
        // the seven it could not draw.
        assert_eq!(queue_bar_cells(Some(1), 12, 8), (5, Some(7)));
        // The mark's own width is part of the fit, so the scan is down from the budget and not
        // a subtraction: at 4 cells one glyph and ` +8` fit exactly, at 3 nothing does — and a
        // budget too small for a glyph beside its mark draws **nothing**, never a bare mark.
        assert_eq!(queue_bar_cells(Some(9), 0, 4), (1, Some(8)));
        assert_eq!(queue_bar_cells(Some(9), 0, 3), (0, None));
        assert_eq!(queue_bar_cells(Some(9), 0, 0), (0, None));
        // A skewed wire number is bounded by the budget instead of becoming a cell count.
        let (drawn, hidden) = queue_bar_cells(Some(u32::MAX), 0, 40);
        assert!(drawn <= 40, "a skewed capacity drew {drawn} cells");
        assert_eq!(drawn + hidden.unwrap_or(0), u32::MAX as usize);
        for (capacity, held, want) in [
            (Some(1), 0usize, "▯"),
            (Some(3), 2, "▮▮▯"),
            (Some(8), 8, "▮▮▮▮▮▮▮▮"),
            // A lane still **draining a narrow** holds more runs than its new capacity: the
            // bar grows past the capacity rather than clamping to it, so its solid run is the
            // `Held` count and the two can never disagree.
            (Some(2), 4, "▮▮▮▮"),
            // The same at a capacity of `0` and at an unknown one: a paused lane's still-running
            // run, and a lane the daemon has sent no capacity for, each draw what they hold.
            (Some(0), 1, "▮"),
            (None, 2, "▮▮"),
            // Past what this field holds the bar is cut, not dropped: four cells and the
            // twenty-eight it could not draw. At the section's floor that costs the bar half
            // its cells — accepted, the exact number stands two columns right.
            (Some(12), 0, "▯▯▯▯▯ +7"),
            (Some(32), 3, "▮▮▮▯ +28"),
            // The two capacities with no capacity to picture, and nobody waiting either: the column is
            // still there, blank — no door standing on its own.
            (Some(0), 0, ""),
            (None, 0, ""),
        ] {
            assert_eq!(
                cells(capacity, held, 0, QueueColumn::Usage),
                want,
                "the bar for ({capacity:?}, {held})"
            );
        }
        // The pips ride in the same cell, behind the bar's own door — so where they start is
        // where the row's own capacity put the bar's last cell, and they count for as far as the
        // field reaches. (The lane is full throughout, so nobody waiting is the bare
        // `▮`: no fence, no pips, and no trailing space either.)
        for (capacity, held, waiting, want) in [
            (Some(1), 1usize, 0usize, "▮"),
            (Some(1), 1, 1, "▮ ╎ ∙"),
            (Some(1), 1, QUEUE_WAIT_MAX, "▮ ╎ ∙∙∙∙"),
            // Past the old four-pip cap the dots simply keep counting, as far as the field goes.
            (Some(1), 1, QUEUE_WAIT_MAX + 1, "▮ ╎ ∙∙∙∙∙"),
            (Some(1), 1, 9, "▮ ╎ ∙∙∙∙∙∙∙∙∙"),
            (Some(1), 1, 12, "▮ ╎ ∙∙∙∙∙∙∙∙∙∙∙∙"),
            // …and past the field, the run ends in the count it could not draw.
            (Some(1), 1, 13, "▮ ╎ ∙∙∙∙∙∙∙∙∙ +4"),
            (Some(1), 1, 40, "▮ ╎ ∙∙∙∙∙∙∙∙ +32"),
            // Both runs cut in the **same** row: the fence is what keeps the two counts from
            // reading as one run.
            (Some(12), 1, 40, "▮▯▯▯▯ +7 ╎ ∙ +39"),
            // A lane with neither capacity nor a holder has no bar for the door to stand after,
            // so it **opens** the field with it — `╎ `, no leading space — and stacks its
            // waiters behind it. The door is what says those dots are not bar cells.
            (Some(0), 0, 5, "╎ ∙∙∙∙∙"),
            (None, 0, 1, "╎ ∙"),
            // …and the run is fitted like any other: the two-cell door leaves 14 of the
            // floor's 16, so a queue past that ends in the count it could not draw. These two
            // are the budget's own guard — under a three-cell door they would read
            // `╎ ∙∙∙∙∙∙∙∙ +992` and `╎ ∙∙∙∙∙∙∙∙∙ +11`.
            (Some(0), 0, 1_000, "╎ ∙∙∙∙∙∙∙∙∙ +991"),
            (None, 0, 20, "╎ ∙∙∙∙∙∙∙∙∙∙∙ +9"),
            // One holder is all it takes to put a bar back under either of them, and the door
            // moves to its after-bar spelling — three cells, so the pips lose one to it.
            (Some(0), 1, 5, "▮ ╎ ∙∙∙∙∙"),
            (None, 1, 1, "▮ ╎ ∙"),
            (Some(0), 1, 1_000, "▮ ╎ ∙∙∙∙∙∙∙ +993"),
        ] {
            assert_eq!(
                cells(capacity, held, waiting, QueueColumn::Usage),
                want,
                "the wait for ({capacity:?}, held {held}, {waiting})"
            );
        }
        // The bar's solid run **is** the `Held` cell,
        // over the bar's regimes crossed with the queue's, at the floor and one cell either
        // side of it. Read off the range the composer handed down and against the cell it
        // composed three columns right — never scanned for a glyph. The one case it does not
        // cover is a bar the field had to cut, whose run is what fit beside its own `+N`; the
        // guard is the bar's **budget**, the field less its door and the pips' floor.
        for usage in [QUEUE_USAGE_MIN - 1, QUEUE_USAGE_MIN, QUEUE_USAGE_MIN + 1] {
            let cols = QueueCols { name: 12, usage };
            let bar_budget = usage - (QUEUE_FENCE_W + QUEUE_WAIT_CELLS);
            for capacity in [None, Some(0), Some(1), Some(2), Some(8), Some(32)] {
                for held in [0usize, 1, 2, 5, 40] {
                    for waiting in [0, 1, 9, 1_000] {
                        let (line, _, r) =
                            queue_lane_line(cols, "ops.gpu", capacity, held, waiting);
                        let solid = line[r.held.clone()].chars().count();
                        assert!(
                            solid <= held,
                            "({capacity:?}, held {held}, waiting {waiting}) drew {solid} \
                             solid cells for {held} holders: {line:?}"
                        );
                        // What the bar fits is `max(capacity, held)` cells; a target past the
                        // budget is the cut case, pinned by its own arms above.
                        let target = capacity
                            .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
                            .max(held);
                        if target <= bar_budget {
                            assert_eq!(
                                solid.to_string(),
                                queue_number(&line, cols, QueueColumn::Held),
                                "({capacity:?}, held {held}, waiting {waiting}) at {usage} \
                                 cells: the bar and the count disagree: {line:?}"
                            );
                        }
                    }
                }
            }
        }
        // The field never outgrows its column,
        // however both runs were cut. Swept over the bar's regimes crossed with the queue's,
        // at the floor and one cell either side of it.
        for usage in [QUEUE_USAGE_MIN - 1, QUEUE_USAGE_MIN, QUEUE_USAGE_MIN + 1] {
            let cols = QueueCols { name: 12, usage };
            for capacity in [None, Some(0), Some(1), Some(8), Some(12), Some(32)] {
                for waiting in [0, 1, 4, 9, 40, 1_000] {
                    let (line, _, r) = queue_lane_line(cols, "ops.gpu", capacity, 2, waiting);
                    let field = UnicodeWidthStr::width(&line[r.held.start..r.waiting.end]);
                    assert!(
                        field <= usage,
                        "({capacity:?}, waiting {waiting}) outgrew a {usage}-cell field"
                    );
                }
            }
        }
        // …and the `Usage` **cell** is still exactly its column wide at the section's floor,
        // whatever the field drew into it — so a bar-less lane that now draws a door and a run
        // of pips pads out like any other and moves no column right of it.
        let floor = QueueCols {
            name: 12,
            usage: QUEUE_USAGE_MIN,
        };
        // The column the field pads out to is the one the next column starts after, so pin that
        // ladder once — it is a property of the widths alone, which no lane's shape can move.
        assert_eq!(
            queue_col_x(floor, QueueColumn::Capacity),
            queue_col_x(floor, QueueColumn::Usage)
                + floor.usage
                + crate::shell::COLUMN_SPACING as usize,
            "the column after the field moved"
        );
        for capacity in [None, Some(0), Some(1), Some(12), Some(32)] {
            for waiting in [0, 1, 5, 20, 1_000] {
                let (line, _, _) = queue_lane_line(floor, "ops.gpu", capacity, 1, waiting);
                assert_eq!(
                    UnicodeWidthStr::width(queue_cell(&line, floor, QueueColumn::Usage).as_str()),
                    floor.usage,
                    "({capacity:?}, waiting {waiting}) left a field that is not its column wide: {line:?}"
                );
            }
        }
        // The queue behind a lane
        // moves on every frame a run is queued or admitted, and none of that redraws the bar.
        let bar_of = |waiting: usize| {
            let (line, _, r) = queue_lane_line(cols, "ops.gpu", Some(12), 3, waiting);
            line[r.held.start..r.free.end].to_string()
        };
        for waiting in [1, 4, 5, 40, 1_000] {
            assert_eq!(
                bar_of(waiting),
                bar_of(0),
                "a queue of {waiting} redrew the bar"
            );
        }
        // And `Waiting` is the count alone, in every one of those regimes — including the ones
        // that draw no pip at all, which is where it is the only truth on the row.
        for (capacity, waiting, want) in [
            (Some(1), 0usize, "0"),
            (Some(1), 1, "1"),
            (Some(1), QUEUE_WAIT_MAX + 1, "5"),
            (Some(1), 9, "9"),
            (Some(12), 3, "3"),
            (Some(32), 17, "17"),
            (Some(0), 5, "5"),
            (None, 1, "1"),
        ] {
            assert_eq!(
                cells(capacity, 1, waiting, QueueColumn::Waiting),
                want,
                "the count for ({capacity:?}, {waiting})"
            );
        }
        // A count wider than the `Waiting` label outgrows its own column and widens its **own**
        // row's tail — the section's one deliberate exception, so it is read off the line's
        // end, not its column. `Waiting` is the last column, so nothing stands right of it.
        let (long, _, _) = queue_lane_line(cols, "ops.gpu", Some(8), 8, 128);
        assert!(long.ends_with("128"), "{long:?}");

        // Given the room, the widest lane afkd will take
        // (`MAX_QUEUE_CAPACITY`) draws **one cell per unit of capacity** and no mark at all — the case
        // that painted an empty field before this change. Its five held cells lead, and the pips
        // behind the fence count a forty-deep queue out in full.
        let cols = QueueCols {
            name: 11,
            usage: 32 + QUEUE_FENCE_W + 40,
        };
        let (line, _, usage) = queue_lane_line(cols, "bulk", Some(32), 5, 40);
        assert_eq!(&line[usage.held.clone()], "▮".repeat(5));
        assert_eq!(&line[usage.free.clone()], "▯".repeat(27));
        assert_eq!(&line[usage.fence.clone()], QUEUE_FENCE);
        assert_eq!(&line[usage.waiting.clone()], "∙".repeat(40));
        assert!(
            !line.contains('+'),
            "nothing was hidden, so nothing is marked: {line:?}"
        );

        // The edges of a lane line, whole and pure: a lane draining a narrow grows its bar to
        // what it **holds**, so the picture cannot contradict the `Held` cell beside it, while
        // its waiters still get their pips right behind it; a lane paused at `0` with a run
        // still in flight draws that run's cell and opens on the **after-bar** door; a lane
        // whose daemon has sent no capacity at all and holds nothing paints no bar but keeps the
        // column, reading `?` under `Capacity` — a blank column mid-row would read as a
        // paint fault, so it says it does not know instead, and one that *does* hold draws its
        // holders under that same `?`; a lane whose capacity really **is**
        // zero reads `0`, because `?` is the spelling for "unknown" and a zero-wide lane is
        // not unknown (ADR-0079 §2h); and both of those bar-less lanes still open the field
        // with the lead door and stack their waiters behind it. The lines are pinned whole, so
        // the two bar-less ones are told apart by a byte rather than by inference.
        let cols = QueueCols {
            name: 10,
            usage: QUEUE_USAGE_MIN,
        };
        let (draining, _, _) = queue_lane_line(cols, "ops.gpu", Some(2), 4, 1);
        assert_eq!(
            draining,
            "🧵 ops.gpu   ▮▮▮▮ ╎ ∙           2          4      1"
        );
        // Paused at `0` and still holding one: the run is on the row where it used to be
        // invisible, and the three-cell door after it is what says the pips are not bar cells.
        let (held_paused, _, _) = queue_lane_line(cols, "ops.gpu", Some(0), 1, 5);
        assert_eq!(
            held_paused,
            "🧵 ops.gpu   ▮ ╎ ∙∙∙∙∙          0          1      5"
        );
        // An unknown capacity holding two: the cell still says it does not know, and the bar still
        // says what the lane holds — the `?` and the holders are independent facts.
        let (held_unknown, _, _) = queue_lane_line(cols, "ops.gpu", None, 2, 1);
        assert_eq!(
            held_unknown,
            "🧵 ops.gpu   ▮▮ ╎ ∙             ?          2      1"
        );
        let (unknown, _, _) = queue_lane_line(cols, "ops.gpu", None, 0, 5);
        assert_eq!(
            unknown,
            "🧵 ops.gpu   ╎ ∙∙∙∙∙            ?          0      5"
        );
        assert_eq!(queue_number(&unknown, cols, QueueColumn::Capacity), "?");
        assert_eq!(
            queue_cell(&unknown, cols, QueueColumn::Usage).trim_end(),
            "╎ ∙∙∙∙∙",
            "an unknown capacity holding nothing draws no bar, but it draws whoever waits"
        );
        // A capacity of zero, with five waiting on it: the number is the capacity, the `Usage` field
        // is the door and five pips with nothing inside it, and `Waiting` still carries the
        // whole count.
        let (zero, _, _) = queue_lane_line(cols, "ops.gpu", Some(0), 0, 5);
        assert_eq!(zero, "🧵 ops.gpu   ╎ ∙∙∙∙∙            0          0      5");
        assert_eq!(
            queue_number(&zero, cols, QueueColumn::Capacity),
            "0",
            "a zero-wide lane reads its capacity, not `?`"
        );
        assert_eq!(
            queue_cell(&zero, cols, QueueColumn::Usage).trim_end(),
            "╎ ∙∙∙∙∙",
            "a paused lane holding nothing draws the door and one pip per waiter, and no bar cell"
        );
        assert!(
            !zero.contains(QUEUE_CELL_HELD) && !zero.contains(QUEUE_CELL_FREE),
            "a paused lane holding nothing drew a bar cell: {zero:?}"
        );
        assert_eq!(
            queue_number(&zero, cols, QueueColumn::Waiting),
            "5",
            "…and the count is still the whole truth"
        );
        // The one case the field is still exactly blank: no bar **and** nobody waiting, so
        // there is no door standing on its own.
        let (idle, _, _) = queue_lane_line(cols, "ops.gpu", Some(0), 0, 0);
        assert_eq!(idle, "🧵 ops.gpu                      0          0      0");
        assert_eq!(
            queue_cell(&idle, cols, QueueColumn::Usage).trim_end(),
            "",
            "a bar-less lane nobody waits on paints an exactly blank field"
        );
        // The distinction the card is about: the two bar-less lines differ in exactly the
        // `Capacity` cell — same picture beside it — so neither is inferred from the other.
        assert_ne!(unknown, zero);
        assert_eq!(
            unknown.replace('?', "0"),
            zero,
            "the two bar-less lanes differ in more than their capacity cell"
        );
    }

    #[test]
    fn a_lane_lines_capacity_ranges_address_its_glyph_runs() {
        // The card's data half, pure: the four ranges `queue_lane_line` composes slice exactly
        // the held cells, the free cells (its own `+N` included), the fence and the pips (ditto)
        // out of the line it composed them against — never a `find('▮')` on the rendered text,
        // which a lane name spelling a bar glyph would fool. The expectations are **built** from
        // the constants and the case's own numbers, so a re-typed literal cannot agree with a
        // wrong composition.
        let cols = QueueCols {
            name: 3 + UnicodeWidthStr::width("監視サービス"),
            usage: QUEUE_USAGE_MIN,
        };
        let run = |glyph: char, n: usize| -> String { std::iter::repeat_n(glyph, n).collect() };
        let fence = QUEUE_FENCE.to_string();
        let lead = QUEUE_FENCE_LEAD.to_string();
        let none = String::new();
        // A wide-CJK lane name rides every case, so the offsets are checked past a multi-byte,
        // double-width prefix — the exact input a byte-counted `find` gets wrong.
        for lane in ["ops.gpu", "監視サービス"] {
            for (capacity, held, waiting, want_held, want_free, want_fence, want_pips) in [
                // The stock lane: two held, one free, one waiting.
                (
                    Some(3),
                    2,
                    1,
                    2,
                    run(QUEUE_CELL_FREE, 1),
                    fence.clone(),
                    run(QUEUE_PIP_WAITING, 1),
                ),
                // A lane draining a narrow: the bar grows to the holder count, so all four of
                // its cells are held and the free run is **empty**.
                (
                    Some(2),
                    4,
                    1,
                    4,
                    none.clone(),
                    fence.clone(),
                    run(QUEUE_PIP_WAITING, 1),
                ),
                // An over-hold past the field is **cut**, not dropped: the five cells that fit
                // are all held, and the ` +N` naming the other seven rides the **free** run
                // with no `▯` before it — the shape a cut wide lane already takes.
                (
                    Some(1),
                    12,
                    1,
                    5,
                    queue_overflow_mark(7),
                    fence.clone(),
                    run(QUEUE_PIP_WAITING, 1),
                ),
                // An unknown capacity holding two: it resolves to a capacity of `0`, so the bar is
                // its holders and nothing else — the free run is empty here too.
                (
                    None,
                    2,
                    1,
                    2,
                    none.clone(),
                    fence.clone(),
                    run(QUEUE_PIP_WAITING, 1),
                ),
                // …and a lane paused at `0` with one run still in flight: one held cell, and
                // the **after-bar** door rather than the field-leading one.
                (
                    Some(0),
                    1,
                    5,
                    1,
                    none.clone(),
                    fence.clone(),
                    run(QUEUE_PIP_WAITING, 5),
                ),
                // A bar past the field: its `+N` is inside the **free** run, not beside it — and
                // with nobody waiting there is no door and nothing behind it.
                (
                    Some(QUEUE_BAR_MAX as u32 + 4),
                    1,
                    0,
                    1,
                    format!("{}{}", run(QUEUE_CELL_FREE, 4), queue_overflow_mark(7)),
                    none.clone(),
                    none.clone(),
                ),
                // Pips past the field: that `+N` rides the **waiting** run instead.
                (
                    Some(4),
                    1,
                    20,
                    1,
                    run(QUEUE_CELL_FREE, 3),
                    fence.clone(),
                    format!("{}{}", run(QUEUE_PIP_WAITING, 5), queue_overflow_mark(15)),
                ),
                // Both cut in the same row: two marks, one to a run, with the door between them.
                (
                    Some(QUEUE_BAR_MAX as u32 + 4),
                    1,
                    40,
                    1,
                    format!("{}{}", run(QUEUE_CELL_FREE, 4), queue_overflow_mark(7)),
                    fence.clone(),
                    format!("{}{}", run(QUEUE_PIP_WAITING, 1), queue_overflow_mark(39)),
                ),
                // Nobody waiting: no fence, and the pips run is empty at the bar's own end.
                (
                    Some(3),
                    0,
                    0,
                    0,
                    run(QUEUE_CELL_FREE, 3),
                    none.clone(),
                    none.clone(),
                ),
                // A lane with neither capacity nor a holder, nobody waiting: all four runs
                // empty, and no door.
                (None, 0, 0, 0, none.clone(), none.clone(), none.clone()),
                // The two bar-less lanes **with** waiters — a paused capacity and an unknown one,
                // both holding nothing. `held` and `free` stay empty, the door opens the field
                // with its field-leading spelling, and the pips follow it.
                (
                    Some(0),
                    0,
                    5,
                    0,
                    none.clone(),
                    lead.clone(),
                    run(QUEUE_PIP_WAITING, 5),
                ),
                (
                    None,
                    0,
                    5,
                    0,
                    none.clone(),
                    lead.clone(),
                    run(QUEUE_PIP_WAITING, 5),
                ),
                // …and a bar-less run past the field: the `+N` rides the **waiting** run here
                // too, off the two-cell door's 14-cell budget rather than the fence's 13.
                (
                    Some(0),
                    0,
                    20,
                    0,
                    none.clone(),
                    lead.clone(),
                    format!("{}{}", run(QUEUE_PIP_WAITING, 11), queue_overflow_mark(9)),
                ),
            ] {
                let (line, _, usage) = queue_lane_line(cols, lane, capacity, held, waiting);
                let at = format!("{lane} ({capacity:?}, held {held}, waiting {waiting})");
                // Every range lands on a char boundary and inside the line, pips or none — the
                // promise a `get` on an absent run makes.
                for (what, range) in [
                    ("held", &usage.held),
                    ("free", &usage.free),
                    ("fence", &usage.fence),
                    ("waiting", &usage.waiting),
                ] {
                    assert!(
                        line.get(range.clone()).is_some(),
                        "{at}: the {what} range {range:?} does not address {line:?}"
                    );
                }
                assert_eq!(
                    &line[usage.held.clone()],
                    run(QUEUE_CELL_HELD, want_held),
                    "{at}: the held run: {line:?}"
                );
                assert_eq!(
                    &line[usage.free.clone()],
                    want_free,
                    "{at}: the free run: {line:?}"
                );
                assert_eq!(
                    &line[usage.fence.clone()],
                    want_fence,
                    "{at}: the fence: {line:?}"
                );
                assert_eq!(
                    &line[usage.waiting.clone()],
                    want_pips,
                    "{at}: the waiting run: {line:?}"
                );
                // The runs are ascending and contiguous — the shell's partition builder requires
                // ascending and disjoint, and degrades the whole cell to one flat, colourless
                // span when it does not get it.
                assert!(
                    usage.held.end == usage.free.start
                        && usage.free.end == usage.fence.start
                        && usage.fence.end == usage.waiting.start,
                    "{at}: the runs are out of order: {usage:?}"
                );
                // …and every one of them is inside the `Usage` **field**, so hueing them can
                // never reach the lane name or a number beside it.
                let field = queue_cell(&line, cols, QueueColumn::Usage);
                let start = line.len() - line.trim_start().len();
                assert!(
                    usage.held.start >= start,
                    "{at}: a run reached left of the field"
                );
                assert!(
                    line[usage.held.start..usage.waiting.end].trim_end().len()
                        <= field.trim_end().len(),
                    "{at}: a run outgrew the field {field:?}"
                );
            }
        }
        // A bar-less lane **nobody waits on** collapses all four runs onto the field's own
        // offset, which is exactly where a lane that *does* draw a bar starts — the empty
        // ranges are in the right place, not at 0.
        let (drawn, _, bar) = queue_lane_line(cols, "ops.gpu", Some(3), 2, 1);
        for capacity in [None, Some(0)] {
            let (line, _, usage) = queue_lane_line(cols, "ops.gpu", capacity, 0, 0);
            let at = bar.held.start;
            assert_eq!(
                (
                    usage.held.clone(),
                    usage.free.clone(),
                    usage.fence.clone(),
                    usage.waiting.clone()
                ),
                (at..at, at..at, at..at, at..at),
                "{capacity:?}: a bar-less lane's runs left the field's offset: {line:?} vs {drawn:?}"
            );
        }
        // …and with waiters only its two **bar** runs do: the door opens the field at that
        // same offset and the pips stand behind it.
        for capacity in [None, Some(0)] {
            let (line, _, usage) = queue_lane_line(cols, "ops.gpu", capacity, 0, 5);
            let at = bar.held.start;
            assert_eq!(
                (usage.held.clone(), usage.free.clone()),
                (at..at, at..at),
                "{capacity:?}: a bar-less lane drew a bar run: {line:?}"
            );
            assert_eq!(
                usage.fence.start, at,
                "{capacity:?}: the door did not open the field: {line:?}"
            );
            assert!(
                !usage.fence.is_empty() && !usage.waiting.is_empty(),
                "{capacity:?}: the door or the pips went missing: {line:?}"
            );
        }
    }

    #[test]
    fn a_lane_name_elides_and_pads_by_display_width() {
        // The `Queue` column is the only one the fold can squeeze, so a name too long for
        // it loses its tail to `…` through the shared width helper — and the four cells after
        // it are byte-identical to the same lane's at a width that holds the whole name. Driven
        // on a **wide-CJK** name too, where a char count would smear every column after it.
        //
        // Both pairs carry the **same** `Usage` width: the comparison is about the name column,
        // and letting the sink differ between them would quietly make it one about the sink.
        for lane in [
            "ops.an-extremely-long-lane-name-indeed-yes",
            "ops.監視サービス夜間",
        ] {
            let roomy = QueueCols {
                name: 60,
                usage: QUEUE_USAGE_MIN,
            };
            let squeezed = QueueCols {
                name: QUEUE_NAME_COL_MIN,
                usage: QUEUE_USAGE_MIN,
            };
            let (wide, _, _) = queue_lane_line(roomy, lane, Some(3), 2, 1);
            let (tight, name, _) = queue_lane_line(squeezed, lane, Some(3), 2, 1);
            let cell = queue_cell(&tight, squeezed, QueueColumn::Queue)
                .trim_end()
                .to_string();
            assert!(
                cell.ends_with('…'),
                "{lane}: the name did not elide: {cell:?}"
            );
            assert_eq!(
                &tight[name],
                cell.trim_start_matches(QUEUE_LANE_GLYPH).trim_start(),
                "{lane}: the range addresses the elided name"
            );
            assert!(
                UnicodeWidthStr::width(cell.as_str()) <= QUEUE_NAME_COL_MIN,
                "{lane}: the elided cell outgrew its column: {cell:?}"
            );
            for col in [
                QueueColumn::Usage,
                QueueColumn::Capacity,
                QueueColumn::Held,
                QueueColumn::Waiting,
            ] {
                assert_eq!(
                    queue_cell(&tight, squeezed, col),
                    queue_cell(&wide, roomy, col),
                    "{lane}: {col:?} did not survive the squeeze"
                );
            }
        }

        // The section pads by display width, so a CJK lane name — two cells per char — leaves
        // its neighbours' columns exactly where an ASCII name does. A `{:w$}` pad would count
        // chars and smear every column after the name.
        let cols = QueueCols {
            name: 3 + UnicodeWidthStr::width("監視サービス"),
            usage: QUEUE_USAGE_MIN,
        };
        let (wide, _, _) = queue_lane_line(cols, "監視サービス", Some(3), 2, 1);
        let (ascii, _, _) = queue_lane_line(cols, "abcdefghijkl", Some(3), 2, 1);
        assert_eq!(
            UnicodeWidthStr::width("監視サービス"),
            UnicodeWidthStr::width("abcdefghijkl"),
            "the two fixtures must be the same *width*, not the same length"
        );
        for col in QUEUE_COLUMN_ORDER.into_iter().skip(1) {
            assert_eq!(
                queue_cell(&wide, cols, col),
                queue_cell(&ascii, cols, col),
                "{col:?} moved under a wide name: {wide:?}"
            );
        }
    }

    #[test]
    fn an_unstamped_model_still_composes_a_whole_line() {
        // The degenerate path, pinned rather than left accidental: a model the shell has not
        // stamped a width on yet reads `list_content_width() == 0`, which floors the name
        // column at its minimum instead of panicking on an inverted clamp. The name elides —
        // and every number still paints, which is the whole point of the floor.
        let m = crate::model::testkit::queue_board();
        assert_eq!(m.list_content_width(), 0);
        assert_eq!(
            cols_of(&m),
            QueueCols {
                name: QUEUE_NAME_COL_MIN,
                usage: QUEUE_USAGE_MIN
            }
        );
        let v = view(&m, m.started);
        assert_eq!(
            queue_header(&v),
            "Queue    Usage              Capacity   Held   Waiting"
        );
        let lines: Vec<String> = queue_cells(&v).into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            [
                "🧵 op…   ▮▮▯ ╎ ∙            3          2      1",
                "🧵 op…   ▯                  1          0      0",
                "🧵 wi…   ▯▯▯▯▯ +7           12         0      0",
            ]
        );
    }

    #[test]
    fn the_section_glyphs_measure_the_cells_their_columns_budget() {
        // ADR-0025's glyph-width discipline, split by what each glyph is *counted* for. The
        // three **lane** glyphs are EAW Narrow/Neutral with no emoji presentation, so a bar's
        // length is its cell count and a pip run's is its waiter count — which matters more now
        // that either run can be forty long. Measured, not read off a table: the pip's round
        // neighbours `•` (U+2022) and `●` (U+25CF) are *Ambiguous* and would take two cells in a
        // CJK-wide terminal, smearing the field; so is the solid `│` (U+2502) the fence is not.
        for glyph in [QUEUE_CELL_HELD, QUEUE_CELL_FREE, QUEUE_PIP_WAITING] {
            assert_eq!(
                UnicodeWidthStr::width(glyph.to_string().as_str()),
                1,
                "{glyph:?} must hold one cell"
            );
        }
        // The **fence** is counted for the three cells the field's floor pays it.
        assert_eq!(
            UnicodeWidthStr::width(QUEUE_FENCE),
            QUEUE_FENCE_W,
            "{QUEUE_FENCE:?} must hold the cells its floor budgets"
        );
        // Its field-leading spelling is counted for the two a bar-less field spends on it — and
        // is the **same door**, so the two spellings can never drift into two glyphs.
        assert_eq!(
            UnicodeWidthStr::width(QUEUE_FENCE_LEAD),
            QUEUE_FENCE_LEAD_W,
            "{QUEUE_FENCE_LEAD:?} must hold the cells a bar-less field budgets"
        );
        assert_eq!(
            QUEUE_FENCE_LEAD,
            QUEUE_FENCE.trim_start(),
            "the door's two spellings drifted apart"
        );
        // A bar-less field is the wider of the two, so the floor that pays for a barred one's
        // pips ([`QUEUE_WAIT_CELLS`]) covers it with room to spare — nothing in the floor moves.
        const {
            assert!(
                QUEUE_FENCE_LEAD_W < QUEUE_FENCE_W
                    && QUEUE_USAGE_MIN - QUEUE_FENCE_LEAD_W >= QUEUE_WAIT_CELLS,
                "a bar-less field no longer fits the pips the floor pays for"
            );
        }
        // The pip and the **stopped-service icon** are no longer the same glyph: the icon keeps
        // its small square and its VS16, so a search-and-replace that swept the pip's old
        // spelling out of this file would be caught here rather than on an operator's board.
        assert!(
            STOPPED_ICON.starts_with('\u{25AA}'),
            "the stopped icon is still the small square: {STOPPED_ICON:?}"
        );
        assert!(
            !STOPPED_ICON.starts_with(QUEUE_PIP_WAITING),
            "the waiting pip and the stopped icon must be different glyphs"
        );
        // The **lane lead** is counted for nothing — it is a budgeted constant the section pads
        // by — so it is an emoji like every identity lead above it, and it measures **two**.
        assert_eq!(
            UnicodeWidthStr::width(QUEUE_LANE_GLYPH.to_string().as_str()),
            2,
            "{QUEUE_LANE_GLYPH:?} leads the identity cell at the icons' width class"
        );
        // Two cells *because* `Emoji_Presentation=Yes`, which the pair below pins directly: a
        // single `char` (so every `contains`/`starts_with`/`trim_start_matches` call site keeps
        // compiling) carrying **no VS16** — unlike `STOPPED_ICON`, whose trailing column the
        // shell has to claim in `pin_wide_glyph_widths`; a VS16-free lead is skipped by the
        // ratatui diff exactly as 🔹 and 📦 already are.
        assert_eq!(QUEUE_LANE_GLYPH.to_string().chars().count(), 1);
        assert!(
            !QUEUE_LANE_GLYPH.to_string().contains('\u{FE0F}'),
            "the lane lead carries no variation selector"
        );
        // The prefix the lane name sits behind is that glyph plus its one space.
        assert_eq!(
            QUEUE_LANE_PREFIX_W,
            UnicodeWidthStr::width(format!("{QUEUE_LANE_GLYPH} ").as_str())
        );
    }

    #[test]
    fn a_lane_row_puts_exactly_one_space_between_its_lead_and_its_name() {
        // Over the lane names that actually break things — a bare word, a package-qualified name,
        // a CJK-wide one whose cells outrun its chars, and one long enough that `truncate_width`
        // elides it into the narrow column.
        for lane in [
            "bulk",
            "ops.gpu",
            "週次.レポート",
            "ops.gpu_render_preview_thumbnails",
        ] {
            for name in [12, 40] {
                let cols = QueueCols {
                    name,
                    usage: QUEUE_USAGE_MIN,
                };
                let (line, name_range, _) = queue_lane_line(cols, lane, Some(3), 2, 1);
                let prefix = &line[..name_range.start];
                assert!(
                    prefix.starts_with(QUEUE_LANE_GLYPH),
                    "the lane lead opens the cell: {prefix:?}"
                );
                assert!(
                    prefix.ends_with(' ') && !prefix.ends_with("  "),
                    "exactly one space separates the lane glyph from the name: {prefix:?}"
                );
                assert_eq!(
                    UnicodeWidthStr::width(prefix),
                    QUEUE_LANE_PREFIX_W,
                    "…and the name still starts at the budgeted column: {line:?}"
                );
            }
        }

        // *Icon, one space, name* is the one shape every identity cell on this surface
        // spends, and the `Queues` section is the last block of the same list — so its lead and
        // the leads of the rows above it must measure the **same** number of cells, asserted
        // here rather than left to two constants agreeing by luck. Why each icon measures 2
        // (and `STOPPED_ICON`'s VS16) is the business of
        // `the_default_icon_reads_health_activity_and_off`; this test's own job is binding the
        // lane lead to that family, and both of them to `QUEUE_LANE_PREFIX_W`, which is what
        // stops them drifting apart again.
        //
        // The lead is read off a **composed** lane line, not respelled from the same
        // `format!` production uses.
        let cols = QueueCols {
            name: 40,
            usage: QUEUE_USAGE_MIN,
        };
        let (line, name_range, _) = queue_lane_line(cols, "ops.gpu", Some(3), 2, 1);
        let lead = &line[..name_range.start];
        for icon in [
            DEFAULT_ICON,
            WARN_ICON,
            EXEC_ICON,
            EXEC_WARN_ICON,
            STOPPED_ICON,
            group_icon("ops"),
            group_icon("ops.conf"),
        ] {
            assert_eq!(
                UnicodeWidthStr::width(format!("{icon} ").as_str()),
                UnicodeWidthStr::width(lead),
                "{icon:?} and the lane lead {lead:?} do not start their names at one column",
            );
        }
        // …and that shared measure is the constant the section budgets and pads by, so no two
        // of the three can drift while the third still agrees.
        assert_eq!(UnicodeWidthStr::width(lead), QUEUE_LANE_PREFIX_W);
    }

    #[test]
    fn widening_one_lane_moves_no_cell_on_another() {
        // The card's fix at the **section** level, over the adversarial fixture: a
        // `QueueCapacity` broadcast takes the widest lane from 3 to 8, and every cell of the
        // other two lanes is byte-identical afterwards. Under the old fold over the section's
        // widest bar, that broadcast moved every other lane's prose five columns right.
        let mut m = stamped_queue_board();
        let before = queue_cells(&view(&m, m.started));
        assert_eq!(before.len(), 3, "the fixture's three lanes");
        m.apply(
            ServiceEvent::QueueCapacity {
                queue: "ops.gpu".to_string(),
                capacity: 8,
            },
            m.started,
        );
        let after = queue_cells(&view(&m, m.started));
        assert_ne!(
            after[0], before[0],
            "the widened lane's own row did not move"
        );
        assert_eq!(
            after[1..],
            before[1..],
            "widening one lane moved another lane's cells"
        );
        // A run **queuing** on the idle lane and the wait already parked on the busy lane
        // being **admitted** move only their own rows too: that is what the fixed number fields
        // and the fold-over-lane-names-only are both for.
        m.apply(
            ServiceEvent::Queued {
                service: "shipping.io-sync".to_string(),
                queue: "ops.io".to_string(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "ops.gpu-thumb".to_string(),
            },
            m.started,
        );
        let live = queue_cells(&view(&m, m.started));
        assert_eq!(live[2], before[2], "the untouched lane moved: {live:?}");
        // …and every lane's counts still begin at their own columns' first cells, at the
        // origins the order folds — the queue and the admission reached the pips and nothing
        // else.
        let cols = cols_of(&m);
        for (lane, line) in &live {
            for col in [
                QueueColumn::Capacity,
                QueueColumn::Held,
                QueueColumn::Waiting,
            ] {
                let count = queue_number(line, cols, col);
                assert!(
                    !count.is_empty() && count.chars().all(|c| c.is_ascii_digit()),
                    "{lane}'s {col:?} is not a whole count at its column: {line:?}"
                );
                assert!(
                    !queue_cell(line, cols, col).starts_with(' '),
                    "{lane}'s {col:?} is indented inside its own column: {line:?}"
                );
            }
        }
    }

    #[test]
    fn queue_footer_offers_the_two_lane_verbs_and_nothing_that_is_inert_there() {
        // A lane row's footer advertises exactly what works there — the two
        // lane verbs, then movement/view, then the globals. No operator key (`s`/`x`/`t`/`r`),
        // no inspect key (`o`/`i`/`Enter`), and no lane name: the selection bar says which row
        // it describes.
        let mut m = queue_board();
        // Onto `ops.gpu`, the lane whose name a footer naming its selection could not hide
        // inside a label (unlike `wide`, which lives inside the word `widen`).
        m.apply_intent(crate::model::UiIntent::SelectLast);
        m.apply_intent(crate::model::UiIntent::SelectUp);
        m.apply_intent(crate::model::UiIntent::SelectUp);
        assert_eq!(m.selected_queue().map(|(l, _)| l), Some("ops.gpu"));
        let v = view(&m, m.started);
        let cells = v.footer_cells();
        assert_eq!(
            cells.first(),
            Some(&("h narrow".to_string(), true)),
            "the arm opens on the narrow verb: {cells:?}"
        );
        assert!(
            cells.iter().any(|(c, live)| c == "l widen" && *live),
            "…and offers the widen verb: {cells:?}"
        );
        let ft = v.footer_text();
        for absent in [
            "start", "stop", "run now", "restart", "output", "info", "peek", "Queues", "ops.",
        ] {
            assert!(
                !ft.contains(absent),
                "the lane footer names {absent:?}: {ft:?}"
            );
        }
        // The lane glyph by way of the const rather than a re-spelled literal, which would go
        // stale (silently green, guarding nothing) the next time the glyph is swapped.
        assert!(
            !ft.contains(QUEUE_LANE_GLYPH),
            "the lane footer draws the lane glyph: {ft:?}"
        );
        // It keeps what it shares with every other arm: movement, the view toggle keyed to
        // the view it would switch **to** (a lane row exists in both, so the label is
        // state-keyed — the fixture parks grouped, so it offers `flat`), the lens and the find.
        for cell in ["g/G first/last", "v flat", "b busy ○", "/ find", "q quit"] {
            assert!(
                cells.iter().any(|(c, live)| c == cell && *live),
                "the lane footer keeps {cell:?}: {cells:?}"
            );
        }
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        let v = view(&m, m.started);
        assert!(
            v.footer_cells().iter().any(|(c, _)| c == "v grouped"),
            "the view hint names the destination in the other view too: {:?}",
            v.footer_cells()
        );

        // A quit serves a lane
        // capacity change — a lane whose services' band has not been reached still runs work — so
        // neither lane verb is in `REFUSED_WHILE_QUITTING` and the arm keeps both cells.
        let mut m = queue_board();
        m.apply_intent(crate::model::UiIntent::SelectLast);
        // The drain bit is the **model's** — `list_view` re-derives it from the run state, so
        // a footer built against a quitting model can never advertise a refused key.
        m.begin_quitting(m.started);
        let v = view(&m, m.started);
        let cells = v.footer_cells();
        for kept in ["h narrow", "l widen"] {
            assert!(
                cells.iter().any(|(c, _)| c == kept),
                "a drain keeps {kept:?}: {cells:?}"
            );
        }
        // …beside the rest of the arm.
        assert!(cells.iter().any(|(c, _)| c == "q quit"), "{cells:?}");
    }
}
