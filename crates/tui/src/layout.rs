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
    PEEK_EMPTY, SEP,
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
/// `top_level_indent_matches_the_group_chevron_lead_in`.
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
/// `tree_guide_width_matches_the_guide_glyphs`.
pub(crate) const TREE_GUIDE_BAR_GLYPH: char = '│';

/// A nested-guide **blank** prefixing a tree row whose ancestor was the last of its
/// siblings (three spaces, ADR-0068) — three display cells, the sibling of
/// `TREE_GUIDE_BAR`, and like it the tests' anchor for the painted column's spelling.
#[cfg(test)]
pub(crate) const TREE_GUIDE_BLANK: &str = "   ";

/// The display width both guide glyphs paint — the run tree's fixed guide column
/// ([`Guide`](crate::treeview::Guide)). Pinned to the glyphs themselves by
/// `tree_guide_width_matches_the_guide_glyphs`, so the measured column and the painted one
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
/// it, with no duplicated strings to drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The service cell: `<icon> <name>` prefixed by the tree connector (a group header
    /// leads it with the collapse chevron + [`group_icon`]). Under a group header the name
    /// is the **leaf** — the header already spells the namespace out ([`NameStyle`]).
    pub service: String,
    /// The **fully qualified** service name (`namespace::leaf`), carried alongside
    /// [`service`](Self::service) so selection, control dispatch, run-dir paths and every
    /// `name ==` match read the identity, never the displayed leaf — and so none of them has
    /// to split the connector + variable-width icon back off the composed cell.
    /// For a **group header** it is the group's full path (`a::b`), which is likewise its
    /// identity and likewise not what the cell displays (the cell shows the leaf under its
    /// tree indent): `selected_targets` and every operator key read the group from here, so
    /// none has to strip connectors back off a rendered cell. Empty for a peek sub-row.
    pub name: String,
    /// The byte range, inside [`service`](Self::service), that the **displayed** name occupies
    /// — `lunchbox::digest` on a qualified row, `digest` on a leaf one, a group header's own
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
        /// The lane's live parallelism — the number `h`/`l` compute their absolute target
        /// from, carried so a render surface can read it without re-parsing the line.
        /// `None` ⇒ no member of the lane reported one.
        parallelism: Option<u32>,
        /// Where the `Capacity` field's runs sit inside [`service`](Row::service), so the shell
        /// can hue the held cells, the free cells, the fence and the waiting pips without
        /// scanning the rendered line for `▮`/`▯`/`╎`/`∙` — the same objection
        /// [`name_range`](Row::name_range) records. Composed by [`queue_lane_line`].
        capacity: CapacityRanges,
    },
}

/// The byte ranges, inside a lane row's composed line, of the four runs its `Capacity` field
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
pub struct CapacityRanges {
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
                // the member count), matching `visible_rows`'s recompute posture, and is
                // transitive — a nested header rolls up its whole subtree (ADR-0073).
                let rollup = model.group_rollup(name);
                // A nested header is a tree node like its members: the ancestor guide columns
                // then its own `├─`/`└─`, drawn by the run tree's shared `connector_prefix` so
                // there is one box-drawing implementation, not two. A root header draws
                // neither — it is the tree's own top level (ADR-0073).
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
                // The row's group label: chevron + folder icon + name — `⊟ 📜 web.conf` — and
                // where its display name sits inside it. The header spells only the **leaf**
                // segment (`selfdev`, not `afkd::selfdev`): its ancestors are the indent it
                // hangs off, exactly as a member row drops the namespace its header already
                // carries.
                let (label, name_range) = group_row_label(collapsed, leaf_segment(name));
                Row {
                    // The tree connector leads the label, so the name's range shifts with it.
                    name_range: prefix.len() + name_range.start..prefix.len() + name_range.end,
                    service: format!("{prefix}{label}"),
                    // The group's **full path** — the row's identity, what
                    // `selected_targets` and every operator key dispatch off, never the
                    // displayed leaf (two `selfdev` headers under different parents read
                    // alike in the tree but are two distinct targets).
                    name: name.to_string(),
                    // A group belongs to no single member, so it has no trigger — empty, like
                    // `next` two lines down.
                    trigger: String::new(),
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
                    // A group header's `Next` is blank (ADR-0070 §4): a min-of-members
                    // countdown is a number that belongs to no member (the `7f34894`
                    // aggregate lesson) — the earliest-running member is a future change, not a
                    // freebie here.
                    next: String::new(),
                    // A blank `Next` carries no countdown, so no dim.
                    next_far: false,
                    kind: RowKind::Group {
                        collapsed,
                        crashed: rollup.any_crashed,
                    },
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
                // already spells its namespace out, so the row shows only the leaf; a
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
                let status = line.map(|pl| pl.status);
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
                    // A peek line names no service, so it has no name region to style.
                    name_range: 0..0,
                    name: String::new(),
                    trigger: String::new(),
                    // A peek line is a sub-row of a service, not a service with its own
                    // liveness — its per-node timing lives on the tree's TOOK/ST rail (out of
                    // scope here), so its `Liveness` cell is blank and never dims.
                    liveness: String::new(),
                    liveness_stale: false,
                    next: String::new(),
                    // A peek sub-row has no countdown, so no dim.
                    next_far: false,
                    kind: RowKind::Peek { status },
                }
            }
            // The section's separator: one blank body row above the header, so the bold
            // `Queues` word does not butt against the last service. Empty in every field —
            // it names nothing, measures 0 in the `Service` column, and paints nothing.
            VisibleRow::Spacer => Row {
                service: String::new(),
                name_range: 0..0,
                name: String::new(),
                trigger: String::new(),
                liveness: String::new(),
                liveness_stale: false,
                next: String::new(),
                next_far: false,
                kind: RowKind::Spacer,
            },
            // The section's own column-header row: the five labels in their columns, at
            // column 0, with no lead, no icon and no chevron. It is not selectable and not a
            // tree node, so it carries no name identity either — like a lane row it escapes
            // the grid, and the shell paints it bold (`shell::render_queue_rows`).
            VisibleRow::QueuesHeader => Row {
                service: queue_header_line(queue_cols),
                name_range: 0..0,
                name: String::new(),
                trigger: String::new(),
                liveness: String::new(),
                liveness_stale: false,
                next: String::new(),
                next_far: false,
                kind: RowKind::QueuesHeader,
            },
            // A lane row is one composed line over the section's own five columns
            // ([`queue_lane_line`]), which escapes the grid entirely — the shell overpaints it
            // across the list's full content width.
            VisibleRow::Queue {
                lane,
                parallelism,
                held,
                waiting,
            } => {
                // **No** `top_level_lead`: the section is its own table, laid from column 0,
                // so a view-keyed lead is the one thing that would make it wobble between the
                // flat and the grouped view. Both this line and the header above it start at
                // column 0 in either view, which is what makes the section byte-identical
                // across `v`.
                let (service, name_range, capacity) =
                    queue_lane_line(queue_cols, lane, parallelism, held, waiting);
                Row {
                    // The range spans the *displayed* name alone — the columns after it are
                    // outside it (composed by `queue_lane_line`, not searched for here).
                    name_range,
                    service,
                    // The lane's canonical name — the row's identity, what the cursor holds
                    // and what `h`/`l` move. Never the elided spelling above it.
                    name: lane.to_string(),
                    // A lane fills none of the list's own columns: what it has to say rides
                    // its own line.
                    trigger: String::new(),
                    liveness: String::new(),
                    liveness_stale: false,
                    next: String::new(),
                    next_far: false,
                    kind: RowKind::Queue {
                        parallelism,
                        capacity,
                    },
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
    /// Just the leaf (`self_develop`) — for a row rendered **under its group header**,
    /// which already spells the namespace out, making the `afkd::` prefix pure noise.
    Leaf,
    /// The whole `namespace::leaf` — for a row that stands alone, with no group header
    /// above it to supply the namespace: a top-level (bare) list row, and the run view's
    /// pinned header, which is the only thing naming the service in that view.
    Qualified,
}

/// The name [`service_row`] renders for `card` under `style`. The redundant prefix is
/// exactly the card's group plus its separator — [`SEP`] after a v1 `::` path, [`PACKAGE_SEP`]
/// after a v2 package (`alpha.svc`) — since ADR-0072 the group *is* the namespace, so that
/// is the header text sitting above the row. Under ADR-0073 that group is the **full**
/// ancestor path (`a::b` for `a::b::svc`), so a nested row strips every ancestor, not one
/// segment, and the result is the [`leaf_segment`] the headers above it stop at (the two are
/// pinned together by `a_nested_row_shows_only_its_leaf_segment`). A v2 package is a single
/// flat group, so the strip leaves a pool copy's `.N` on its leaf (`selfdev.develop.0` reads
/// `develop.0`). Anything else (an empty group, or a group that isn't the name's prefix) falls
/// back to the full name rather than guessing at a segment.
fn displayed_name(card: &CardModel, style: NameStyle) -> &str {
    match style {
        NameStyle::Qualified => &card.name,
        NameStyle::Leaf if card.group.is_empty() => &card.name,
        NameStyle::Leaf => card
            .name
            .strip_prefix(&card.group)
            .and_then(|rest| {
                rest.strip_prefix(SEP)
                    .or_else(|| rest.strip_prefix(PACKAGE_SEP))
            })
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

/// The **leaf** of a `::`-qualified group path — everything after the last [`SEP`], or the
/// whole string when there is none: the segment a nested group header spells, its ancestors
/// being the tree indent. A v2 package holds no separator (packages are flat, lang-v2 §20.3),
/// so its header spells the whole package. A member row's leaf is [`displayed_name`]'s strip
/// of its group instead — the one rule that also keeps a pool copy's `.N`; on a `::` path the
/// two agree, pinned by `a_nested_row_shows_only_its_leaf_segment`.
pub(crate) fn leaf_segment(name: &str) -> &str {
    name.rsplit_once(SEP).map_or(name, |(_, leaf)| leaf)
}

/// The label a group header is spelled with (ADR-0073): the [`group_icon`] and the header's
/// display name — `📦 selfdev`. No count rides the name. Since ADR-0073 the tree is n-level and a
/// header's count is *transitive*, so a parenthesized number would spend a pair per level
/// restating what the rows directly beneath already show — and it would cost that width on every
/// header at every depth, the Service column being content-fit. Nothing else draws one either:
/// an expanded group shows its members as rows, and a group operator's blast radius is stated
/// where it matters, in the confirm modal's title.
///
/// The one caller is [`group_row_label`], which always hands it the **leaf** segment — a
/// header's ancestors are the tree indent it hangs off, which that wrapper prefixes with a
/// connector.
///
/// Returns the label **and** the byte range `display` occupies inside it — the group's
/// [`Row::name_range`], composed the same way a service row's is (from the prefix's length, not
/// a search), so the shell can dim a name's `::` separators without touching the icon. With
/// nothing trailing the name, that range runs to the label's end.
fn group_label(display: &str) -> (String, Range<usize>) {
    let prefix = format!("{} ", group_icon(display));
    let label = format!("{prefix}{display}");
    let range = prefix.len()..label.len();
    (label, range)
}

/// The **row's** spelling of a group — the only one the list draws, the footer naming no
/// selection: the collapse chevron leads [`group_label`], because a row is a tree node with a
/// subtree to toggle and the key that toggles it.
///
/// The chevron is a squared plus/minus (`⊞`/`⊟`), not a triangle: the collapsed `▸` (U+25B8) is
/// a scaled `▶` (U+25B6) — the busy/running **state** glyph — and a collapsed group must not
/// share a silhouette with a running service. Keeping the triangle family for *state* leaves
/// the *tree* its own, universally-read file-tree vocabulary. Both are EAW=Neutral/width 1
/// (same cell budget as the triangles under the pinned `unicode-width` 0.2.0), pinned by the
/// width test below so a future "nicer" wide glyph can't silently break the column.
///
/// The returned range shifts with the chevron the same way the row shifts it again for the
/// tree connector: by the prefix's byte length, not a search.
fn group_row_label(collapsed: bool, display: &str) -> (String, Range<usize>) {
    let chevron = if collapsed {
        TREE_CHEVRON_COLLAPSED
    } else {
        TREE_CHEVRON_EXPANDED
    };
    let (label, range) = group_label(display);
    let lead = chevron.len() + 1; // the chevron plus its space, in bytes
    (
        format!("{chevron} {label}"),
        lead + range.start..lead + range.end,
    )
}

/// The glyph leading a **queue lane** row's identity cell (U+1F9F5, "spool of thread") — a
/// lane with a parallelism is a thread pool, and the spool says "work fed through at a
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

/// A **waiting** lane-mate's pip, drawn behind the bar in a lane's `Capacity` cell (U+2219,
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
/// own `+`. The cells the bar may never take, whatever the lane's width — `waiting` moves on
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
/// declared width draws one cell per unit of capacity for as many as the field holds ([`queue_run`]), and
/// this is only the share [`QUEUE_CAPACITY_MIN`] guarantees it at the section's own floor.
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

/// How many bar cells a lane of `parallelism` **holding** `held` draws into `budget`, and how
/// many that left over. One cell per **holder**, and one per unit of free capacity the declared width
/// still has — the wider of the two — fitted through [`queue_run`]. It targets the holders and not
/// just the width because a narrowing never evicts a live guard
/// ([`afkd_engine::queue::QueueSlot::set_parallelism`]), so a lane draining a narrow holds more
/// than it is wide and a bar clamped to the width would contradict the `Held` cell three
/// columns to its right. **No bar at all** only where there is neither capacity nor a holder to
/// picture — a width of `0` holding nothing, and an unknown width (`None`, ADR-0079 §2h)
/// holding nothing — which falls out of the arithmetic, since [`queue_run`] answers
/// `(0, None)` for a target of `0` at every budget. That is the absence of a *bar*, not of a
/// picture: whoever stands outside the door is drawn by [`queue_lane_line`] either way. A
/// skewed wire number comes in saturated, so it is bounded by the budget instead of becoming a
/// cell count.
pub(crate) fn queue_bar_cells(
    parallelism: Option<u32>,
    held: usize,
    budget: usize,
) -> (usize, Option<usize>) {
    let capacity = parallelism.map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
    queue_run(capacity.max(held), budget)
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
    /// The capacity picture: the lane's bar of held/free cells, its pips one space
    /// behind them. The section's **slack sink**: it takes every cell the name column and the
    /// counted three leave of the width, floored at [`QUEUE_CAPACITY_MIN`] — the width it had
    /// when it was fixed — so the field opens one gutter right of the longest lane name and
    /// `name → bar → pips` reads as one run.
    Capacity,
    /// The lane's width — the number `h`/`l` move — or `?` when the daemon has sent none.
    Parallelism,
    /// How many runs hold the lane right now.
    Held,
    /// How many runs stand outside the lane's door, and the pips picturing them.
    Waiting,
}

/// The section's columns, left to right — [`COLUMN_ORDER`]'s twin for the queue table.
pub(crate) const QUEUE_COLUMN_ORDER: [QueueColumn; 5] = [
    QueueColumn::Queue,
    QueueColumn::Capacity,
    QueueColumn::Parallelism,
    QueueColumn::Held,
    QueueColumn::Waiting,
];

/// Where the `Capacity` field sits in [`QUEUE_COLUMN_ORDER`] — folded **out of the order** at
/// compile time rather than typed, so inserting a sixth column moves the offset
/// [`queue_lane_line`] builds its [`CapacityRanges`] off with the table, and dropping the column
/// stops the build rather than shifting a hue onto a number.
const QUEUE_CAPACITY_COL: usize = {
    let mut i = 0;
    while i < QUEUE_COLUMN_ORDER.len() && !matches!(QUEUE_COLUMN_ORDER[i], QueueColumn::Capacity) {
        i += 1;
    }
    assert!(
        i < QUEUE_COLUMN_ORDER.len(),
        "the section's order holds its `Capacity` column"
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
            QueueColumn::Capacity => "Capacity",
            QueueColumn::Parallelism => "Parallelism",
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
            QueueColumn::Capacity => cols.capacity,
            // Their labels are wider than the counts beneath them (`MAX_QUEUE_PARALLELISM`
            // is 32, so the width is never three digits, and a `Waiting` count only outgrows
            // its label past six digits — where it is the last column anyway), so the label
            // is the width.
            QueueColumn::Parallelism | QueueColumn::Held | QueueColumn::Waiting => {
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

/// The [`QueueColumn::Capacity`] floor: the bar cells the floor pays for, the fence, then the pip
/// field's own floor — so an eight-cell bar, its door and a `+`-marked wait fit exactly, a
/// blank field keeps its columns, and nothing right of it moves as runs queue and are
/// admitted. Folded from the three rather than typed, so the width it never goes below is the
/// width the three of them cost.
const QUEUE_CAPACITY_MIN: usize = QUEUE_BAR_MAX + QUEUE_FENCE_W + QUEUE_WAIT_CELLS;

/// The section's two **elastic** column widths, folded together by [`queue_cols`] and threaded
/// as one `Copy` pair — so no caller can resolve one against a stale other and lay the header
/// line and its lanes on two different ladders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueCols {
    /// [`QueueColumn::Queue`]: the content fit over the section's own lane names.
    pub(crate) name: usize,
    /// [`QueueColumn::Capacity`]: every cell the other four columns and their gutters leave.
    pub(crate) capacity: usize,
}

/// What the section costs past its name column with `Capacity` at its own floor: the four other
/// columns plus the four gaps between the five — **50** cells, so a lane named `ops::gpu`
/// needs `11 + 50` columns for its row to paint whole. Folded from [`QUEUE_COLUMN_ORDER`]
/// rather than typed, so a sixth column cannot leave a stale constant behind. The fold passes
/// a **literal** pair, never [`queue_cols`]'s — which is derived from this, and would recurse.
pub(crate) fn queue_floor_cols() -> usize {
    let floor = QueueCols {
        name: 0,
        capacity: QUEUE_CAPACITY_MIN,
    };
    let cells: usize = QUEUE_COLUMN_ORDER.iter().map(|c| c.width(floor)).sum();
    cells + crate::shell::COLUMN_SPACING as usize * (QUEUE_COLUMN_ORDER.len() - 1)
}

/// The section's two elastic column widths at list content width `content_w`, over a board
/// whose widest lane name measures `widest_lane` display cells.
///
/// `Queue` is the **content fit**: the lane prefix plus that widest name, floored at
/// [`QUEUE_NAME_COL_MIN`] and capped at whatever the section's floor
/// ([`queue_floor_cols`]) leaves of the width. `Capacity` is the **sink**: everything past that
/// name column, the three counts and the four gutters, floored at [`QUEUE_CAPACITY_MIN`]. So the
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
/// paint — `an_unstamped_model_still_composes_a_whole_line` pins it. Because `Capacity` is the
/// only column the stretch adds to, every width at or below the board's own content floor
/// composes the pre-stretch picture
/// (`the_stretch_is_purely_additive_below_its_floor`).
pub(crate) fn queue_cols(content_w: usize, widest_lane: usize) -> QueueCols {
    let cap = content_w.saturating_sub(queue_floor_cols());
    let name =
        (QUEUE_LANE_PREFIX_W + widest_lane).clamp(QUEUE_NAME_COL_MIN, cap.max(QUEUE_NAME_COL_MIN));
    // What the width owes past the two elastic columns: the three counts and the four gutters.
    let rest = queue_floor_cols() - QUEUE_CAPACITY_MIN;
    let capacity = content_w
        .saturating_sub(name + rest)
        .max(QUEUE_CAPACITY_MIN);
    QueueCols { name, capacity }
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
/// own first cell, so no start — and so no [`CapacityRanges`] built off one — can be moved by it.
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
/// occupies inside it, and the [`CapacityRanges`] of its `Capacity` field's four runs — all of them
/// composed from the byte lengths this builds, never searched for (the shape
/// [`group_row_label`] and the service arm both use), so the shell can hue the bar's cells
/// without re-deriving structure from rendered text.
///
/// ```text
/// Queue         Capacity           Parallelism   Held   Waiting
/// 🧵 ops::gpu   ▮▮▯ ╎ ∙            3             2      1
/// 🧵 bulk       ▯▯▯▯ +28           32            0      0
/// ```
///
/// The `Queue` cell is [`QUEUE_LANE_GLYPH`] + one space + the lane name, elided to the column
/// through the tree's shared width helper — so a name too long for the fold's cap loses its
/// tail to `…` and the four **numbers** can never be elided.
///
/// The bar pictures its **holders**: [`QUEUE_CELL_HELD`] once per holder and then
/// [`QUEUE_CELL_FREE`] for each unit of capacity the declared width still leaves free, so its filled run is
/// always exactly `held` and a lane still **draining a narrow** (`held` may exceed the new
/// capacity) grows past its width rather than contradicting the number three columns to its
/// right. Two lanes reading `▮▮` — one two wide and full, one one wide and over-held — are told
/// apart by the exact `Parallelism` cell beside them; the bar and `Held` can no longer
/// disagree, which is the only thing the bar is read against. The pips picture the
/// line **outside** the door — one [`QUEUE_PIP_WAITING`] per waiting lane-mate — because two
/// lanes reading `▮▮▮` look identical at a glance whether one has nothing queued and the other
/// has nine runs stacked behind it, which is exactly the moment the operator reaches for `l`.
/// They ride **directly behind the bar**, inside the same `Capacity` field with only
/// [`QUEUE_FENCE`] between them, so the lane's whole story reads left to right in one place:
/// `∙` is still deliberately *not* a bar cell, and the distinct round glyph plus that door is what
/// says so now that the header stands over both.
///
/// Both runs are **fitted to the field**, through the one fold [`queue_run`]: each draws all of
/// itself when it fits and otherwise as many as fit beside a [`queue_overflow_mark`] naming the
/// rest, so a lane of any declared width up to `MAX_QUEUE_PARALLELISM` draws one cell per unit of
/// capacity wherever the column has room and the picture is self-contained at every width. Both may be
/// cut in the same row; the fence is what keeps the two marks from reading as one run. The
/// exact numbers under `Parallelism` and `Waiting` are never fitted to anything.
///
/// The bar's budget is a **reservation** — the field less the fence and
/// [`QUEUE_WAIT_CELLS`] — computed without reading `waiting`, so a lane with an empty queue
/// does not spread into the pip field and a run queueing or being admitted never redraws the
/// bar. The pips then take the true remainder, which is why a short bar's slack reaches them
/// but a long one's absence of waiters never reaches the bar. The field is contained inside its
/// own floor ([`QUEUE_CAPACITY_MIN`] pays for [`QUEUE_BAR_MAX`] cells, the fence and the pips), so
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
/// a lane re-cuts a long pip run — `╎ ∙∙∙∙∙∙∙` at a width of `0` holding nothing becomes
/// `▮ ╎ ∙∙∙∙ +2` once it is a cell wide and holds it, and admitting the first run off a paused
/// lane's queue does the same. The lane changed, so the picture is allowed to; the alternative
/// is padding a bar-less field out to [`QUEUE_BAR_MAX`] and spending eight cells to picture a
/// lane that has none.
///
/// A resolved parallelism of `None` means the daemon has sent none for any member of the lane
/// (wire skew, or a card that learned its lane from a live `Queued` event): the cell reads `?`
/// rather than emptying — a blank column mid-row would read as a paint fault. (The info view's
/// `Queue` row can omit it because it is prose; this is a column, so it keeps the column and
/// says it does not know.) Neither answer decides the bar: an unknown width resolves to a
/// capacity of `0`, so a `?` lane draws its holders' cells, and nothing if it has none.
/// `Some(0)` is not that case: it is a width the lane really holds, so the cell reads `0` and
/// the bar is left to whoever still holds it (ADR-0079 §2h). **Pure**.
pub(crate) fn queue_lane_line(
    cols: QueueCols,
    lane: &str,
    parallelism: Option<u32>,
    held: usize,
    waiting: usize,
) -> (String, Range<usize>, CapacityRanges) {
    let prefix = format!("{QUEUE_LANE_GLYPH} ");
    let name = crate::treeview::truncate_width(lane, cols.name.saturating_sub(QUEUE_LANE_PREFIX_W));
    let name_range = prefix.len()..prefix.len() + name.len();
    // The bar's share of the field is reserved, not fitted to what the pips leave: `waiting`
    // is read only below, so a run queueing or being admitted cannot move a bar cell.
    let bar_budget = cols
        .capacity
        .saturating_sub(QUEUE_FENCE_W + QUEUE_WAIT_CELLS);
    let (cells, bar_hidden) = queue_bar_cells(parallelism, held, bar_budget);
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
        cols.capacity.saturating_sub(QUEUE_FENCE_LEAD_W)
    } else {
        cols.capacity.saturating_sub(bar_w + QUEUE_FENCE_W)
    };
    let (dots, pip_hidden) = queue_run(waiting, pip_budget);
    let mut pips: String = std::iter::repeat_n(QUEUE_PIP_WAITING, dots).collect();
    if let Some(n) = pip_hidden {
        pips.push_str(&queue_overflow_mark(n));
    }
    let width = match parallelism {
        Some(n) => n.to_string(),
        None => "?".to_string(),
    };
    // Kept before the field swallows them: the four ranges below are pure arithmetic on the
    // byte lengths composed here, never a search through the line for a glyph.
    let (bar_len, pips_len) = (bar.len(), pips.len());
    // No pips, no door: a bar-less lane nobody waits on must be exactly blank — no door
    // standing on its own — and a waiter-less barred one must not carry a trailing space into
    // `queue_compose`'s right-trim.
    let capacity = if pips.is_empty() {
        bar
    } else {
        format!("{bar}{door}{pips}")
    };
    let capacity_len = capacity.len();
    let (line, starts) = queue_compose(
        cols,
        [
            format!("{prefix}{name}"),
            capacity,
            width,
            held.to_string(),
            waiting.to_string(),
        ],
    );
    // `free` closes on `bar_len`, which counts the bar glyphs **and** the bar's own mark but
    // not the door; `waiting` is written from the field's **end**, so it lands right whatever
    // the bar did. A bar-less lane has `bar_len == 0`, so `held` and `free` are both empty at
    // the field's own offset and the door — whichever spelling was composed — opens it.
    let start = starts[QUEUE_CAPACITY_COL];
    let held_end = start + filled * QUEUE_CELL_HELD.len_utf8();
    let fence_start = start + bar_len;
    let fence_len = if pips_len == 0 { 0 } else { door.len() };
    let capacity = CapacityRanges {
        held: start..held_end,
        free: held_end..fence_start,
        fence: fence_start..fence_start + fence_len,
        waiting: start + capacity_len - pips_len..start + capacity_len,
    };
    (line, name_range, capacity)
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
/// Shared (`pub(crate)`) with the shell's `next_cell_fits_its_column` width-pin test too, so the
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
            let targets = model.selected_targets();
            let mut hints = group_control_hints(&targets, keys);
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
            hints
        }
        Some(Row {
            kind: RowKind::Service { .. },
            ..
        }) => {
            // The copies the row's keys reach: the one card of a single service, or every live
            // copy of a multi-copy family (ADR-0047 #8, as amended 2026-10-20). Each cell is
            // live when **any** of them can take its key — the reading a group header gives
            // its members ([`group_control_hints`]) — which for one card is exactly its own
            // per-badge gate, so a single service's footer is unchanged.
            let targets = model.selected_targets();
            let any = |pred: fn(&CardModel) -> bool| targets.iter().any(|c| pred(c));
            // A force-abandoned (poisoned) `Crashed` card refuses `s` (Decision 2); read
            // the flag off the selected card so both `control_hints` (suppress `s`) and the
            // dispatch gate (`command_for_card`) read the same source of truth.
            let poisoned = model.selected_card().is_some_and(|c| c.poisoned);
            // The footer names nothing and restates no state: the row it controls carries
            // both — its identity in the `service` cell, its state in the `State` cell — a
            // line or two above, under a selection bar that survives every shed rung, so a
            // second printing costs the line that wraps first. The arm opens flush at column
            // 0 on `s start` — four fixed cells in the `s x t r` order the operator reaches
            // for, whatever the badge is doing.
            let mut hints = control_hints(
                any(|c| c.badge.can_start() && !c.poisoned),
                any(|c| matches!(c.badge, Badge::Stopping)),
                any(|c| c.badge.can_stop()),
                keys,
            );
            // A poisoned `Crashed` card has neither a live `[s]` (control_hints dimmed it)
            // nor a live `[r]` (dimmed below); rather than leave the operator guessing at the
            // two muted slots, an inert note states why it can't be started and what lifts
            // the gate — its abandoned thread finishing — under the ✕ Crashed glyph in the key
            // column (like the orphan 🪦 marker), same wording as the info-view `Recovery`
            // row and the force-abandon modal so the surfaces agree. It stays *conditional*:
            // it is a `Note`, not a key, and it explains a state rather than holding a slot.
            if poisoned {
                hints.push(Hint::note("✕", crate::model::POISON_RECOVERY));
            }
            // Any idle service can take its run-now key (`t`), state-gated exactly like
            // `s`/`x`: live only when a run is (`can_run`, i.e. Idle), matching the
            // `run_selected` dispatch so the key is never inert when it reads live.
            hints.extend(keys.hint_gated(act::LIST_RUN, "run now", any(|c| c.badge.can_run())));
            // `r restart` dims while the card is draining (`Stopping`), so the advertised
            // weight matches the now-inert restart routing — mirrors how
            // `control_hints` dims `s`/`x`. A settled orphan keeps it live (drop). The poison
            // gate is the same one `control_hints` applies to `[s]` and `command_for_card`
            // applies to the dispatch: a force-abandoned card's restart is a daemon-side
            // no-op, so advertising it live would promise a restart that never lands. The
            // hint stays here rather than moving into `control_hints`, which returns `s`/`x`
            // and would reorder the footer to `s x r t` — the documented order is `s x t r`,
            // and `group_control_hints` mirrors it.
            hints.extend(keys.hint_gated(
                act::LIST_RESTART,
                "restart",
                any(|c| !c.poisoned && !matches!(c.badge, Badge::Stopping)),
            ));
            // `+ widen` / `- narrow` move the selected service's **queue lane**, so they are
            // gated on the selection naming one rather than on its badge: a lane-less service
            // renders both dim (the keys exist; only this instant's selection withholds them),
            // and a card on a lane keeps them live in every state — narrowing a lane a run is
            // holding is legitimate and never interrupts it. Last in the actions category, past
            // the four per-service verbs: the lane is a level up from the service.
            let on_a_lane = model.selected_card().is_some_and(|c| !c.queue.is_empty());
            hints.extend(keys.hint_gated(act::LIST_QUEUE_WIDEN, "widen", on_a_lane));
            hints.extend(keys.hint_gated(act::LIST_QUEUE_NARROW, "narrow", on_a_lane));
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
            hints
        }
    }
}

/// The `s`/`x` control cells for the selected service (ADR-0026 §key gating, as amended
/// 2026-08-12): both are **always emitted** and the gate picks their weight — an
/// inapplicable control key is rendered dim, never dropped, so the footer's shape is a
/// constant of the arm. `s start` is live only when a copy is stopped/ERR **and not
/// poisoned** — a force-abandoned (poisoned) `Crashed` card refuses a re-arm (Decision 2),
/// so its `[s]` dims to match the dispatch gate. Returns 0, 1 or 2 hints only because an
/// **unbound** action still renders nothing at all.
///
/// The `x` cell is a **single** cell for a single gesture, [`stop_cell`]: its label flips to
/// `force-stop` exactly when pressing `x` would open the force-confirm modal.
fn control_hints(can_start: bool, stopping: bool, can_stop: bool, keys: Keys<'_>) -> Vec<Hint> {
    let mut hints = Vec::new();
    hints.extend(keys.hint_gated(act::LIST_START, "start", can_start));
    hints.extend(stop_cell(stopping, can_stop, keys));
    hints
}

/// The one `x` cell, resolved against the two facts dispatch reads. A `Stop` whose selection
/// holds ≥1 `Stopping` target opens the force-confirm modal *instead of* writing a stop
/// (`crates/app/src/top.rs`, ahead of the fan-out arm), so `x` there means force-stop and
/// nothing else: the cell reads `force-stop` and is live. Otherwise it reads `stop`, live
/// exactly when the target can be stopped. One cell, one meaning — a mixed group used to
/// advertise `x stop` **and** `x force-stop` where pressing `x` could only ever force.
fn stop_cell(stopping: bool, can_stop: bool, keys: Keys<'_>) -> Option<Hint> {
    if stopping {
        keys.hint_gated(act::LIST_STOP, "force-stop", true)
    } else {
        keys.hint_gated(act::LIST_STOP, "stop", can_stop)
    }
}

/// The operator cells for a selected **group** row (ADR-0064): the group-level reading of
/// the per-service gating — the same four cells in the same order, each **live when at least
/// one member can take it** and dim otherwise, exactly as [`control_hints`] and the service
/// branch's `[t]`/`[r]` cells gate at the per-service grain. Folds the same
/// `can_start`/`can_stop`/`can_run` (and the not-`Stopping` restart) gates over
/// `members` — **including** the poison gate both `[s]` and `[r]` carry per service, so a
/// group whose only otherwise-eligible members are force-abandoned advertises neither as live
/// and never dispatches an empty batch — so the advertised group key and the fanned-out
/// dispatch ([`top_command`](crate::top)) can never drift. Order mirrors the service row:
/// `s x t r`.
fn group_control_hints(members: &[&CardModel], keys: Keys<'_>) -> Vec<Hint> {
    let mut hints = Vec::new();
    hints.extend(keys.hint_gated(
        act::LIST_START,
        "start",
        members.iter().any(|c| c.badge.can_start() && !c.poisoned),
    ));
    // A group with ≥1 member wedged in `Stopping` is the fan-out force-stop (Decision 5): the
    // confirm modal names the blast radius before `y`, and the plain stop is unreachable.
    hints.extend(stop_cell(
        members.iter().any(|c| matches!(c.badge, Badge::Stopping)),
        members.iter().any(|c| c.badge.can_stop()),
        keys,
    ));
    hints.extend(keys.hint_gated(
        act::LIST_RUN,
        "run now",
        members.iter().any(|c| c.badge.can_run()),
    ));
    hints.extend(
        keys.hint_gated(
            act::LIST_RESTART,
            "restart",
            members
                .iter()
                .any(|c| !c.poisoned && !matches!(c.badge, Badge::Stopping)),
        ),
    );
    // The lane keys are the one pair that does **not** fan out over the members: `+`/`-` act
    // on `selected_card()`, and a group header is not a card, so they are always dim here.
    // Emitted rather than dropped for the same reason every other cell on this arm is — the
    // footer's shape must not track the selection — and dim is the honest weight: the keys
    // exist, this selection cannot take them.
    hints.extend(keys.hint_gated(act::LIST_QUEUE_WIDEN, "widen", false));
    hints.extend(keys.hint_gated(act::LIST_QUEUE_NARROW, "narrow", false));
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
    use crate::keys::testkit::{assert_no_literal_key_survives, keymap_of, stock, total_rebind};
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

    /// The whole title bar rendered to plain text at a **wide** width (no shed), for
    /// `contains`/`starts_with` assertions over the joined header: prefix · skew · dot ·
    /// left-rest · pad · right — the same spans the shell paints.
    fn header_text(v: &ListView) -> String {
        let p = plan_header(&v.header, 200);
        format!(
            "{}{}{}{}{}{}",
            p.prefix,
            p.skew.unwrap_or_default(),
            p.dot,
            p.left_rest,
            " ".repeat(p.pad),
            p.right,
        )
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
    fn header_carries_identity_state_uptime_and_health() {
        // The left cluster is identity/state/uptime/health as typed data: dot + capitalized
        // state word, uptime glued to the state, and the up-down tally. All-alive ⇒ a calm
        // `2 up` with no `down`. Uptime is the shared two-unit `format_elapsed` (75s → `1m
        // 15s`), so the header carries no separate `up …` clock word.
        let m = model();
        let now = m.started + Duration::from_secs(75);
        let v = view(&m, now);
        let h = &v.header;
        assert_eq!(h.dot, '●');
        assert_eq!(h.state_word, "Running");
        assert_eq!(h.elapsed, "1m 15s");
        assert_eq!(h.status, HeaderStatus::Counts { alive: 2, total: 2 });
        assert_eq!(
            plan_header(h, 200).left_rest,
            " Running 1m 15s · 2 up",
            "state·uptime·health, no `down` when all alive",
        );
    }

    #[test]
    fn version_threads_from_the_model_onto_the_view() {
        // The header prefix version rides the model → view: `afkd top` stamps the daemon's
        // wire version onto the model, and the layout carries it verbatim for the shell.
        let mut m = model();
        m.set_version("9.9.9");
        let v = view(&m, m.started);
        assert_eq!(v.header.version, "9.9.9");
    }

    #[test]
    fn no_top_version_when_daemon_and_client_match() {
        // A local run (or a matched `afkd top`) has `version == client_version`, so the
        // layout carries no skew segment — the header stays the plain `afkd <ver>`.
        let m = model();
        let v = view(&m, m.started);
        assert_eq!(
            m.version, m.client_version,
            "the default seed is not skewed"
        );
        assert_eq!(v.header.top_version, None);
    }

    #[test]
    fn skew_carries_the_client_version_not_the_wire_version() {
        // `afkd top` stamps the daemon's wire version onto `version`; the layout surfaces
        // the skew segment as the rendering binary's **own** compile-time version (the
        // untouched `client_version`), never re-read from the wire. Pinned across both skew
        // directions — daemon behind (`0.0.1`) and daemon ahead (`9.9.9`).
        for daemon in ["9.9.9", "0.0.1"] {
            let mut m = model();
            m.set_version(daemon);
            let v = view(&m, m.started);
            assert_eq!(
                v.header.version, daemon,
                "the daemon token is the wire version"
            );
            assert_eq!(
                v.header.top_version.as_deref(),
                Some(env!("CARGO_PKG_VERSION")),
                "the skew segment is the client's own compile-time version"
            );
        }
    }

    #[test]
    fn header_health_shows_down_only_when_nonzero() {
        // up < total: crash one of the two `Starting` cards to a terminal `Crashed` state, so
        // `alive` drops to 1 while `total` stays 2 — the health slot reads `1 up · 1 down`
        // (the `is_alive` count excludes terminal badges, and `M down` renders since it is
        // nonzero).
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(v.header.status, HeaderStatus::Counts { alive: 1, total: 2 });
        assert!(
            plan_header(&v.header, 200)
                .left_rest
                .ends_with("· 1 up · 1 down"),
            "one down ⇒ `1 up · 1 down`, got {:?}",
            plan_header(&v.header, 200).left_rest,
        );

        // All alive: a one-card model with its lone service still live reads a calm `1 up`
        // with no `down` at all — the healthy case never shows a zero.
        let solo = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("solo", "Manual", false)],
        );
        let v = view(&solo, solo.started);
        assert_eq!(v.header.status, HeaderStatus::Counts { alive: 1, total: 1 });
        let left = plan_header(&v.header, 200).left_rest;
        assert!(left.ends_with("· 1 up"), "one up ⇒ `1 up`, got {left:?}");
        assert!(!left.contains("down"), "no `down` when all alive: {left:?}");
    }

    #[test]
    fn format_tokens_scales_by_magnitude() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(942), "942");
        assert_eq!(format_tokens(1_234), "1.2k");
        assert_eq!(format_tokens(12_345), "12.3k");
        assert_eq!(format_tokens(2_300_000), "2.3M");
    }

    #[test]
    fn header_shows_session_token_and_cost_total() {
        // A fresh session reads a calm zero; after agent runs it sums tokens (by
        // magnitude) and cost across services.
        let mut m = model();
        assert!(
            header_text(&view(&m, m.started)).contains("0 tok · $0.00"),
            "got {:?}",
            header_text(&view(&m, m.started)),
        );
        m.apply(
            ServiceEvent::AgentFinished {
                service: "deploy_stage".into(),
                turns: Some(2),
                tokens: Some(1_200),
                cost: Some(0.30),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::AgentFinished {
                service: "nightly_docs".into(),
                turns: Some(1),
                tokens: Some(300),
                cost: Some(0.04),
            },
            m.started,
        );
        assert!(
            header_text(&view(&m, m.started)).contains("1.5k tok · $0.34"),
            "got {:?}",
            header_text(&view(&m, m.started)),
        );
    }

    #[test]
    fn uptime_renders_two_units_and_does_not_jitter_at_the_hour_scale() {
        // Uptime reuses the shared two-unit `format_elapsed` (no fourth formatter). At the
        // days scale it reads `3d 4h`; at the hour+ scale it drops seconds, so a 1s tick
        // leaves the rendered uptime **unchanged** — the motivating jitter is gone where the
        // header lives. (The honest sub-hour scope is pinned separately below.)
        let m = model();
        let days = m.started + Duration::from_secs(3 * 86_400 + 4 * 3600 + 12 * 60);
        assert_eq!(view(&m, days).header.elapsed, "3d 4h");

        // Hours band boundary: seconds are dropped at ≥ 1h, so `9h 7m 30s` and one second
        // later both render `9h 7m` — the no-per-second-jitter guarantee.
        let hrs = m.started + Duration::from_secs(9 * 3600 + 7 * 60 + 30);
        assert_eq!(view(&m, hrs).header.elapsed, "9h 7m");
        assert_eq!(
            view(&m, hrs + Duration::from_secs(1)).header.elapsed,
            "9h 7m",
            "no per-second jitter at the hour+ scale",
        );
    }

    #[test]
    fn quitting_measures_the_drain_not_the_daemons_uptime() {
        // Only the word and the dot moved. One model, both states, one `now`: the number
        // MUST change when the state does.
        let mut m = model();
        let t0 = m.started;
        m.set_up_since(t0 - Duration::from_secs(12 * 3600 + 7 * 60));

        let running = view(&m, t0).header;
        assert_eq!(running.state_word, "Running");
        assert_eq!(running.elapsed, "12h 7m", "Running still measures up_since");

        m.begin_quitting(t0);
        // The drain is seconds old, so it reads seconds — including the honest `0s` at the
        // edge, which the header used to dodge by showing the uptime instead.
        for (after, expected) in [
            (0, "0s"),
            (3, "3s"),
            (45, "45s"),
            (90, "1m 30s"),
            (3 * 3600 + 10 * 60, "3h 10m"),
        ] {
            let h = view(&m, t0 + Duration::from_secs(after)).header;
            assert_eq!(h.state_word, "Quitting");
            assert_eq!(h.elapsed, expected, "{after}s into the drain");
        }
        // …and the daemon's uptime is nowhere on the drained header, at any of those ages.
        for after in [0, 3, 45, 90] {
            let drawn = header_text(&view(&m, t0 + Duration::from_secs(after)));
            assert!(
                !drawn.contains("12h"),
                "the uptime leaked into the drain header: {drawn:?}"
            );
        }
        // `up_since` is untouched by the drain — the two anchors stay independent.
        assert_eq!(
            m.up_since,
            t0 - Duration::from_secs(12 * 3600 + 7 * 60),
            "quitting does not disturb the uptime anchor"
        );
    }

    #[test]
    fn uptime_still_shows_seconds_below_an_hour() {
        // Honest scope: `format_elapsed` keeps seconds below 1h (the seconds/minutes bands),
        // so a `5m 30s` uptime renders exactly that — two-unit coarse, seconds still present.
        // This is asserted as **expected**, not as jitter-free: it is no worse than the
        // retired `up 5:30` clock, and the redesign's jitter fix is scoped to hours+.
        let m = model();
        let sub_hour = m.started + Duration::from_secs(5 * 60 + 30);
        assert_eq!(view(&m, sub_hour).header.elapsed, "5m 30s");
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
    fn plan_header_splits_clusters_and_measures_the_pad() {
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let h = header_fixture();
        let width = 100;
        let p = plan_header(&h, width);
        assert_eq!(p.prefix, "afkd 0.1.238 · ");
        assert_eq!(p.skew, None);
        assert_eq!(p.dot, '●');
        assert_eq!(p.left_rest, " Running 9h 7m · 11 up · 2 down");
        assert_eq!(p.right, "15.8M tok · $25.33 · 198.51.100.4:7777");
        // The pad is measured so the drawn line fills the pane exactly: prefix + dot +
        // left-rest + pad + right == width, and the clusters never abut (pad ≥ the min gap).
        let left_w = UnicodeWidthStr::width(p.prefix.as_str())
            + UnicodeWidthChar::width(p.dot).unwrap_or(0)
            + UnicodeWidthStr::width(p.left_rest.as_str());
        let right_w = UnicodeWidthStr::width(p.right.as_str());
        assert_eq!(
            left_w + p.pad + right_w,
            width,
            "the pad fills the pane exactly"
        );
        assert!(
            p.pad >= HEADER_MIN_GAP,
            "the clusters keep a ≥1 gap: {}",
            p.pad
        );
    }

    #[test]
    fn plan_header_measures_the_quitting_dot() {
        // The dot is a `char` (it is `Badge::Stopping`'s glyph while quitting), so `plan_header`
        // measures it with `UnicodeWidthChar` — this pins that the swap didn't drop the dot out
        // of the left total. Over a `Draining` fixture at a wide pane and at one narrow enough
        // to force a shed, the drawn spans still sum to exactly the pane width.
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let h = HeaderView {
            dot: Badge::Stopping.glyph(),
            state_word: "Quitting",
            status: HeaderStatus::Draining(3),
            ..header_fixture()
        };
        for width in [100, 55] {
            let p = plan_header(&h, width);
            assert_eq!(p.dot, Badge::Stopping.glyph());
            assert_eq!(p.left_rest, " Quitting 9h 7m (3 busy)");
            let total = UnicodeWidthStr::width(p.prefix.as_str())
                + UnicodeWidthChar::width(p.dot).unwrap_or(0)
                + UnicodeWidthStr::width(p.left_rest.as_str())
                + p.pad
                + UnicodeWidthStr::width(p.right.as_str());
            assert_eq!(total, width, "the measured spans fill the pane at {width}");
        }
    }

    #[test]
    fn plan_header_shows_the_target_only_when_named() {
        // A named remote endpoint is the trailing right segment; the hidden default socket
        // (`target: None`) leaves the right cluster at just `tok · cost`.
        let named = plan_header(&header_fixture(), 100);
        assert!(named.right.ends_with("· 198.51.100.4:7777"));
        let hidden = plan_header(
            &HeaderView {
                target: None,
                ..header_fixture()
            },
            100,
        );
        assert_eq!(hidden.right, "15.8M tok · $25.33");
        assert!(
            !hidden.right.contains("192.168"),
            "no endpoint in the right cluster: {:?}",
            hidden.right,
        );
    }

    #[test]
    fn plan_header_sheds_whole_segments_in_order_as_the_pane_narrows() {
        // As the pane narrows the right cluster sheds whole segments — tok → target → cost —
        // then the left tally collapses to `alive/total up`. Every survivor is a whole segment
        // (no `…`, no partial token). Widths chosen just under each ladder step's fit point.
        let h = header_fixture();

        // Wide: everything present.
        assert_eq!(
            plan_header(&h, 100).right,
            "15.8M tok · $25.33 · 198.51.100.4:7777",
        );
        // Step 1 — `tok` shed first.
        assert_eq!(plan_header(&h, 80).right, "$25.33 · 198.51.100.4:7777");
        // Step 2 — the non-default target shed next.
        assert_eq!(plan_header(&h, 60).right, "$25.33");
        // Step 3 — `cost` shed; the right cluster is now empty.
        let step3 = plan_header(&h, 50);
        assert_eq!(step3.right, "");
        assert_eq!(step3.left_rest, " Running 9h 7m · 11 up · 2 down");
        // Step 4 — the `· M down` collapses back into `alive/total up` (identity last).
        let step4 = plan_header(&h, 45);
        assert_eq!(step4.right, "");
        assert_eq!(step4.left_rest, " Running 9h 7m · 11/13 up");

        // No survivor is ever truncated mid-word at any of these widths.
        for w in [100, 80, 60, 50, 45] {
            let p = plan_header(&h, w);
            assert!(
                !p.right.contains('…'),
                "no ellipsis in the right cluster at {w}"
            );
            assert!(
                !p.left_rest.contains('…'),
                "no ellipsis in the left cluster at {w}"
            );
        }
    }

    #[test]
    fn plan_header_below_the_floor_does_not_panic() {
        // Below the shed floor (identity + state + `N up` still overflow) the line is left to
        // clip at the pane edge rather than shedding further — it must still resolve (pad 0).
        let p = plan_header(&header_fixture(), 5);
        assert_eq!(p.pad, 0, "an over-narrow pane clips rather than padding");
    }

    #[test]
    fn plan_header_keeps_the_skew_segment() {
        // A skewed `afkd top` client keeps its dim `top <client> · ` segment right after the
        // version prefix — the redesign does not drop it.
        let p = plan_header(
            &HeaderView {
                top_version: Some("0.1.239".into()),
                ..header_fixture()
            },
            120,
        );
        assert_eq!(p.prefix, "afkd 0.1.238 · ");
        assert_eq!(p.skew.as_deref(), Some("top 0.1.239 · "));
    }

    #[test]
    fn one_row_per_service_with_each_field() {
        let mut m = model();
        park(&mut m); // pin the small 🔹 (a seeded card is `Starting` → large otherwise)
        let v = view(&m, m.started);
        // Two services under one leading `📜 afkd.conf` header, so three rows: the header
        // then the two connector-indented services.
        assert_eq!(v.rows.len(), 3);
        let sr = service_rows(&v);
        // An unmarked service row reserves nothing for the reconcile marker, so the icon is
        // followed by a single space before the name.
        assert_eq!(sr[0].service, "├─ 🔹 deploy_stage");
        assert_eq!(sr[0].trigger, "Manual");
        assert_eq!(sr[1].service, "└─ 🔹 nightly_docs");
        assert_eq!(sr[1].trigger, "Every 1h");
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

    /// A post-ADR-0072 **namespaced** seed: one `afkd` namespace over three members whose
    /// qualified names all lead with `afkd::` — a plain leaf, a leaf that repeats the
    /// namespace as a substring (`afkd_selfdev`, so a sloppier "cut at the first `::`" or a
    /// `replace` would show), and a wide-unicode leaf. Expanded and parked, so the members
    /// render as small 🔹 rows under their header.
    fn namespaced() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd::self_develop", "Kanban", false),
                CardModel::seed("afkd::afkd_selfdev", "Manual", false),
                CardModel::seed("afkd::宽字符服务_夜间构建", "Every 6h", true),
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
    fn a_grouped_members_row_shows_only_its_leaf_name() {
        // Driven through the real `list_view`, so the `top_level` → `NameStyle` wiring is covered,
        // not `service_row` in isolation. The qualified name on a *rendered* surface is
        // `the_run_view_header_keeps_the_qualified_name`'s subject — no footer names a selection
        // any more.
        let m = namespaced();
        let v = view(&m, m.started);

        assert!(
            v.rows[0].service.ends_with("afkd"),
            "the header still carries the namespace: {:?}",
            v.rows[0].service
        );
        let sr = service_rows(&v);
        assert_eq!(sr.len(), 3, "all three members are visible");
        for (row, leaf) in sr
            .iter()
            .zip(["self_develop", "afkd_selfdev", "宽字符服务_夜间构建"])
        {
            assert!(
                row.service.ends_with(&format!(" {leaf}")),
                "the member cell ends with its bare leaf: {:?}",
                row.service
            );
            assert!(
                !row.service.contains("afkd::"),
                "no namespace prefix survives in the cell: {:?}",
                row.service
            );
            // The identity the rest of the app matches on is untouched.
            assert_eq!(row.name, format!("afkd::{leaf}"));
        }
    }

    #[test]
    fn a_top_level_service_renders_its_full_name() {
        // A bare, un-namespaced service has no group header above it to supply a
        // namespace, so it renders its whole name — including a long one and a wide-unicode
        // one, neither of which carries a `::` to strip — straight after its icon, the model
        // being on the flat board, which spends no top-level lead-in.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("nightly", "Every 1d", true),
                CardModel::seed(
                    "a_very_long_bare_service_name_with_no_namespace_at_all",
                    "Manual",
                    false,
                ),
                CardModel::seed("宽字符服务", "Manual", false),
            ],
        );
        park(&mut m); // empty group ⇒ top level (ADR-0072); the seed leaves it empty
        let v = view(&m, m.started);
        for (row, name) in service_rows(&v).iter().zip([
            "nightly",
            "a_very_long_bare_service_name_with_no_namespace_at_all",
            "宽字符服务",
        ]) {
            assert_eq!(
                row.service,
                format!("{DEFAULT_ICON} {}{name}", reconcile_marker(false, false)),
                "a bare service renders its whole name unchanged"
            );
            assert_eq!(row.name, name);
        }
    }

    #[test]
    fn the_run_view_header_keeps_the_qualified_name() {
        let m = namespaced();
        let header = service_row(&m, &m.cards[0], "", NameStyle::Qualified, m.started);
        assert!(
            header.service.ends_with(" afkd::self_develop"),
            "the pinned header carries the qualified name: {:?}",
            header.service
        );
        let v = view(&m, m.started);
        let list_row = service_rows(&v)
            .into_iter()
            .find(|r| r.name == "afkd::self_develop")
            .expect("the member's list row");
        assert!(
            list_row.service.ends_with(" self_develop") && !list_row.service.contains("::"),
            "the list row under the header shows only the leaf: {:?}",
            list_row.service
        );
        // The divergence is display-only: both rows carry the same identity.
        assert_eq!(header.name, list_row.name);
    }

    #[test]
    fn service_content_width_stable_across_collapse() {
        // The content-fit Service column is sized to the FULLY-EXPANDED tree, so collapsing a
        // group can't reflow it. Build one group whose members carry adversarial names — one
        // very long ASCII name and one wide-unicode (CJK, width-2 glyphs) name — so a
        // visible-only measurement would drop the widest content the instant the group folds.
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
        // One group of three; a folded group emits only its header (dropping the wide members).
        for card in &mut m.cards {
            card.group = "root.conf".to_string();
        }
        park(&mut m); // small 🔹 members (seeds are `Starting` → large diamond otherwise)
                      // Grouped view is what this measurement is about (the boot default is flat, ADR-0066
                      // amendment), and the post-`seed` stamp leaves the collapse set empty — so the group is
                      // collapsed (ADR-0066): only the header renders, so a visible-only measurement would see
                      // none of the long member names.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        let now = m.started;
        let collapsed = view(&m, now);
        assert!(
            !collapsed
                .rows
                .iter()
                .any(|r| matches!(r.kind, RowKind::Service { .. })),
            "group starts collapsed — no member rows are visible"
        );
        let w_collapsed = collapsed.service_content_width;

        // Expand it: all three members now render.
        m.select_initial(); // row 0 — the root.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
        let expanded = view(&m, now);
        assert_eq!(
            service_rows(&expanded).len(),
            3,
            "all three members are visible once expanded"
        );
        let w_expanded = expanded.service_content_width;

        // Collapse/expand does NOT change the measured content (same terminal width). Since
        // `service_col_width` is a deterministic clamp of this single scalar, an equal input
        // yields an equal column — the whole point of the fix.
        assert_eq!(w_collapsed, w_expanded);

        // The widest member's own cell width was already reserved WHILE collapsed — the
        // width holds it, so the long name fits the moment its group expands. Meaningful only
        // because the widest member is genuinely wider than the always-visible header.
        let widest_member = service_rows(&expanded)
            .iter()
            .map(|r| crate::shell::service_cell_content_width(r))
            .max()
            .unwrap();
        let header_w = crate::shell::service_cell_content_width(&collapsed.rows[0]);
        assert!(
            widest_member > header_w,
            "the long member ({widest_member}) outweighs the header ({header_w})"
        );
        assert!(
            w_collapsed >= widest_member,
            "the collapsed width ({w_collapsed}) already reserved the widest member ({widest_member})"
        );
    }

    /// The short-named `Busy` card of [`a_busy_card_beside_a_long_quiet_one`] — the whole
    /// lensed board, and the narrow measurement a lens-reading column would collapse to.
    const LENS_BUSY: &str = "lunchbox::vakt";
    /// Its long, wide-unicode `Idle` group-mate: the widest Service cell on the board, and
    /// the one the lens hides.
    const LENS_QUIET: &str = "lunchbox::reports_📈_début_för_långa_abonnemang_宽字符";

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
    fn service_content_width_stable_across_the_busy_lens() {
        // The twin of `service_content_width_stable_across_collapse` on the other filter axis:
        // the content-fit Service column is measured over the NEEDLE axis alone, so neither `b`
        // nor a service going busy/quiet under the lens can reflow the table. Both board
        // shapes, because the measurement follows the view flag.
        use crate::model::UiIntent;
        for grouped in [false, true] {
            let mut m = a_busy_card_beside_a_long_quiet_one();
            if grouped {
                enter_grouped(&mut m);
            }
            let now = m.started;
            let whole = view(&m, now);
            let cell = |v: &ListView, name: &str| {
                crate::shell::service_cell_content_width(
                    service_rows(v)
                        .into_iter()
                        .find(|r| r.name == name)
                        .unwrap_or_else(|| panic!("{name} renders (grouped={grouped})")),
                )
            };

            // Vacuity guard, as the collapse twin has: the long name genuinely belongs to the
            // card the lens HIDES, so the equality below reads the fix rather than a fixture
            // whose two names happen to measure the same.
            let (quiet_w, busy_w) = (cell(&whole, LENS_QUIET), cell(&whole, LENS_BUSY));
            assert!(
                quiet_w > busy_w,
                "the quiet card carries the wider cell ({quiet_w} vs {busy_w}, grouped={grouped})"
            );

            let unlensed = whole.service_content_width;
            m.apply_intent(UiIntent::FilterBusyToggle);
            let lensed = view(&m, now);
            assert_eq!(
                service_rows(&lensed).len(),
                1,
                "the lens really does hide the long name (grouped={grouped})"
            );
            // The measured scalar is unmoved, so `service_col_width` — a deterministic
            // clamp of this one input — hands the shell the identical column.
            assert_eq!(
                lensed.service_content_width, unlensed,
                "the lens does not reflow the Service column (grouped={grouped})"
            );
            // The measured set is a superset of the rendered one, so nothing on the
            // lensed board is measured short and no name that fit un-lensed can clip.
            assert!(
                lensed.service_content_width >= widest_cell(&lensed.rows),
                "the lensed rows all fit the measured width (grouped={grouped})"
            );

            // The measurement reads no badge state at all. With the lens still on, empty
            // the lensed board…
            for card in &mut m.cards {
                card.badge = Badge::Idle;
            }
            let empty = view(&m, now);
            assert!(
                empty.rows.is_empty(),
                "every card quiet leaves the lensed board bare (grouped={grouped})"
            );
            assert_eq!(
                empty.service_content_width, unlensed,
                "an empty lensed board still measures the whole tree (grouped={grouped})"
            );
            // …then flip the badges the other way round: the long-named card is now the only
            // survivor, the short one is hidden. Still the same width.
            m.cards[0].badge = Badge::Idle;
            m.cards[1].badge = Badge::Busy;
            let flipped = view(&m, now);
            assert_eq!(
                service_rows(&flipped)
                    .first()
                    .map(|r| r.name.as_str())
                    .unwrap_or_default(),
                LENS_QUIET,
                "the flip really did swap which card survives (grouped={grouped})"
            );
            assert_eq!(
                flipped.service_content_width, unlensed,
                "which card is busy is not an input to the width (grouped={grouped})"
            );

            // And dropping the lens lands back where it started — `b` twice is a no-op.
            m.apply_intent(UiIntent::FilterBusyToggle);
            assert_eq!(view(&m, now).service_content_width, unlensed);
        }
    }

    #[test]
    fn service_content_width_still_follows_the_needle() {
        // `/` is a sustained, operator-chosen narrowing and
        // keeps resizing the column exactly as it does today — this change froze the column
        // against the lens, not against the needle. Clearing the needle restores the width.
        use crate::model::UiIntent;
        for grouped in [false, true] {
            let mut m = a_busy_card_beside_a_long_quiet_one();
            if grouped {
                enter_grouped(&mut m);
            }
            let now = m.started;
            let whole = view(&m, now).service_content_width;

            m.apply_intent(UiIntent::FilterBegin);
            for c in "vakt".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            let needled = view(&m, now);
            assert_eq!(
                service_rows(&needled)
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>(),
                [LENS_BUSY],
                "the needle keeps the short name alone (grouped={grouped})"
            );
            assert!(
                needled.service_content_width < whole,
                "the needle still narrows the column ({} vs {whole}, grouped={grouped})",
                needled.service_content_width
            );

            m.apply_intent(UiIntent::FilterClear);
            assert_eq!(
                view(&m, now).service_content_width,
                whole,
                "and clearing it puts the board back (grouped={grouped})"
            );
        }
    }

    #[test]
    fn group_rows_carry_chevron_icon_and_name() {
        // Two file-derived groups in first-member order, each leading its Service cell
        // with the chevron in front of the `icon name`, and nothing after it; the Trigger cell
        // is empty (a group has no trigger); the members render `├─`/`└─` connectors.
        let mut m = grouped();
        park(&mut m); // pin the small 🔹 members (seeded cards are `Starting` → large otherwise)
        let v = view(&m, m.started);
        assert_eq!(v.rows.len(), 5);

        // web.conf header + its two members.
        assert_eq!(v.rows[0].service, "⊟ 📜 web.conf");
        assert!(v.rows[0].trigger.is_empty());
        assert!(matches!(
            v.rows[0].kind,
            RowKind::Group {
                collapsed: false,
                ..
            }
        ));
        // Unmarked members put one space between the 🔹 and the name — no marker slot.
        assert_eq!(v.rows[1].service, "├─ 🔹 s1");
        assert_eq!(v.rows[2].service, "└─ 🔹 s2");

        // workers.conf header + its lone member — a one-member group reads the same as any other.
        assert_eq!(v.rows[3].service, "⊟ 📜 workers.conf");
        assert!(v.rows[3].trigger.is_empty());
        assert_eq!(v.rows[4].service, "└─ 🔹 s3");
    }

    #[test]
    fn a_member_name_sits_right_of_its_group_name() {
        // The bug this whole card fixes: without a service icon the connector's indent is
        // exactly cancelled by the group's icon, so member and group names share a column and
        // the tree reads flat. The service icon pushes the member name past the group name.
        // Group cell `⊟ 📜 web.conf`: chevron+space (2) + 📜 (2) + space (1) ⇒ name at col 5.
        // Member cell `├─ 🔹 s1`: connector `├─ ` (3) + 🔹 (2) + space (1) ⇒ name at col 6.
        use unicode_width::UnicodeWidthStr;
        let m = grouped();
        let v = view(&m, m.started);
        // The display column each name begins at = the width of everything before it, so locate
        // the name in the cell rather than assume where its prefix ends.
        let name_col = |cell: &str, name: &str| {
            let at = cell.find(name).expect("cell contains the name");
            UnicodeWidthStr::width(&cell[..at])
        };
        let group_name_col = name_col(&v.rows[0].service, "web.conf");
        let member_name_col = name_col(&v.rows[1].service, "s1");
        assert_eq!(group_name_col, 5, "group name lands at col 5");
        assert_eq!(member_name_col, 6, "member name lands at col 6");
        assert!(
            member_name_col > group_name_col,
            "the member name sits right of its group's name (the tree indents)",
        );
    }

    #[test]
    fn default_icon_carries_health_and_activity_as_a_2x2() {
        // AC: a default-icon service's diamond encodes health × activity as the full 2×2 —
        // 🔹 parked+clean, 🔸 parked+failed, 🔷 executing+clean, 🔶 executing+failed — and shrinks
        // back when parked. A draining `Stopping` service stays large the whole time (its cleanup
        // executes), whether or not a run is still in flight, twin of `Starting`. A custom icon
        // never flips or resizes in any state. Drive it over the real grouped tree so each glyph
        // rides the actual service cell the list renders.
        let mut m = grouped();
        // Mirror the wire: a current daemon resolves an omitted `icon` to the literal 🔹
        // (config layer), so s1 (web.conf) arrives carrying `DEFAULT_ICON`, not an empty string.
        // s2 (web.conf) is left blank to also cover the older-daemon empty-value path. s3
        // (workers.conf) gets a custom icon to prove the custom arm never flips or resizes.
        m.cards[0].icon = DEFAULT_ICON.to_string();
        m.cards[2].icon = String::new();
        m.cards[1].icon = "🤖".to_string();

        // Locate cards by name so the assertions don't hinge on tree row order.
        let cell = |v: &ListView, name: &str| -> String {
            service_rows(v)
                .into_iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("service {name} rendered"))
                .service
                .clone()
        };
        // The cell carries exactly one status glyph, and it is `want` — none of the other four
        // (the ▪️ switched-off square scans alongside the diamonds, so it can't leak in either).
        let assert_only = |v: &ListView, name: &str, want: &str| {
            let c = cell(v, name);
            for icon in [
                DEFAULT_ICON,
                WARN_ICON,
                EXEC_ICON,
                EXEC_WARN_ICON,
                STOPPED_ICON,
            ] {
                let n = c.matches(icon).count();
                let expect = if icon == want { 1 } else { 0 };
                assert_eq!(n, expect, "{name}: {icon} count in {c:?}");
            }
        };
        // Set s1's (activity, health): parked = Idle + no in-flight, executing = Busy + in-flight.
        // The health axis the icon reads is the per-arm `faulted_since_arm` flag (not the
        // cumulative `fail` counter, which the info view reports), so drive that.
        let park_s1 = |m: &mut DashboardModel, faulted: bool| {
            m.cards[0].badge = Badge::Idle;
            m.cards[0].in_flight_since = None;
            m.cards[0].faulted_since_arm = faulted;
        };
        let run_s1 = |m: &mut DashboardModel, faulted: bool| {
            m.cards[0].badge = Badge::Busy;
            m.cards[0].in_flight_since = Some(m.started);
            m.cards[0].faulted_since_arm = faulted;
        };

        // The full 2×2 on the default-iconed s1.
        park_s1(&mut m, false);
        assert_only(&view(&m, m.started), "s1", DEFAULT_ICON); // 🔹 parked, clean
        park_s1(&mut m, true);
        assert_only(&view(&m, m.started), "s1", WARN_ICON); // 🔸 parked, failed
        run_s1(&mut m, false);
        assert_only(&view(&m, m.started), "s1", EXEC_ICON); // 🔷 executing, clean
        run_s1(&mut m, true);
        assert_only(&view(&m, m.started), "s1", EXEC_WARN_ICON); // 🔶 executing, failed

        // Drain stays large throughout, symmetric with Starting: Stopping executes its cleanup
        // whether or not a run is still mid-flight, so both the live-run and settled legs keep
        // the large diamond — clean (🔷) or, with a failed run, the large warn (🔶).
        m.cards[0].badge = Badge::Stopping;
        m.cards[0].in_flight_since = Some(m.started);
        m.cards[0].faulted_since_arm = false;
        assert_only(&view(&m, m.started), "s1", EXEC_ICON); // drain, run live ⇒ large
        m.cards[0].in_flight_since = None;
        assert_only(&view(&m, m.started), "s1", EXEC_ICON); // settling drain ⇒ still large
        m.cards[0].faulted_since_arm = true;
        assert_only(&view(&m, m.started), "s1", EXEC_WARN_ICON); // troubled settling drain ⇒ large warn
        m.cards[0].faulted_since_arm = false; // reset so the crash leg below starts clean

        // The crash leg of the health axis: a crash is not a run failure (`fail` stays 0), yet the
        // terminal `Crashed` fault must still colour the diamond orange. Drive the *real* crash and
        // re-arm folds so the badge transition — not a hand-set field — flips the glyph.
        m.apply(
            crate::event::ServiceEvent::Crashed {
                service: "s1".into(),
                reason: "init failed: boom".into(),
                poisoned: false,
            },
            m.started,
        );
        assert_eq!(
            m.cards[0].fail, 0,
            "a crash is not a run failure — fail stays 0"
        );
        assert_only(&view(&m, m.started), "s1", WARN_ICON); // 🔸 parked, crashed (fail == 0)
                                                            // A restart re-arms the crashed service: badge leaves `Crashed`, so the orange clears.
        m.apply(
            crate::event::ServiceEvent::Armed {
                service: "s1".into(),
            },
            m.started,
        );
        assert_only(&view(&m, m.started), "s1", DEFAULT_ICON); // 🔹 recovered ⇒ small blue

        // The fail-counter leg of the health axis: a failed run lights the diamond orange, and a
        // restart (re-arm) must clear it back to 🔹 — the leg the info view's cumulative `fail`
        // must **not** reset with. Drive the *real* `RunStarted`→`RunFailed` fold so the flag
        // flips through the production mutation path, not a hand-set field.
        m.apply(
            crate::event::ServiceEvent::RunStarted {
                service: "s1".into(),
            },
            m.started,
        );
        m.apply(
            crate::event::ServiceEvent::RunFailed {
                service: "s1".into(),
                reason: "boom".into(),
                elapsed: Duration::from_millis(7),
            },
            m.started,
        );
        assert!(
            m.cards[0].faulted_since_arm,
            "a failed run arms the per-arm warning signal"
        );
        assert_only(&view(&m, m.started), "s1", WARN_ICON); // 🔸 parked, failed run
                                                            // The restart re-arms: the per-arm signal clears, so the icon reverts to 🔹 even though
                                                            // the cumulative `fail` stays 1 (the info view keeps that truthful — asserted separately).
        m.apply(
            crate::event::ServiceEvent::Armed {
                service: "s1".into(),
            },
            m.started,
        );
        assert!(
            !m.cards[0].faulted_since_arm,
            "the re-arm clears the per-arm warning signal"
        );
        assert_eq!(
            m.cards[0].fail, 1,
            "the cumulative fail counter survives restart"
        );
        assert_only(&view(&m, m.started), "s1", DEFAULT_ICON); // 🔹 restarted ⇒ small blue

        // The clean default-icon s2 is a parked control — unaffected by s1's churn.
        m.cards[2].badge = Badge::Idle; // park it (a bare seed is `Starting` → large)
        assert_only(&view(&m, m.started), "s2", DEFAULT_ICON);

        // The custom-icon s3 keeps 🤖 across every activity × health combination — the operator's
        // glyph is never repainted (color axis) nor resized (activity axis).
        // The health slot is the per-arm `faulted_since_arm` flag the icon reads (a `true` on the
        // troubled rows keeps this loop exercising the "troubled + custom icon" condition it pins).
        for (badge, in_flight, faulted) in [
            (Badge::Idle, None, false),
            (Badge::Idle, None, true),
            (Badge::Busy, Some(m.started), false),
            (Badge::Busy, Some(m.started), true),
            (Badge::Stopping, Some(m.started), false),
            (Badge::Crashed, None, false), // the crash leg is gated behind the default-icon `if` too
            (Badge::Stopped, None, false), // …and so is the switched-off leg (AC: custom wins)
        ] {
            m.cards[1].badge = badge;
            m.cards[1].in_flight_since = in_flight;
            m.cards[1].faulted_since_arm = faulted;
            let c = cell(&view(&m, m.started), "s3");
            assert!(c.contains("🤖"), "s3 keeps its custom icon, got {c:?}");
            for icon in [
                DEFAULT_ICON,
                WARN_ICON,
                EXEC_ICON,
                EXEC_WARN_ICON,
                STOPPED_ICON,
            ] {
                assert!(
                    !c.contains(icon),
                    "s3 never wears a status glyph, got {c:?}"
                );
            }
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
    fn a_stopped_service_wears_the_off_square_not_the_idle_diamond() {
        // AC: off reads as off. A stopped service renders ▪️ where an armed, idle one renders 🔹,
        // so the two are asserted *different* on the same card rather than in isolation — while
        // the neighbouring facts keep their own glyphs: a draining `Stopping` service is still
        // executing (🔷, live run or settling), a crash is breakage not off-ness (🔸), and a
        // stopped service that faulted since it armed keeps its alarm (🔸 — trouble outranks
        // off). Driven through the real stop folds (`Stopping` → `Paused{paused:true}`, the
        // optimistic edge plus the engine's settle) over the namespaced tree, so each glyph
        // rides the service cell the list actually renders — including the wide-CJK row.
        let mut m = namespaced();
        let clean = "afkd::self_develop";
        let faulty = "afkd::afkd_selfdev";
        let wide = "afkd::宽字符服务_夜间构建";
        let fold = |m: &mut DashboardModel, ev: ServiceEvent| m.apply(ev, m.started);

        // Armed ⇒ 🔹, then stopped ⇒ ▪️: the same card, the two states now distinguishable.
        fold(
            &mut m,
            ServiceEvent::Armed {
                service: clean.into(),
            },
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), clean),
            DEFAULT_ICON,
            "an armed, idle service is still 🔹"
        );
        fold(
            &mut m,
            ServiceEvent::Stopping {
                service: clean.into(),
            },
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), clean),
            EXEC_ICON,
            "a settling drain is still executing its cleanup — 🔷, not ▪️"
        );
        fold(
            &mut m,
            ServiceEvent::Paused {
                service: clean.into(),
                paused: true,
            },
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), clean),
            STOPPED_ICON,
            "a stopped service wears the switched-off square"
        );
        assert_ne!(
            only_glyph(&view(&m, m.started), clean),
            DEFAULT_ICON,
            "…and no longer looks like the armed, idle service it was one fold ago"
        );

        // The other drain leg on the wide-CJK row: a run still in flight when the stop lands
        // keeps the large diamond for the whole drain, and only settles to ▪️ once it is over.
        for ev in [
            ServiceEvent::Armed {
                service: wide.into(),
            },
            ServiceEvent::RunStarted {
                service: wide.into(),
            },
        ] {
            fold(&mut m, ev);
        }
        assert_eq!(only_glyph(&view(&m, m.started), wide), EXEC_ICON);
        fold(
            &mut m,
            ServiceEvent::Stopping {
                service: wide.into(),
            },
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), wide),
            EXEC_ICON,
            "a drain with a live run is 🔷 until it ends — the icon must not claim the work is over"
        );
        for ev in [
            ServiceEvent::RunOk {
                service: wide.into(),
                elapsed: Duration::from_millis(1200),
            },
            ServiceEvent::Paused {
                service: wide.into(),
                paused: true,
            },
        ] {
            fold(&mut m, ev);
        }
        assert_eq!(only_glyph(&view(&m, m.started), wide), STOPPED_ICON);

        // Stopped **and** faulted since its arm: 🔸 wins. The decision, named: a fault outranks
        // off — the alarm is not swallowed by the receding square, because the orange is the only
        // left-edge cue trouble has, while off-ness is also spelled by the `Stopped` state word
        // and the blank `Next Run`.
        for ev in [
            ServiceEvent::Armed {
                service: faulty.into(),
            },
            ServiceEvent::RunStarted {
                service: faulty.into(),
            },
            ServiceEvent::RunFailed {
                service: faulty.into(),
                reason: "boom".into(),
                elapsed: Duration::from_millis(7),
            },
        ] {
            fold(&mut m, ev);
        }
        assert_eq!(only_glyph(&view(&m, m.started), faulty), WARN_ICON);
        for ev in [
            ServiceEvent::Stopping {
                service: faulty.into(),
            },
            ServiceEvent::Paused {
                service: faulty.into(),
                paused: true,
            },
        ] {
            fold(&mut m, ev);
        }
        assert!(
            m.cards
                .iter()
                .any(|c| c.name == faulty && c.badge == Badge::Stopped && c.faulted_since_arm),
            "the fixture really is stopped *and* faulted",
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), faulty),
            WARN_ICON,
            "a fault outranks off — the alarm is not swallowed by the receding square",
        );

        // A crash is breakage, not off-ness: it keeps 🔸. The operator acts differently on the
        // two, so the icon must not conflate them.
        fold(
            &mut m,
            ServiceEvent::Crashed {
                service: clean.into(),
                reason: "init failed: boom".into(),
                poisoned: false,
            },
        );
        let crashed = only_glyph(&view(&m, m.started), clean);
        assert_eq!(crashed, WARN_ICON, "a crashed service reads as broken");
        assert_ne!(crashed, STOPPED_ICON, "…not as switched off");
    }

    #[test]
    fn the_off_square_reaches_every_service_surface() {
        // Both default-icon spellings are covered: the literal 🔹 a current daemon sends, and the
        // older daemon's blank wire value.
        let mut m = namespaced();
        m.cards[0].icon = DEFAULT_ICON.to_string(); // a current daemon resolves the default
        m.cards[2].icon = String::new(); // an older daemon's `#[serde(default)]` blank
        for name in ["afkd::self_develop", "afkd::宽字符服务_夜间构建"] {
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
            only_glyph(&view(&m, m.started), "afkd::self_develop"),
            STOPPED_ICON,
            "the resolved-🔹 card stops to ▪️"
        );
        assert_eq!(
            only_glyph(&view(&m, m.started), "afkd::宽字符服务_夜间构建"),
            STOPPED_ICON,
            "the blank-icon card stops to ▪️ through the same fallback"
        );
        // The armed, idle sibling on the same board still wears 🔹 — the column now answers
        // "is anything switched off?" precisely because the two differ.
        assert_eq!(
            only_glyph(&view(&m, m.started), "afkd::afkd_selfdev"),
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
        assert_eq!(only_glyph(&flat, "afkd::self_develop"), STOPPED_ICON);
        assert_eq!(only_glyph(&flat, "afkd::宽字符服务_夜间构建"), STOPPED_ICON);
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
            // `split_header_row_equals_the_list_row_for_the_same_service`).
            assert_eq!(only_glyph(&view(&m, m.started), &card.name), STOPPED_ICON);
        }
    }

    #[test]
    fn stopping_a_service_moves_no_column() {
        // ▪️ is the same 2-cell width class as 🔹, so switching a service off must not
        // reflow anything — not the content-fit `Service` column, not any row's measured cell,
        // and not the peek gutter's reserved advance (which hangs the `▏` body bar off the
        // parent icon's last cell). Snapshot all three over a *peeked* card carrying adversarial
        // peek content (wide-CJK label, long detail), stop it through the real folds, and assert
        // every measurement is identical.
        use unicode_width::UnicodeWidthStr;
        let mut m = peeked_service_detail(
            "日本語のラベル",
            "/home/marisa/Projects/afkd/crates/tui/src/layout.rs --check --very-long-flag",
        );
        park(&mut m); // a bare seed is `Starting` (large 🔷); this test is about the parked pair
                      // (column width, per-row cell widths, the peek bar's display column)
        let measure = |m: &DashboardModel| -> (u16, Vec<u16>, usize) {
            let v = list_view_stock(m, m.started);
            let bar = v
                .rows
                .iter()
                .find(|r| matches!(r.kind, RowKind::Peek { .. }))
                .expect("the peek row renders");
            let bar_col = UnicodeWidthStr::width(
                &bar.service[..bar
                    .service
                    .find('▏')
                    .expect("the peek carries its body bar")],
            );
            (
                v.service_content_width,
                v.rows
                    .iter()
                    .map(crate::shell::service_cell_content_width)
                    .collect(),
                bar_col,
            )
        };
        let before = measure(&m);
        assert_eq!(
            only_glyph(&list_view_stock(&m, m.started), "svc"),
            DEFAULT_ICON,
            "the fixture starts armed and idle"
        );
        for ev in [
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: true,
            },
        ] {
            m.apply(ev, m.started);
        }
        assert_eq!(
            only_glyph(&list_view_stock(&m, m.started), "svc"),
            STOPPED_ICON,
            "…and really did stop"
        );
        assert_eq!(
            measure(&m),
            before,
            "stopping a service moves no column: the ▪️ has the 🔹's advance",
        );
    }

    #[test]
    fn every_status_glyph_measures_two_cells() {
        // AC: the size/color/shape flips must not shift column-width math — 🔹🔸🔷🔶 and the ▪️
        // switched-off square are all the same 2-cell emoji width class, so a member's name lands
        // at display column 6 whichever the card wears (mirroring
        // `a_member_name_sits_right_of_its_group_name`, which pins the clean 🔹 case). A future
        // glyph swap that changed width would silently reflow `service_col_width` and the whole
        // tree.
        use unicode_width::UnicodeWidthStr;
        // The switched-off square is the one glyph here that is width-2 by *emoji presentation*
        // rather than by its base code point's width class, so pin that directly: if a future edit
        // drops the VS16, this fires first…
        assert_eq!(
            UnicodeWidthStr::width(STOPPED_ICON),
            2,
            "the switched-off square holds the diamonds' width class via its VS16 sequence",
        );
        // …and this is why it matters — bare U+25AA is `East_Asian_Width=Ambiguous`, one cell, which
        // would reflow `service_col_width` and the peek gutter the moment the selector went missing.
        assert_eq!(
            UnicodeWidthStr::width("\u{25AA}"),
            1,
            "the bare small square measures 1 — the variation selector is load-bearing",
        );
        // (badge, in-flight, faulted_since_arm) → the glyph it renders, one per 2×2 cell plus the
        // stopped refinement — the health slot drives the per-arm flag the icon reads, not the
        // cumulative `fail` counter.
        let cases = [
            (Badge::Idle, false, false, DEFAULT_ICON),
            (Badge::Idle, false, true, WARN_ICON),
            (Badge::Busy, true, false, EXEC_ICON),
            (Badge::Busy, true, true, EXEC_WARN_ICON),
            (Badge::Stopped, false, false, STOPPED_ICON),
        ];
        for (badge, in_flight, faulted, want) in cases {
            let mut m = grouped();
            m.cards[0].badge = badge;
            m.cards[0].in_flight_since = in_flight.then_some(m.started);
            m.cards[0].faulted_since_arm = faulted;
            let v = view(&m, m.started);
            let s1 = service_rows(&v)
                .into_iter()
                .find(|r| r.name == "s1")
                .expect("s1 rendered");
            assert!(
                s1.service.contains(want),
                "s1 wears {want}, got {:?}",
                s1.service
            );
            let prefix = s1
                .service
                .strip_suffix("s1")
                .expect("cell ends with the name");
            assert_eq!(
                UnicodeWidthStr::width(prefix),
                6,
                "a {want} member name still lands at col 6 — every status glyph measures 2 cells",
            );
        }
    }

    #[test]
    fn reconcile_markers_measure_the_same_width() {
        // Nothing reserves a marker column any more (an unmarked row emits nothing), so the
        // invariant that still has consequences is the two *real* markers agreeing with each
        // other: an orphan row and a stale row must shift their name by the same amount. A future
        // glyph swap that changed width (e.g. a bare `🕸` without VS16, or the 💀/🕯️ fallbacks
        // one-sidedly) fails here loudly, before the two marked rows silently disagree.
        use unicode_width::UnicodeWidthStr;
        assert_eq!(
            UnicodeWidthStr::width(ORPHAN_MARKER),
            UnicodeWidthStr::width(STALE_MARKER),
            "{ORPHAN_MARKER:?} and {STALE_MARKER:?} shift their row's name equally",
        );
        // `reconcile_marker` selects the glyph (orphan wins the tie), else emits nothing.
        assert_eq!(reconcile_marker(true, false), ORPHAN_MARKER);
        assert_eq!(reconcile_marker(false, true), STALE_MARKER);
        assert_eq!(
            reconcile_marker(true, true),
            ORPHAN_MARKER,
            "orphan wins the tie"
        );
        assert_eq!(
            reconcile_marker(false, false),
            "",
            "an unmarked row reserves no marker column",
        );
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
                CardModel::seed("afkd::宽字符服务_夜间构建", "Every 6h", true),
                CardModel::seed(
                    "afkd::a_very_long_leaf_name_that_outruns_the_service_column",
                    "Filesystem",
                    false,
                ),
                CardModel::seed("afkd::afkd_selfdev", "Kanban", false),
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

        // The same shared seam with an empty connector
        // and the *qualified* name, for both markers. (That the header equals the list row is
        // pinned by `split_header_row_equals_the_list_row_for_the_same_service`.)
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
    fn badge_elapsed_reads_each_badges_own_clock() {
        // The badge elapsed rides three states, each off its own clock (the layout gate):
        // a live `▶ Busy` run shows the *run* age (`in_flight_since`), a transitional
        // `Starting`/`Stopping` shows its *dwell* time in that state (`state_entered_at`),
        // and every other badge carries none. Over one card walked across the states, assert
        // the value comes from the right clock — including a `Stopping` whose `in_flight_since`
        // is cleared (a settling drain) that still shows a dwell elapsed, which the Busy clock
        // could never produce (source is genuinely distinct, not coincidentally shadowed).
        let now = Instant::now();
        let dwell = Duration::from_secs(5 * 60 + 2); // 5m 2s in the state
        let run = Duration::from_secs(42); // 42s of a live run
        let entered = now - dwell;
        let started = now - run;
        let want_dwell = Some(format_elapsed(dwell)); // "5m 2s"
        let want_run = Some(format_elapsed(run)); // "42s"
        let mut m = model();
        // (badge, in_flight_since, state_entered_at, expected badge elapsed).
        for (badge, in_flight, state_at, want) in [
            (Badge::Busy, Some(started), Some(entered), want_run.clone()), // run age, not dwell
            (Badge::Starting, None, Some(entered), want_dwell.clone()),    // dwell, no run clock
            (
                Badge::Stopping,
                Some(started),
                Some(entered),
                want_dwell.clone(),
            ), // dwell, not run
            (Badge::Stopping, None, Some(entered), want_dwell.clone()), // settling drain: dwell survives a cleared run clock
            (Badge::Idle, None, Some(entered), None),                   // no composite
            (Badge::Stopped, None, Some(entered), None),
            (Badge::Crashed, None, Some(entered), None),
        ] {
            m.cards[0].badge = badge;
            m.cards[0].in_flight_since = in_flight;
            m.cards[0].state_entered_at = state_at;
            let v = view(&m, now);
            let row = service_rows(&v)[0];
            assert_eq!(
                elapsed_of(row),
                want,
                "{badge:?} (in_flight={in_flight:?}) badge elapsed",
            );
        }
    }

    #[test]
    fn a_back_dated_state_anchor_renders_an_hour_scale_badge_elapsed() {
        // The render half of the `state_ms` fix: a card whose state anchor was back-dated from
        // the attach snapshot (a service that had been draining for 1h 53m before `top`
        // connected — what a client sees that attaches late) renders that whole dwell in
        // the badge cell, not the seconds-scale value an attach-instant anchor produces. `now`
        // is projected *forward* from the anchor rather than subtracted from `Instant::now()`,
        // so the hour-scale dwell is representable on any machine's monotonic clock.
        let entered = Instant::now();
        let dwell = Duration::from_secs(6_780); // 1h 53m, the observed drain
        let now = entered + dwell;
        let mut m = model();
        m.cards[0].state_entered_at = Some(entered);
        for badge in [Badge::Stopping, Badge::Starting] {
            m.cards[0].badge = badge;
            m.cards[0].in_flight_since = None;
            let v = view(&m, now);
            let row = service_rows(&v)[0];
            assert_eq!(
                elapsed_of(row).as_deref(),
                Some("1h 53m"),
                "{badge:?} renders the true pre-attach dwell",
            );
        }
        // The attach-instant anchor is what the bug rendered: seconds, counting from zero.
        m.cards[0].badge = Badge::Stopping;
        m.cards[0].state_entered_at = Some(now);
        let v = view(&m, now + Duration::from_secs(1));
        assert_eq!(
            elapsed_of(service_rows(&v)[0]).as_deref(),
            Some("1s"),
            "the pre-fix anchor is what a seconds-scale badge elapsed looks like",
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
    fn badge_elapsed_ticks_off_the_render_clock() {
        // The dwell elapsed advances with the front-end clock (the 1 Hz heartbeat feeds a fresh
        // `now`), exactly like the Busy run age — nav does not advance it, only a new `now` does.
        // Feed the same `Stopping` card two render clocks 5s apart and watch its elapsed climb.
        let mut m = model();
        m.cards[0].badge = Badge::Stopping;
        m.cards[0].in_flight_since = None;
        let entered = Instant::now();
        m.cards[0].state_entered_at = Some(entered);
        let at = |d: Duration| {
            let v = view(&m, entered + d);
            elapsed_of(service_rows(&v)[0])
        };
        assert_eq!(at(Duration::from_secs(8)), Some("8s".to_string()));
        assert_eq!(at(Duration::from_secs(75)), Some("1m 15s".to_string()));
    }

    #[test]
    fn group_icon_is_scroll_for_conf_and_package_otherwise() {
        // A file-derived group (`.conf` suffix) renders 📜; a custom group renders 📦.
        // An empty-group (bare, un-namespaced) card produces NO group cell — it is a top-level row
        // (ADR-0066 amendment), so only the two real groups appear as headers.
        let mut m = grouped();
        m.cards[1].group = "selfdev".to_string(); // s3 → a custom group name
        m.cards.push(CardModel::seed("loose", "Manual", false)); // empty group ⇒ top level
                                                                 // Collapse web.conf so both headers read the collapsed chevron uniformly (renaming
                                                                 // s3's group to the fresh `selfdev` already leaves it collapsed by default) — this
                                                                 // test is about the icon, not the collapse state.
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        m.apply_intent(crate::model::UiIntent::GroupCollapse);
        let v = view(&m, m.started);
        let group_cells: Vec<&str> = v
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Group { .. }))
            .map(|r| r.service.as_str())
            .collect();
        // Both are **collapsed**, and neither spells a count: the drop is unconditional, so a
        // collapsed header says what it hides through its rollup cells — and, on expand, its
        // member rows.
        assert_eq!(group_cells, ["⊞ 📜 web.conf", "⊞ 📦 selfdev"]);
    }

    #[test]
    fn top_level_row_icon_aligns_under_the_group_header_icon() {
        // ADR-0066 amendment: an un-namespaced card renders as a peer of the group headers, so its
        // icon shares the group-icon column — no `├─`/`└─` connector, but the chevron lead-in's
        // width spent as blank. A grouped member stays one step in at its 3-cell connector, so
        // the hierarchy reads top column → nested. Its row kind stays `Service`, so it takes the
        // service footer, not the group one.
        use unicode_width::UnicodeWidthStr;
        // The display column an icon starts at, measured off the rendered prefix — never a
        // hand-counted number, so the assertions below can't drift from the consts.
        fn icon_col(service: &str, icon: &str) -> usize {
            let byte = service.find(icon).expect("the row carries its icon");
            UnicodeWidthStr::width(&service[..byte])
        }
        let mut m = grouped();
        // A wide-CJK name: the indent is a *prefix* width, so a name whose own cells are double
        // width must not perturb it.
        m.cards
            .push(CardModel::seed("日本語ジョブ", "Manual", false)); // top level
        park(&mut m); // pin the small 🔹 (a seeded card is `Starting` → large otherwise)
        let v = view(&m, m.started);
        let top = v.rows.last().expect("a last row");
        // The indent, the icon, then a single space before the name.
        assert_eq!(
            top.service,
            format!("{TREE_TOP_LEVEL_INDENT}🔹 日本語ジョブ")
        );
        assert!(matches!(top.kind, RowKind::Service { .. }));
        // No connector was borrowed to make the indent — a top-level row is not a member.
        assert!(!top.service.contains(TREE_CONNECTOR_MID));
        assert!(!top.service.contains(TREE_CONNECTOR_LAST));
        // The claim: group folder and ungrouped service share one icon column (2 — `⊟ `), while
        // a grouped member's connector puts it one step further in (3).
        let member = v.rows[1].service.as_str(); // web.conf's first member
        assert_eq!(icon_col(&v.rows[0].service, "📜"), 2);
        assert_eq!(icon_col(&top.service, "🔹"), 2);
        assert_eq!(icon_col(member, "🔹"), 3);
    }

    #[test]
    fn top_level_indent_matches_the_group_chevron_lead_in() {
        // The whole point of the const is that it equals what a group header spends before its
        // icon — the chevron plus a space. If a future chevron changes width, the two columns
        // would silently desync; this pins them together instead.
        use unicode_width::UnicodeWidthStr;
        let lead_in = UnicodeWidthStr::width(TREE_CHEVRON_EXPANDED) + 1; // chevron + space
        assert_eq!(UnicodeWidthStr::width(TREE_TOP_LEVEL_INDENT), lead_in);
        assert_eq!(
            UnicodeWidthStr::width(TREE_CHEVRON_COLLAPSED),
            UnicodeWidthStr::width(TREE_CHEVRON_EXPANDED),
        );
        // Pure blank: a top-level row has no subtree, so it draws nothing — it only reserves.
        assert!(TREE_TOP_LEVEL_INDENT.chars().all(|c| c == ' '));
    }

    /// The shared nested fixture (`crate::model::testkit::nested`), parked and fully expanded —
    /// the state every nested render assertion below reads. Parking pins the small 🔹 so the
    /// rendered cells can be asserted byte for byte.
    fn nested_open() -> DashboardModel {
        let mut m = crate::model::testkit::nested();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        m
    }

    /// Select the row whose `Row::name` identity is `name` (a service's qualified name, or —
    /// since ADR-0073 — a group header's full path) by **driving the real cursor keys**, and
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
    fn nested_group_connectors_indent_one_level_per_segment() {
        // The whole nested tree, rendered. One header per segment spelling only its own
        // leaf and nothing after it — no count at any of the four depths, which is what a
        // transitive `ops`/`db`/`backup` chain would otherwise restate once per level.
        // One connector step per level, and a `│` continuation under a parent that still
        // has a sibling below it (`selfdev` is followed by `top`, so its members carry the
        // bar; `db` is last under `ops`, so its subtree carries the blank). The bare `loose`
        // row keeps today's connector-less top-level indent, and the depth-3 wide-CJK leaf
        // lands three connectors in.
        let m = nested_open();
        let v = view(&m, m.started);
        let cells: Vec<&str> = v.rows.iter().map(|r| r.service.as_str()).collect();
        assert_eq!(
            cells,
            [
                "⊟ 📦 afkd",
                "├─ ⊟ 📦 selfdev",
                "│  ├─ 🔹 builder",
                "│  └─ 🔹 critic",
                "└─ 🔹 top",
                "  🔹 loose",
                "⊟ 📦 ops",
                "└─ ⊟ 📦 db",
                "   └─ ⊟ 📦 backup",
                "      └─ 🔹 夜間",
                "⊟ 📦 selfdev",
                "└─ 🔹 standalone",
            ]
        );
    }

    #[test]
    fn service_tree_reuses_the_run_tree_connector_prefix() {
        // The service tree must not grow a second box-drawing implementation: every nested
        // row's prefix is exactly what the run tree's own `connector_prefix` paints for that
        // row's guides + connector (the mirror of `treeview::gutter_reuses_connector_prefix`),
        // with one `TREE_GUIDE_W` column per strict ancestor below the root.
        let m = nested_open();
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
    fn a_nested_row_shows_only_its_leaf_segment() {
        // On a `::` path both display surfaces agree on the leaf — a member row's
        // name (through `displayed_name`'s `Leaf` style, which strips the card's whole ancestor
        // path since the group *is* that path) and a header's own segment (through
        // `leaf_segment`, the header rule, via `group_row_label`) — so a depth-3 leaf loses all
        // three ancestors, not one.
        let m = nested_open();
        let v = view(&m, m.started);
        for card in m.visible_cards().filter(|c| !c.group.is_empty()) {
            assert_eq!(
                displayed_name(card, NameStyle::Leaf),
                leaf_segment(&card.name),
                "the row name and the shared leaf rule agree for {}",
                card.name
            );
        }
        let deep = m
            .visible_cards()
            .find(|c| c.name.ends_with("夜間"))
            .expect("the depth-3 card");
        assert_eq!(displayed_name(deep, NameStyle::Leaf), "夜間");
        // The header spells its own leaf too — and its identity keeps the full path.
        let header = v
            .rows
            .iter()
            .find(|r| r.name == "ops::db::backup")
            .expect("the depth-2 header");
        assert!(header
            .service
            .ends_with(&group_row_label(false, leaf_segment("ops::db::backup")).0));
        assert!(
            !header.service.contains("::"),
            "no ancestor path leaks into the cell: {:?}",
            header.service
        );
    }

    #[test]
    fn a_v2_member_row_spells_only_its_leaf() {
        // A v2 identity is `package.name` (lang-v2 §3.6), the package its group, so under its
        // `📦 package` header a member spells only what follows the package's `.`. Packages are
        // flat (§20.3), so the strip happens once: a pool's copies fold into their family row,
        // which spells the pool's base and its copy count, and no `.0` ever reads as a group of
        // its own.
        let flat = crate::model::testkit::packages();
        let mut m = flat.clone();
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        let v = view(&m, m.started);
        // The cell, and the name it spells — read through `name_range`, which the layout
        // composed by construction, so a reconcile marker before the name cannot blur it.
        let spelled = |name: &str| -> (&str, &str) {
            let row = v
                .rows
                .iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("a row for {name}"));
            (&row.service, &row.service[row.name_range.clone()])
        };
        for (name, leaf) in [
            ("alpha.svc", "svc"),
            ("selfdev.develop", "develop"),
            ("harbour.夜間_backup", "夜間_backup"),
        ] {
            let (cell, displayed) = spelled(name);
            assert_eq!(displayed, leaf, "{name} spells its leaf: {cell:?}");
            for package in ["alpha.", "selfdev.", "harbour."] {
                assert!(
                    !cell.contains(package),
                    "{name} spells no package: {cell:?}"
                );
            }
        }
        // The pools' copies are no rows of their own: each family follows its name with its
        // copy count, outside the name's range.
        assert!(v
            .rows
            .iter()
            .all(|r| !r.name.ends_with(".0") && !r.name.ends_with(".1")));
        assert!(spelled("selfdev.develop").0.ends_with("develop ×2"));
        assert!(spelled("develop").0.ends_with("develop ×1"));
        // The top-level rows — a main-package service, a main-package pool down to its copy 0,
        // and an orphan whose package is gone — have no header to supply anything, so they
        // spell in full.
        for name in ["nightly", "develop", "lunchbox.digest"] {
            let (cell, displayed) = spelled(name);
            assert_eq!(
                displayed, name,
                "{name} stands alone, spelled in full: {cell:?}"
            );
        }
        // One header per package and no more: no `develop` level split off a pool copy.
        let headers: Vec<&str> = v
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Group { .. }))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(headers, ["alpha", "selfdev", "harbour"]);
        // Parity with the identity: the header above a member plus its spelled leaf rebuild the
        // qualified name the flat board spells, for every member.
        for card in m.visible_cards().filter(|c| !c.group.is_empty()) {
            assert_eq!(
                format!("{}.{}", card.group, displayed_name(card, NameStyle::Leaf)),
                card.name
            );
        }
        // The flat board stands every row alone, so each spells its qualified name.
        let fv = view(&flat, flat.started);
        for card in flat.row_cards() {
            let row = fv
                .rows
                .iter()
                .find(|r| r.name == card.name)
                .expect("a flat row per row card");
            assert_eq!(&row.service[row.name_range.clone()], card.name);
        }
    }

    #[test]
    fn name_range_addresses_the_displayed_name() {
        // `Row::name_range` locates the displayed name by construction, so its one invariant —
        // it addresses *exactly* the displayed name inside the composed cell — has to hold on
        // every row kind, in both views. Driven over the nested fixture (a
        // three-level wide-CJK leaf, a bare top-level row, nested group headers) with the
        // deepest card marked an **orphan**, so its cell carries the 🪦 marker immediately
        // before the name — the composed prefix a search-based range would trip over. Slicing with
        // `[..]` is itself the char-boundary proof: a mid-codepoint range panics here.
        let mut m = nested_open();
        m.cards
            .iter_mut()
            .find(|c| c.name == "ops::db::backup::夜間")
            .expect("the depth-3 card")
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
                            displayed,
                            leaf_segment(&row.name),
                            "flat={flat}: the header's range addresses its own leaf segment: {:?}",
                            row.service
                        );
                        // Since ADR-0073 a header spells only its leaf (pinned by
                        // `a_nested_row_shows_only_its_leaf_segment`), never its path.
                        assert!(
                            !displayed.contains("::"),
                            "a header spells no path today: {displayed:?}"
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
                    // four number columns follow it on the same composed line. The nested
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
                if flat { 0 } else { 6 },
                "flat view emits no group headers"
            );
        }
        // The lane arm, driven for real: the nested fixture carries no queue, so run the same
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

    #[test]
    fn flat_rows_render_fully_qualified_names_with_no_group_row() {
        // Every flat row is a bare top-level service cell — the icon flush at
        // the cell's own column 0 (flat view reserves nothing for a chevron it never draws) then
        // the **whole** `a::b::c` name, so the two `refine` services are told apart. No header,
        // no chevron, no `📜`/`📦` group icon, no tree connector.
        let m = flat_open();
        let v = view(&m, m.started);
        let cells: Vec<&str> = v.rows.iter().map(|r| r.service.as_str()).collect();
        assert_eq!(
            cells,
            [
                "🔹 lunchbox::refine",
                "🔹 lunchbox::promo",
                "🔹 internal::refine",
                "🔹 standalone",
                "🔹 ops::db::backup::夜間",
            ]
        );
        for row in &v.rows {
            assert!(
                matches!(row.kind, RowKind::Service { .. }),
                "no group row survives the flatten: {:?}",
                row.service
            );
            for glyph in ['├', '└', '│', '⊟', '⊞'] {
                assert!(
                    !row.service.contains(glyph),
                    "a tree/chevron glyph leaked into a flat row: {:?}",
                    row.service
                );
            }
        }
    }

    #[test]
    fn flat_service_column_fits_the_qualified_names() {
        // The content-fit column is measured through `expanded_rows`, which follows the
        // flat flag — so it reserves the *qualified* spelling that actually renders (wider than
        // the grouped view's leaves, and wider still for the depth-3 wide-CJK name).
        let flat = flat_open();
        let width = view(&flat, flat.started).service_content_width;
        let widest = view(&flat, flat.started)
            .rows
            .iter()
            .map(crate::shell::service_cell_content_width)
            .max()
            .unwrap();
        assert!(
            width >= widest,
            "the flat column ({width}) reserves its widest qualified cell ({widest})"
        );
        // The qualified names are genuinely wider than the grouped board's leaves + indent, so
        // the measurement is not merely inherited from the grouped view.
        let mut grouped = crate::model::testkit::ambiguous_leaves();
        park(&mut grouped);
        grouped.apply_intent(crate::model::UiIntent::GroupExpandAll);
        let grouped_width = view(&grouped, grouped.started).service_content_width;
        assert!(
            width > grouped_width,
            "flat ({width}) is wider than grouped ({grouped_width})"
        );
    }

    #[test]
    fn flat_service_column_is_stable_across_a_collapse() {
        let mut m = flat_open();
        let before = view(&m, m.started).service_content_width;
        m.apply_intent(crate::model::UiIntent::GroupCollapseAll);
        assert_eq!(view(&m, m.started).service_content_width, before);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        assert_eq!(view(&m, m.started).service_content_width, before);
    }

    #[test]
    fn the_view_hint_names_the_view_the_key_switches_to() {
        // Both footer arms advertise the toggle, keymap-sourced, labelled
        // with the *destination* view. The group-header arm exists only while grouped, so it
        // always reads `flat`; the service arm reads `grouped` on the flat board it boots on and
        // `flat` once the tree is up.
        let mut grouped = crate::model::testkit::ambiguous_leaves();
        park(&mut grouped);
        grouped.apply_intent(crate::model::UiIntent::GroupExpandAll);
        let header = select_named(&mut grouped, "lunchbox").footer_text();
        assert!(header.contains("v flat"), "group-row footer: {header:?}");
        let service = select_named(&mut grouped, "lunchbox::refine").footer_text();
        assert!(
            service.contains("v flat"),
            "service-row footer: {service:?}"
        );

        let mut m = flat_open();
        let flat = select_named(&mut m, "ops::db::backup::夜間").footer_text();
        assert!(flat.contains("v grouped"), "flat footer: {flat:?}");
        assert!(!flat.contains("v flat"), "flat footer: {flat:?}");
    }

    #[test]
    fn a_rebound_view_key_moves_on_both_footer_arms() {
        // `keys { overview { view "F" } }` moves the glyph on every surface
        // that names it — nothing hardcodes `v`.
        let keymap = keymap_of("keys { overview { view [ \"F\" ] } }");
        let mut m = crate::model::testkit::ambiguous_leaves();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        for name in ["lunchbox", "lunchbox::refine"] {
            select_named(&mut m, name);
            let footer =
                crate::legend::render_text(&list_view(&m, m.started, Keys::from(&keymap)).footer);
            assert!(footer.contains("F flat"), "{name}: {footer:?}");
            assert!(!footer.contains("v flat"), "{name}: {footer:?}");
        }
    }

    #[test]
    fn the_footer_and_the_legend_name_the_same_view_key() {
        // The contextual footer and the `?` legend fold the *same* `is_flat()`
        // datum through the *same* `Keys` table, so they must never disagree about the glyph or
        // the destination they advertise. Asserted over one shared fixture — the production boot
        // model (`testkit::namespaced_boot`, colliding leaves, a bare service between namespaces
        // and a depth-3 wide-CJK name) — read on both sides of one `ViewToggle`, rather than two
        // hand-written expected strings.
        let mut m = crate::model::testkit::namespaced_boot();
        park(&mut m);
        let keys = stock();
        // The glyph is keymap-sourced on both surfaces, so take it from the table rather than
        // hardcoding `v` — a rebind must move both together.
        let glyph = match keys
            .hint(crate::keys::act::LIST_VIEW, "x")
            .expect("the view toggle is bound")
        {
            crate::legend::Hint::Key { keys, .. } => keys,
            other => panic!("the view hint is a pressable key: {other:?}"),
        };

        for (want_footer, want_legend, group_rows_present) in [
            ("grouped", "Grouped view", false),
            ("flat", "Flat view (no group headers)", true),
        ] {
            // Boot lands on the first service, so the service arm of the footer is up without a
            // navigation step; in grouped view re-seat the cursor on a *service* so both passes
            // read the same footer arm (the header arm has its own literal label).
            select_named(&mut m, "lunchbox::refine");
            let footer = view(&m, m.started).footer_text();
            let legend = crate::legend::render_text(&crate::help::help_lines(
                m.ui.view(),
                m.is_flat(),
                keys,
            ));
            assert!(
                footer.contains(&format!("{glyph} {want_footer}")),
                "footer names the destination: {footer:?}"
            );
            assert!(
                legend.contains(&format!("{glyph} {want_legend}")),
                "legend names the same key and destination: {legend:?}"
            );
            for fold in [
                "Collapse group",
                "Expand group",
                "Expand all / collapse all groups",
            ] {
                assert_eq!(
                    legend.contains(fold),
                    group_rows_present,
                    "fold row {fold:?} presence in {legend:?}"
                );
            }
            m.apply_intent(crate::model::UiIntent::ViewToggle);
        }
    }

    /// One footer arm the list can land on: a name for the failure message, plus the keys
    /// that seat the model on it. Mirrors `shell::tests::Surface`'s shape — one definition,
    /// so the lens's two arm-walking tests can never disagree about which arms exist.
    type FooterArm = (&'static str, fn(&mut DashboardModel));

    #[test]
    fn the_footer_reports_the_lens_state_on_every_arm() {
        // The lens's state rides its own key cell — `b busy ○` off, `b busy ●` on, never
        // both — on the service-row, group-header **and** no-selection arms, and always as the
        // last cell of the movement/view category, immediately before `/ find`. Over the
        // adversarial namespaced fixture (colliding leaves, a bare service, a depth-3 wide-CJK
        // name), so the arms are reached the way a real board reaches them.
        let mut m = crate::model::testkit::ambiguous_leaves();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        // Two of the five survive the lens — a `Busy` member of `lunchbox` and the wide-CJK
        // `Crashed` alarm — so the group-header and service-row arms are reachable with the
        // lens both off and on, and the lens is really hiding the other three rather than
        // being a no-op over the fixture.
        m.cards[0].badge = Badge::Busy; // lunchbox::refine
        m.cards[4].badge = Badge::Crashed; // ops::db::backup::夜間

        // The three arms: a group header, a service row, and no selection at all (a needle
        // nothing matches, which is also the board a lens can empty).
        let arms: [FooterArm; 3] = [
            ("group header", |m| {
                select_named(m, "lunchbox");
            }),
            ("service row", |m| {
                select_named(m, "ops::db::backup::夜間");
            }),
            ("no selection", |m| {
                m.apply_intent(crate::model::UiIntent::FilterBegin);
                for c in "zzz".chars() {
                    m.apply_intent(crate::model::UiIntent::FilterPush(c));
                }
                m.apply_intent(crate::model::UiIntent::FilterConfirm);
            }),
        ];
        for (arm, seat) in arms {
            // Seat the cursor on the unlensed board, so the arm under test is the one the
            // name picks rather than whatever the previous arm left the lens on.
            if m.is_busy_only() {
                m.apply_intent(crate::model::UiIntent::FilterBusyToggle);
            }
            seat(&mut m);
            for (lensed, want, other) in [
                (false, "b busy ○", "b busy ●"),
                (true, "b busy ●", "b busy ○"),
            ] {
                if m.is_busy_only() != lensed {
                    m.apply_intent(crate::model::UiIntent::FilterBusyToggle);
                }
                let v = view(&m, m.started);
                assert_eq!(
                    v.footer_cell(want),
                    Some(true),
                    "{arm}: the lens cell reads {want:?}: {:?}",
                    v.footer_text()
                );
                assert_eq!(
                    v.footer_cell(other),
                    None,
                    "{arm}: and never both glyphs at once: {:?}",
                    v.footer_text()
                );
                let text = v.footer_text();
                let (at_busy, at_find) = (
                    text.find(want).expect("the lens cell is painted"),
                    text.find("/ find").expect("the find cell is painted"),
                );
                assert!(
                    at_busy < at_find,
                    "{arm}: the lens cell closes the movement category, before `/ find`: \
                     {text:?}"
                );
            }
            // Load-bearing on the arm a lensed-to-zero board lands on: that arm carries no
            // view cell at all today, so without this the key that undoes the lens would be
            // nowhere on screen.
            if arm == "no selection" {
                let v = view(&m, m.started);
                assert!(v.rows.is_empty(), "the arm under test really has no rows");
                assert_eq!(
                    v.footer_cell("b busy ●"),
                    Some(true),
                    "an empty board still advertises the key that undoes the lens: {:?}",
                    v.footer_text()
                );
            }
        }
    }

    #[test]
    fn the_footer_and_the_legend_name_the_same_lens_key() {
        // The contextual footer and the `?` legend read the *same* lens state
        // through the *same* `Keys` table, so they can never disagree about the glyph. One
        // shared fixture (the production boot model), the glyph taken **from** the table
        // rather than hardcoded, read on both surfaces across one `FilterBusyToggle`.
        let mut m = crate::model::testkit::namespaced_boot();
        park(&mut m);
        // Something has to survive the lens or the service arm goes away mid-test.
        m.cards[0].badge = Badge::Busy;
        let keys = stock();
        let glyph = match keys
            .hint(crate::keys::act::LIST_FILTER_BUSY, "x")
            .expect("the lens toggle is bound")
        {
            crate::legend::Hint::Key { keys, .. } => keys,
            other => panic!("the lens hint is a pressable key: {other:?}"),
        };
        for want_footer in ["busy ○", "busy ●"] {
            select_named(&mut m, "lunchbox::refine");
            let footer = view(&m, m.started).footer_text();
            let legend = crate::legend::render_text(&crate::help::help_lines(
                m.ui.view(),
                m.is_flat(),
                keys,
            ));
            assert!(
                footer.contains(&format!("{glyph} {want_footer}")),
                "footer names the lens state: {footer:?}"
            );
            // The legend row is **static** — it names what the key does, not which way the
            // lens currently points — so it reads the same on both passes, off the same glyph.
            assert!(
                legend.contains(&format!("{glyph} Show only busy or crashed services")),
                "legend names the same key: {legend:?}"
            );
            m.apply_intent(crate::model::UiIntent::FilterBusyToggle);
        }
    }

    #[test]
    fn a_rebound_lens_key_moves_on_every_arm_and_an_unbound_one_renders_nothing() {
        // `keys { overview { filter_busy "F" } }`
        // moves the advertised glyph on all three footer arms *and* in the `?` legend —
        // nothing hardcodes `b` — while `keys { overview { filter_busy } }` leaves the action
        // bound to nothing, and a footer must never advertise an unpressable key, so the cell
        // (and the legend row) vanishes outright rather than printing an empty glyph.
        let rebound = keymap_of("keys { overview { filter_busy [ \"F\" ] } }");
        let unbound = keymap_of("keys { overview { filter_busy [ ] } }");
        let mut m = crate::model::testkit::ambiguous_leaves();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        let arms: [FooterArm; 3] = [
            ("group header", |m| {
                select_named(m, "lunchbox");
            }),
            ("service row", |m| {
                select_named(m, "ops::db::backup::夜間");
            }),
            ("no selection", |m| {
                m.apply_intent(crate::model::UiIntent::FilterBegin);
                for c in "zzz".chars() {
                    m.apply_intent(crate::model::UiIntent::FilterPush(c));
                }
                m.apply_intent(crate::model::UiIntent::FilterConfirm);
            }),
        ];
        for (arm, seat) in arms {
            seat(&mut m);
            let moved = list_view(&m, m.started, Keys::from(&rebound)).footer_text();
            assert!(moved.contains("F busy ○"), "{arm}: {moved:?}");
            assert!(!moved.contains("b busy"), "{arm}: {moved:?}");
            let gone = list_view(&m, m.started, Keys::from(&unbound)).footer_text();
            assert!(
                !gone.contains("busy"),
                "{arm}: an unbound lens renders no hint at all: {gone:?}"
            );
            assert!(
                gone.contains("/ find"),
                "{arm}: and drops only its own cell: {gone:?}"
            );
        }
        let legend = |keymap: &afkd_lang::Keymap| {
            crate::legend::render_text(&crate::help::help_lines(
                &crate::model::ViewMode::List,
                true,
                Keys::from(keymap),
            ))
        };
        assert!(legend(&rebound).contains("F Show only busy or crashed services"));
        assert!(
            !legend(&unbound).contains("Show only busy or crashed services"),
            "an unbound lens drops its legend row too: {:?}",
            legend(&unbound)
        );
    }

    #[test]
    fn the_queue_cells_dim_for_a_selection_that_names_no_lane() {
        // The lane keys gate on the **selection naming a lane**, not on its badge: the two
        // cells are always present (the footer's shape is a constant of the arm) and only
        // their weight moves. Three selections over the adversarial name set — a service on a
        // wide-glyph `::`-qualified lane, a service on none, and a group header, which is not
        // a card and so can never take them.
        let mut m = crate::model::testkit::ambiguous_leaves();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        // One member of `lunchbox` joins a lane; its sibling does not, so the two live side by
        // side under the same header and the gate is read off the *selection*, not the group.
        let on_lane = m
            .cards
            .iter_mut()
            .find(|c| c.name == "lunchbox::refine")
            .expect("the fixture holds it");
        on_lane.queue = "ops::媒体-gpu".to_string();
        on_lane.queue_parallelism = Some(2);

        for (what, name, live) in [
            ("a card on a lane", "lunchbox::refine", true),
            ("a card on no lane", "lunchbox::promo", false),
            ("a group header", "lunchbox", false),
        ] {
            select_named(&mut m, name);
            let v = view(&m, m.started);
            for cell in ["+ widen", "- narrow"] {
                assert_eq!(
                    v.footer_cell(cell),
                    Some(live),
                    "{what} ({name}): `{cell}` is present and reads live={live}: {:?}",
                    v.footer_cells()
                );
            }
        }
    }

    #[test]
    fn the_footer_and_the_legend_name_the_same_queue_keys() {
        // Parity, and the rebind that proves neither surface hardcodes a glyph: the footer
        // cell and the `?` legend row read `queue_widen`/`queue_narrow` through the **same**
        // `Keys` table over one shared fixture, so they cannot disagree — and an action bound
        // to nothing renders no hint on either, because a surface must never advertise an
        // unpressable key.
        let mut m = crate::model::testkit::ambiguous_leaves();
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
        m.cards
            .iter_mut()
            .find(|c| c.name == "ops::db::backup::夜間")
            .expect("the fixture holds it")
            .queue = "ops::媒体-gpu".to_string();
        select_named(&mut m, "ops::db::backup::夜間");

        let legend_of = |keys: Keys<'_>| {
            crate::legend::render_text(&crate::help::help_lines(m.ui.view(), m.is_flat(), keys))
        };
        // Stock, rebound, and bound-to-nothing — the same three questions asked of both
        // surfaces off one table each time.
        let rebound =
            keymap_of("keys { overview { queue_widen [ \"W\" ]; queue_narrow [ \"N\" ] } }");
        let unbound = keymap_of("keys { overview { queue_widen [ ]; queue_narrow [ ] } }");
        for (what, keymap) in [
            ("stock", afkd_lang::Keymap::default()),
            ("rebound", rebound),
            ("unbound", unbound),
        ] {
            let keys = Keys::from(&keymap);
            let footer = list_view(&m, m.started, keys).footer_text();
            let legend = legend_of(keys);
            for (action, label, legend_label) in [
                (
                    crate::keys::act::LIST_QUEUE_WIDEN,
                    "widen",
                    "Widen the service's queue lane",
                ),
                (
                    crate::keys::act::LIST_QUEUE_NARROW,
                    "narrow",
                    "Narrow the service's queue lane",
                ),
            ] {
                // The glyph is taken **from the table**, never written out here — which is
                // what makes this a parity assertion rather than two golden strings.
                match keys.primary(action) {
                    Some(glyph) => {
                        assert!(
                            footer.contains(&format!("{glyph} {label}")),
                            "{what}: the footer names {action:?} as {glyph:?}: {footer:?}"
                        );
                        assert!(
                            legend.contains(&format!("{glyph} {legend_label}")),
                            "{what}: the legend names {action:?} as {glyph:?}: {legend:?}"
                        );
                    }
                    None => {
                        assert!(
                            !footer.contains(label),
                            "{what}: an unbound {action:?} renders no footer cell: {footer:?}"
                        );
                        assert!(
                            !legend.contains(legend_label),
                            "{what}: …and no legend row either: {legend:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_lens_survives_the_drain_and_keeps_what_has_not_settled() {
        // The drain never swallows a view toggle — so a quitting board still advertises
        // `b busy ○` beside the service verbs a quit serves per service (ADR-0026,
        // 2026-10-07), and lensing it shows exactly the services that have not yet settled
        // `Stopped`. The badges are the
        // ones the engine really produces mid-drain: `Stopping` until each thread joins, then
        // `Stopped` (`service_paused(true)`), with a `Crashed` alarm riding along.
        let mut m = crate::model::testkit::ambiguous_leaves();
        m.apply_intent(crate::model::UiIntent::GroupExpandAll);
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
        m.apply_intent(crate::model::UiIntent::FilterBusyToggle);
        select_named(&mut m, "lunchbox::refine");
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("b busy ●"),
            Some(true),
            "the drain does not swallow the lens: {:?}",
            v.footer_text()
        );
        for kept in ["s start", "t run now", "r restart"] {
            assert!(
                v.footer_cell(kept).is_some(),
                "{kept:?} is still advertised while draining: {:?}",
                v.footer_text()
            );
        }
        let painted: Vec<&str> = v
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Service { .. }))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            painted,
            [
                "lunchbox::refine", // Stopping — still tearing down
                "internal::refine", // Busy
                "standalone",       // Crashed — the alarm stays
            ],
            "the lensed quitting board is exactly what has not settled Stopped",
        );
    }

    #[test]
    fn a_nested_services_peek_descends_through_every_ancestor_guide() {
        // The activity peek is indented by the same reconstructed columns its parent row is:
        // one per ancestor, then the parent's own (a `│` while a sibling still follows below,
        // else blank), then the icon reserve and the `▏` body bar. A depth-2 member under a
        // non-last parent therefore reads `│  │  ` before its bar, and the depth-3 leaf under
        // two last-children reads two blanks.
        let mut m = nested_open();
        m.set_list_content_width(120); // a real peek line budgets its rail against this
        for (svc, want) in [
            // `afkd::selfdev` still has `top` below it (bar), and `builder` still has
            // `critic` below it (bar) — two continuations.
            ("afkd::selfdev::builder", "│  │  "),
            // Same ancestor bar, but `critic` is the last member — its own column blanks.
            ("afkd::selfdev::critic", "│     "),
            // Three last-children deep (`db`, `backup`, the leaf): three blank columns.
            ("ops::db::backup::夜間", "         "),
        ] {
            open_cmd(&mut m, svc, 1);
            select_named(&mut m, svc);
            m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek the service
            let v = view(&m, m.started);
            let idx = v.rows.iter().position(|r| r.name == svc).unwrap();
            let peek = &v.rows[idx + 1];
            assert!(
                matches!(peek.kind, RowKind::Peek { .. }),
                "{svc}: a peek row"
            );
            assert!(
                peek.service.starts_with(&format!("{want} {TREE_BODY_BAR}")),
                "{svc}: peek gutter {:?} does not lead with {want:?}",
                peek.service
            );
            m.apply_intent(crate::model::UiIntent::ToggleCollapse); // close it again
        }
    }

    #[test]
    fn tree_guide_width_matches_the_guide_glyphs() {
        // `TREE_GUIDE_W` is the width the run tree's gutter arithmetic assumes, so it must equal
        // what the guide glyphs actually paint — both of them.
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        assert_eq!(UnicodeWidthStr::width(TREE_GUIDE_BAR), TREE_GUIDE_W);
        assert_eq!(UnicodeWidthStr::width(TREE_GUIDE_BLANK), TREE_GUIDE_W);
        // A variable-width column draws the glyph then pads out to its own width — one cell for
        // the glyph, `width - 1` spaces. At the fixed width that must reproduce the const byte
        // for byte, which only holds while the glyph itself paints exactly one cell.
        assert_eq!(UnicodeWidthChar::width(TREE_GUIDE_BAR_GLYPH), Some(1));
        let padded = format!("{TREE_GUIDE_BAR_GLYPH}{}", " ".repeat(TREE_GUIDE_W - 1));
        assert_eq!(padded, TREE_GUIDE_BAR);
        assert!(TREE_GUIDE_BLANK.chars().all(|c| c == ' '));
    }

    #[test]
    fn a_collapsed_group_hides_its_members_and_flips_the_chevron() {
        // The chevron reads `⊞` when collapsed and the member rows are gone from the view.
        let mut m = grouped();
        m.apply_intent(crate::model::UiIntent::SelectFirst); // web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let v = view(&m, m.started);
        assert!(v.rows[0].service.starts_with(TREE_CHEVRON_COLLAPSED));
        // Both collapse glyphs must measure width 1 — the cell budget the column math
        // assumes. Pinned here so a future "nicer" wide glyph can't silently break it.
        use unicode_width::UnicodeWidthChar;
        assert_eq!(UnicodeWidthChar::width('⊞'), Some(1));
        assert_eq!(UnicodeWidthChar::width('⊟'), Some(1));
        assert!(matches!(
            v.rows[0].kind,
            RowKind::Group {
                collapsed: true,
                ..
            }
        ));
        assert!(
            !v.rows.iter().any(|r| r.service.ends_with("s1")),
            "collapsed members are gone",
        );
    }

    #[test]
    fn a_filter_match_force_expands_a_collapsed_group_in_the_view() {
        // ADR-0064: a needle matching a member inside a collapsed group renders the group
        // expanded (chevron `⊟`, member shown) for display only; the other group is gone.
        // Observes the tree the shell actually paints, not just the model.
        let mut m = grouped();
        park(&mut m); // pin the small 🔹 member (a seeded card is `Starting` → large otherwise)
        m.apply_intent(crate::model::UiIntent::SelectFirst); // web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // collapse web.conf
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "s1".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        let v = view(&m, m.started);
        assert_eq!(v.rows.len(), 2, "web.conf header + s1 only");
        assert!(
            v.rows[0].service.starts_with(TREE_CHEVRON_EXPANDED),
            "force-expanded chevron"
        );
        assert_eq!(v.rows[0].service, "⊟ 📜 web.conf");
        assert!(matches!(
            v.rows[0].kind,
            RowKind::Group {
                collapsed: false,
                ..
            }
        ));
        assert_eq!(v.rows[1].service, "└─ 🔹 s1");

        // Confirming the needle (`Typing → Active`) changes nothing about the needle-driven
        // rows: the force-expansion is not a collapse the confirm can undo.
        m.apply_intent(crate::model::UiIntent::FilterConfirm);
        let v = view(&m, m.started);
        assert_eq!(
            v.rows[0].service, "⊟ 📜 web.conf",
            "the header is still force-expanded and still selected"
        );
    }

    #[test]
    fn group_row_liveness_is_the_most_recent_member_when_idle() {
        // With no member in flight, the group's `Liveness` cell folds to the
        // **most-recent** member's last-output age (max instant / min age), unlike the old
        // summed Runs/Errors. Two members emitted at different times; the header reads the
        // *newer* one's age. A member never active is ignored (contributes no instant).
        let t0 = Instant::now();
        let mut m = grouped(); // web.conf = s1 (cards[0]) + s2 (cards[2])
        m.cards[0].last_activity_at = Some(t0 + Duration::from_secs(300)); // 5m before `now`
        m.cards[2].last_activity_at = Some(t0 + Duration::from_secs(540)); // 1m before `now` (newer)
        let now = t0 + Duration::from_secs(600);
        let v = view(&m, now);
        // Row 0 is the web.conf header — the newer member's age (`600 − 540 = 60s ⇒ "1m"`),
        // idle so no run elapsed anywhere.
        assert_eq!(v.rows[0].liveness, "1m");
    }

    #[test]
    fn group_row_liveness_is_blank_with_no_active_member() {
        // The blank boundary: a group whose members have never emitted output and have nothing
        // in flight carries no `Liveness` — the never-active → blank rule folded over a group.
        let m = grouped();
        let v = view(&m, m.started);
        assert_eq!(
            v.rows[0].liveness, "",
            "no member active or in flight ⇒ blank group Liveness"
        );
    }

    #[test]
    fn group_row_liveness_folds_the_most_recent_member_age() {
        // With a member in flight, the group `Last Activity` shows the most-recent member's
        // last-output age — the same compose a service row uses, over the rollup instants. The
        // run elapsed no longer folds in here (it rides each busy member's `▶ Busy` badge, and a
        // group header has no `Busy` badge to carry it), so the cell is a bare `{age}`.
        let mut m = grouped();
        let t0 = m.started;
        m.cards[0].in_flight_since = Some(t0 + Duration::from_secs(10)); // s1 started later
        m.cards[2].in_flight_since = Some(t0); // s2 earliest ⇒ longest-running
        m.cards[0].last_activity_at = Some(t0 + Duration::from_secs(74)); // last alive 60s ago
        let now = t0 + Duration::from_secs(134);
        let v = view(&m, now);
        // `{60s}` — the newest anchor's age; the earliest start's elapsed is gone from here.
        assert_eq!(v.rows[0].liveness, "1m");
        // workers.conf (row 3) has nothing in flight and no active member ⇒ a blank cell.
        assert_eq!(v.rows[3].liveness, "");
    }

    #[test]
    fn group_row_liveness_stale_uses_the_same_threshold() {
        // The rollup header dims off the *same* `ACTIVITY_FRESH_WINDOW` a service row uses —
        // proven by driving the newest member across the window (offsets derived from the const)
        // and reading the header's `liveness_stale`. Full weight when the most-recent member is
        // inside, stale (dimmed) when it crosses, via the one shared `liveness_cell` seam (no
        // parallel logic).
        let minute = Duration::from_secs(60);
        for (age, want_stale) in [
            (ACTIVITY_FRESH_WINDOW - minute, false),
            (ACTIVITY_FRESH_WINDOW + minute, true),
        ] {
            let mut m = grouped();
            let t0 = m.started;
            // Newest member's anchor at `now − age`; the older member is well past the window.
            let now = t0 + Duration::from_secs(3600);
            m.cards[0].last_activity_at = Some(now - age);
            m.cards[2].last_activity_at = Some(t0); // 1h ago — always stale
            let v = view(&m, now);
            assert!(
                matches!(v.rows[0].kind, RowKind::Group { .. }),
                "row 0 is the web.conf header"
            );
            assert_eq!(
                v.rows[0].liveness_stale, want_stale,
                "group header staleness at member age {age:?} should be {want_stale}"
            );
        }
    }

    #[test]
    fn group_row_kind_carries_the_crashed_flag_and_survives_collapse() {
        // A crashed member sets `RowKind::Group { crashed: true }`, an all-healthy group
        // leaves it false, and the flag survives a collapse (the crash must not vanish).
        let mut m = grouped();
        m.cards[0].badge = Badge::Crashed; // s1 in web.conf
        let v = view(&m, m.started);
        assert!(
            matches!(v.rows[0].kind, RowKind::Group { crashed: true, .. }),
            "web.conf is crashed: {:?}",
            v.rows[0].kind,
        );
        // workers.conf (row 3) has no crashed member.
        assert!(matches!(
            v.rows[3].kind,
            RowKind::Group { crashed: false, .. }
        ));
        // Collapse web.conf → its header stays, still crashed.
        m.apply_intent(crate::model::UiIntent::SelectFirst);
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let v = view(&m, m.started);
        assert!(
            matches!(
                v.rows[0].kind,
                RowKind::Group {
                    collapsed: true,
                    crashed: true,
                }
            ),
            "the crash survives a collapse: {:?}",
            v.rows[0].kind,
        );
    }

    #[test]
    fn group_selected_footer_offers_the_collapse_toggle_and_globals_only() {
        // Decision-7: with a group row selected the footer carries only the keys that *exist*
        // there — the four operator cells, the collapse toggle (verb reflecting state) and
        // the globals. The log/info/peek keys are genuinely absent (inert on a group, a
        // different arm), which is the arm rule this test guards.
        let mut m = grouped();
        m.apply_intent(crate::model::UiIntent::SelectFirst); // web.conf header
        let v = view(&m, m.started);
        assert!(
            v.footer_text().contains("Enter/h collapse"),
            "got {:?}",
            v.footer_text()
        );
        // The bulk-fold hint is advertised on a group row (the fold context lives here).
        assert!(
            v.footer_text().contains("H/L fold all"),
            "got {:?}",
            v.footer_text()
        );
        // The `g/G` first/last jump is advertised on a group row (bound in the list view);
        // the half-page nav key is gone from the list — it belongs to the long log only.
        assert!(
            v.footer_text().contains("g/G first/last"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            !v.footer_text().contains("Ctrl+U/D"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("q quit"),
            "got {:?}",
            v.footer_text()
        );
        // The other arm's keys are absent — including the service-only `Enter peek` (a group
        // header advertises its own collapse toggle, not a peek).
        for absent in ["l log", "i info", "peek"] {
            assert!(
                !v.footer_text().contains(absent),
                "{absent} leaked: {:?}",
                v.footer_text()
            );
        }
        // The operator cells are all present, weighted by whether *any* member can take
        // them: an all-`Starting` group is stoppable and restartable, and startable and
        // runnable by nobody.
        for (cell, live) in [
            ("s start", false),
            ("x stop", true),
            ("t run now", false),
            ("r restart", true),
        ] {
            assert_eq!(
                v.footer_cell(cell),
                Some(live),
                "{cell:?} on an all-Starting group: {:?}",
                v.footer_cells()
            );
        }
        // Poison the two web.conf members onto a force-abandoned `Crashed`: now no member is
        // eligible for anything, and all four cells are still printed — wholly dim.
        for i in [0, 2] {
            m.cards[i].badge = crate::model::Badge::Crashed;
            m.cards[i].poisoned = true;
        }
        let v = view(&m, m.started);
        for dim in ["s start", "x stop", "t run now", "r restart"] {
            assert_eq!(
                v.footer_cell(dim),
                Some(false),
                "{dim:?} is printed dim on an all-poisoned group: {:?}",
                v.footer_cells()
            );
        }
        // Collapsing flips the verb to "expand".
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let v = view(&m, m.started);
        assert!(
            v.footer_text().contains("Enter/l expand"),
            "got {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn group_footer_advertises_ops_when_a_member_is_eligible() {
        // A group with an Idle + a Stopped member lives every
        // operator key ≥1 member can take — `[s]` (the Stopped member), `[x]`/`[t]` (the Idle
        // member), `[r]` (both non-transitional) — plus the collapse toggle and the globals,
        // operator keys leading in the service-row order.
        let mut m = grouped();
        m.cards[0].badge = Badge::Idle; // s1 in web.conf
        m.cards[2].badge = Badge::Stopped; // s2 in web.conf
        m.apply_intent(crate::model::UiIntent::SelectFirst); // web.conf header
        let v = view(&m, m.started);
        for key in ["s start", "x stop", "t run now", "r restart"] {
            assert_eq!(
                v.footer_cell(key),
                Some(true),
                "{key} is live for this group: {:?}",
                v.footer_cells()
            );
        }
        for key in ["Enter/h collapse", "Ctrl+R reload", "q quit"] {
            assert!(
                v.footer_text().contains(key),
                "{key} missing: {:?}",
                v.footer_text()
            );
        }
        // Operator hints lead the collapse toggle, mirroring the service-row order.
        let ops = v.footer_text().find("s start").unwrap();
        let collapse = v.footer_text().find("Enter/h collapse").unwrap();
        assert!(ops < collapse, "operator hints lead: {:?}", v.footer_text());
    }

    #[test]
    fn group_footer_dims_start_and_restart_when_every_eligible_member_is_poisoned() {
        // `group_control_hints` promises it folds the *per-service* gates over the members,
        // so a group whose only otherwise-eligible members are force-abandoned must offer
        // neither `[s]` nor `[r]` as live — otherwise the key fans out into an empty batch and
        // the footer flashes an op that never left the client. Driven through the real
        // `Crashed` fold, poison bit and all, over both `web.conf` members.
        let mut m = grouped();
        for name in ["s1", "s2"] {
            m.apply(
                ServiceEvent::Crashed {
                    service: name.into(),
                    reason: "force-stopped; thread abandoned — it reclaims once the thread \
                             finishes (the fix is bounding the trigger I/O)"
                        .into(),
                    poisoned: true,
                },
                m.started,
            );
        }
        m.apply_intent(crate::model::UiIntent::SelectFirst); // web.conf header
        let v = view(&m, m.started);
        assert_eq!(
            (v.footer_cell("s start"), v.footer_cell("r restart")),
            (Some(false), Some(false)),
            "an all-poisoned group offers neither re-arm key as live: {:?}",
            v.footer_cells()
        );

        // Un-poison one member — a *plain* crash, still `Crashed`, still the only eligible
        // member — and both keys come back live. The badge did not move, so the poison gate
        // is the only thing that changed.
        m.cards
            .iter_mut()
            .find(|c| c.name == "s2")
            .expect("s2 is a web.conf member")
            .poisoned = false;
        let v = view(&m, m.started);
        assert_eq!(
            (v.footer_cell("s start"), v.footer_cell("r restart")),
            (Some(true), Some(true)),
            "one re-armable member lives both keys: {:?}",
            v.footer_cells()
        );
    }

    #[test]
    fn column_labels_are_title_case() {
        // Column headers are Title-case *labels* (ADR-0032), guarded by the one shared casing
        // source `assert_title_case_labels` that also guards `Badge::label`, the info-view
        // field labels and the host-load strip's segment labels — one source, five label sets
        // (see `docs/tui-style.md`).
        let labels = COLUMN_ORDER.map(Column::label);
        crate::legend::assert_title_case_labels(&labels);
        let queue = QUEUE_COLUMN_ORDER.map(QueueColumn::label);
        crate::legend::assert_title_case_labels(&queue);
        // …and the guard is live, not decorative: an all-lowercase label fails it.
        let lowered: Vec<String> = queue.iter().map(|l| l.to_lowercase()).collect();
        let lowered: Vec<&str> = lowered.iter().map(String::as_str).collect();
        assert!(
            std::panic::catch_unwind(|| crate::legend::assert_title_case_labels(&lowered)).is_err(),
            "an all-lowercase queue label passed the casing guard"
        );
    }

    #[test]
    fn the_strip_labels_are_title_case() {
        use unicode_width::UnicodeWidthStr;

        // The host-load strip's three segment labels are *labels*, not unit words riding a
        // measurement (ADR-0032's 2026-09-10 amendment), so they answer to the same shared
        // casing source as every column header. Trimmed to the word first: the consts carry the
        // whole drawn run, and the guard's contract is "a label".
        let runs = [LOAD_CPU_LABEL, LOAD_MEM_LABEL, LOAD_NET_LABEL];
        let words: Vec<&str> = runs
            .iter()
            .map(|r| r.trim_end_matches(['↓', ' ']))
            .collect();
        crate::legend::assert_title_case_labels(&words);
        // …and the drawn runs still measure what every rung's width arithmetic was built on, so
        // a respelling that re-slices the four lanes fails here rather than in nine goldens.
        let widths: Vec<usize> = runs.iter().map(|r| UnicodeWidthStr::width(*r)).collect();
        assert_eq!(
            widths,
            vec![4, 4, 5],
            "a strip label changed its drawn width"
        );
    }

    #[test]
    fn columns_are_the_adr_target_order() {
        // Labels are Title Case; Service is the flex sink. The old separate `Activity` +
        // `Elapsed` columns are merged into a single `Liveness` cell (ADR-0030), so the order
        // is Service·State·Trigger·Liveness·Next.
        assert_eq!(
            COLUMN_ORDER.map(Column::label),
            ["Service", "State", "Trigger", "Last Activity", "Next Run"]
        );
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

    /// The `next_far` flag of the lone service row at `now`.
    fn next_far_of(m: &DashboardModel, now: Instant) -> bool {
        let v = view(m, now);
        service_rows(&v)[0].next_far
    }

    #[test]
    fn armed_scheduler_renders_a_bare_countdown() {
        // ADR-0070 Proof-1: an Idle scheduler with a next-run deadline renders the bare
        // countdown (no `~`), ticking off the front-end clock. A whole 12 minutes drops the
        // zero seconds component, so the two-unit form still reads `12m` here.
        let mut m = next_model(Badge::Idle);
        let now = Instant::now();
        m.cards[0].next_run_at = Some(now + Duration::from_secs(12 * 60));
        m.cards[0].is_poller = false;
        assert_eq!(next_of(&m, now), "12m");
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
        m.set_started_tod(14 * 3600 + 40 * 60); // launch reads 14:40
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
    fn armed_poller_renders_a_bare_countdown() {
        // ADR-0070 §4b (sigil dropped): an Idle **poller**'s `Next` renders the bare
        // countdown, identical in form to a scheduler's — `is_poller` is no longer read by
        // `next_cell`, so the two forms are the same.
        let mut m = next_model(Badge::Idle);
        let now = Instant::now();
        m.cards[0].next_run_at = Some(now + Duration::from_secs(40));
        m.cards[0].is_poller = true;
        assert_eq!(next_of(&m, now), "40s");
    }

    #[test]
    fn a_running_service_has_a_blank_next_and_a_live_elapsed() {
        // The complementary rule (§5): a busy row shows Elapsed and a blank `Next`, even if a
        // stale deadline lingers — `next_cell` gates on `Badge::Idle`, so exactly one timing
        // cell is live.
        let mut m = next_model(Badge::Busy);
        let now = Instant::now();
        m.cards[0].in_flight_since = Some(now);
        m.cards[0].next_run_at = Some(now + Duration::from_secs(600)); // stale, must not show
        let v = view(&m, now + Duration::from_secs(5));
        let row = service_rows(&v)[0];
        assert_eq!(row.next, "", "a running row's Next is blank");
        assert_eq!(
            elapsed_of(row),
            Some("5s".to_string()),
            "a running row's `▶ Busy` badge shows a ticking elapsed",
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
        m.cards[0].queue = "ops::heavy".to_string();

        m.apply(
            crate::event::ServiceEvent::Queued {
                service: "svc".into(),
                queue: "ops::heavy".into(),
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
        assert_eq!(card.queue, "ops::heavy", "the lane the engine named");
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
    fn stopped_and_crashed_services_render_a_blank_next() {
        // Stopped/crashed carry no next-run deadline (the model clears it off-Idle), so
        // their `Next` is blank — never a `—`.
        for badge in [Badge::Stopped, Badge::Crashed] {
            let mut m = next_model(badge);
            m.cards[0].next_run_at = None;
            assert_eq!(next_of(&m, m.started), "", "{badge:?} renders a blank Next");
        }
    }

    #[test]
    fn a_no_schedule_idle_service_renders_a_blank_next() {
        // A `watch`/`webhook`/`none` service never reports a next run ⇒ `next_run_at ==
        // None`, so an Idle-but-unscheduled row is blank. One case covers all three — the
        // render is kind-blind (it reads only the deadline + poller bit).
        let mut m = next_model(Badge::Idle);
        m.cards[0].next_run_at = None;
        assert_eq!(next_of(&m, m.started), "");
    }

    #[test]
    fn a_group_header_renders_a_blank_next() {
        // ADR-0070 §4: a group header's `Next` is blank — no min-of-members aggregate (the
        // `7f34894` lesson). Even with an armed member below it, the header cell is empty.
        let mut m = grouped();
        m.cards[0].badge = Badge::Idle;
        m.cards[0].next_run_at = Some(m.started + Duration::from_secs(300));
        let v = view(&m, m.started);
        assert!(matches!(v.rows[0].kind, RowKind::Group { .. }));
        assert_eq!(v.rows[0].next, "", "the group header's Next is blank");
    }

    #[test]
    fn next_cell_renders_the_two_unit_form() {
        // ADR-0070 §3 (amended): the countdown carries the same two-largest-unit shape as every
        // other duration on the board, so a run 100s out reads `1m 40s`, not the old coarse
        // `1m`. Driven through the real `next_cell` seam (not the formatter) so it proves what
        // the *cell* renders, across every tier boundary and ceiling.
        let cases = [
            (0u64, "0s"),
            (40, "40s"),                      // AC: under a minute is bare seconds
            (59, "59s"),                      // the sub-minute ceiling
            (60, "1m"),                       // a whole unit still drops the zero low component
            (100, "1m 40s"),                  // AC: 100 seconds away
            (59 * 60 + 59, "59m 59s"),        // the minutes ceiling — the widest sub-hour token
            (6000, "1h 40m"),                 // AC: 100 minutes away
            (23 * 3600 + 59 * 60, "23h 59m"), // the hours ceiling
            (86_400, "1d"),
            (86_400 + 23 * 3600, "1d 23h"),
        ];
        for (secs, want) in cases {
            let mut m = next_model(Badge::Idle);
            let now = Instant::now();
            m.cards[0].next_run_at = Some(now + Duration::from_secs(secs));
            assert_eq!(next_of(&m, now), want, "a run {secs}s out");
        }
    }

    /// The `liveness` cell of the lone service row at `now`.
    fn liveness_of(m: &DashboardModel, now: Instant) -> String {
        let v = view(m, now);
        service_rows(&v)[0].liveness.clone()
    }

    /// The `liveness_stale` flag of the lone service row at `now`.
    fn liveness_stale_of(m: &DashboardModel, now: Instant) -> bool {
        let v = view(m, now);
        service_rows(&v)[0].liveness_stale
    }

    #[test]
    fn liveness_cell_stale_flips_across_the_window() {
        // The staleness bit turns on the named `ACTIVITY_FRESH_WINDOW` threshold. Age the
        // cell to just under and just over the window (offsets derived *from* the const, not a
        // hand-typed 5-min literal), and assert `.stale` flips while `.text` stays the bare
        // `format_elapsed` output on both sides — the emphasis is a real, single-sourced cut, and
        // the cell *is* the formatter (pinned to it, not to a literal that would re-couple the
        // offsets to a hand-typed 5 min).
        let t0 = Instant::now();
        let one = Duration::from_secs(1);
        let just_under = liveness_cell(None, Some(t0), false, t0 + (ACTIVITY_FRESH_WINDOW - one));
        let just_over = liveness_cell(None, Some(t0), false, t0 + (ACTIVITY_FRESH_WINDOW + one));
        assert!(
            !just_under.stale,
            "one second inside the window keeps full weight"
        );
        assert!(just_over.stale, "one second past the window recedes");
        assert_eq!(
            just_under.text,
            format_elapsed(ACTIVITY_FRESH_WINDOW - one),
            "the cell inside the window is the bare age: {just_under:?}"
        );
        assert_eq!(
            just_over.text,
            format_elapsed(ACTIVITY_FRESH_WINDOW + one),
            "…and so is the cell past it: {just_over:?}"
        );
        // Right on the boundary is full weight (strict `>`, so the edge is not stale).
        assert!(
            !liveness_cell(None, Some(t0), false, t0 + ACTIVITY_FRESH_WINDOW).stale,
            "the window edge itself still keeps full weight"
        );
    }

    #[test]
    fn liveness_stale_in_a_realistic_mixed_frame() {
        // Two services in one frame — `printouts` last active 27s ago (fresh) and an idle
        // service last active 37m ago (stale) — read the two bands together. The stale row recedes;
        // the fresh one keeps full weight, in the same render. Realistic (multi-row, both text
        // bands), not `foo`/`bar`.
        let mut m = grouped(); // web.conf = s1 (cards[0]) + s2 (cards[2])
        m.cards[0].name = "printouts".to_string();
        let t0 = Instant::now();
        let now = t0 + Duration::from_secs(37 * 60);
        m.cards[0].last_activity_at = Some(now - Duration::from_secs(27)); // 27s ago — fresh
        m.cards[2].last_activity_at = Some(t0); // 37m ago — stale
        let v = view(&m, now);
        let rows = service_rows(&v);
        let fresh = rows.iter().find(|r| r.name == "printouts").unwrap();
        let stale = rows.iter().find(|r| r.name == "s2").unwrap();
        assert_eq!(fresh.liveness, "27s");
        assert!(!fresh.liveness_stale, "a 27s age keeps full weight");
        assert_eq!(stale.liveness, "37m");
        assert!(stale.liveness_stale, "a 37m age recedes to the base");
    }

    #[test]
    fn next_far_in_a_realistic_mixed_frame() {
        // Two Idle services in one frame — one due in 45s (soon) and another in 59m (far) —
        // read the two bands together. The far row's `Next` recedes; the soon one keeps full
        // weight, in the same render. Both text bands, multi-row, not `foo`/`bar`.
        let mut m = grouped(); // web.conf = s1 (cards[0]) + s2 (cards[2])
        m.cards[0].name = "printouts".to_string();
        for c in &mut m.cards {
            c.badge = Badge::Idle;
        }
        let now = Instant::now();
        m.cards[0].next_run_at = Some(now + Duration::from_secs(45)); // 45s out — soon
        m.cards[2].next_run_at = Some(now + Duration::from_secs(59 * 60)); // 59m out — far
        let v = view(&m, now);
        let rows = service_rows(&v);
        let soon = rows.iter().find(|r| r.name == "printouts").unwrap();
        let far = rows.iter().find(|r| r.name == "s2").unwrap();
        assert_eq!(soon.next, "45s");
        assert!(!soon.next_far, "45s away keeps full weight");
        assert_eq!(far.next, "59m");
        assert!(far.next_far, "59m away recedes");
    }

    #[test]
    fn next_far_flips_across_the_soon_window() {
        // The same card read at `NEXT_SOON_WINDOW − 1s` (just
        // under ⇒ imminent, full weight), at the window edge (strict `>`, so the edge itself is
        // still full weight), and at `+ 1s` (just over ⇒ far, recedes). Offsets are derived from
        // the const, not a literal. The text stays well-formed on every side.
        let mut m = next_model(Badge::Idle);
        let t0 = Instant::now();
        let sec = Duration::from_secs(1);
        m.cards[0].next_run_at = Some(t0 + (NEXT_SOON_WINDOW + sec));
        // Read from a fixed deadline by advancing the render `now`, so the countdown shrinks
        // across the window exactly as the heartbeat drives it.
        assert!(
            !next_far_of(&m, t0 + sec + sec),
            "just under the window ⇒ imminent, full weight"
        );
        assert!(
            !next_far_of(&m, t0 + sec),
            "the window edge itself is full weight (strict `>`)"
        );
        assert!(next_far_of(&m, t0), "just over the window ⇒ far, recedes");
    }

    #[test]
    fn next_far_is_false_for_a_blank_or_overdue_cell() {
        // The blank boundary carries no emphasis: a never-scheduled card (blank `Next`) is never
        // far. And an overdue deadline saturates to a 0s countdown, which is `<= window` ⇒ full
        // weight (an about-to/overdue run should draw the eye), matching the `0s` text there.
        let mut m = next_model(Badge::Idle);
        let now = Instant::now();
        assert_eq!(next_of(&m, now), "", "no schedule ⇒ blank Next");
        assert!(!next_far_of(&m, now), "a blank Next cell never dims");
        m.cards[0].next_run_at = Some(now - Duration::from_secs(5)); // 5s overdue
        assert_eq!(next_of(&m, now), "0s", "an overdue deadline reads 0s");
        assert!(
            !next_far_of(&m, now),
            "an overdue 0s countdown stays full weight"
        );
    }

    #[test]
    fn liveness_stale_is_time_driven_off_the_heartbeat() {
        // The dim flips as the clock (the heartbeat `now`) crosses the window — one card
        // active at `t0`, read at `WINDOW − 60s` (still full weight) then `WINDOW + 60s` (receded),
        // with no new emission, exactly like the age text ticks between emissions.
        let mut m = next_model(Badge::Idle);
        let t0 = Instant::now();
        let minute = Duration::from_secs(60);
        m.cards[0].last_activity_at = Some(t0);
        assert!(
            !liveness_stale_of(&m, t0 + (ACTIVITY_FRESH_WINDOW - minute)),
            "before the window closes, the cell keeps full weight"
        );
        assert!(
            liveness_stale_of(&m, t0 + (ACTIVITY_FRESH_WINDOW + minute)),
            "the heartbeat carries `now` past the window ⇒ the cell dims with no new emission"
        );
    }

    #[test]
    fn liveness_stale_is_false_for_a_blank_never_active_cell() {
        // The blank boundary carries no emphasis: a never-active parked card (blank cell) is never
        // stale — no age ⇒ no dim. (The open-leaf blank is covered by the freeze test.)
        let m = next_model(Badge::Idle);
        assert!(
            !liveness_stale_of(&m, Instant::now()),
            "a never-active blank cell never dims"
        );
    }

    #[test]
    fn liveness_is_blank_until_the_service_is_active_then_now_at_now() {
        // The whole cell turns on this boundary. A never-active,
        // parked card (both anchors `None`) renders `""`; a parked card active *right now* (an
        // anchor at `now`) renders `"now"` (a sub-second age is `now`, not the meaningless
        // `0s`), NOT blank — active-just-now is distinct from never-active.
        let mut m = next_model(Badge::Idle);
        let now = Instant::now();
        assert_eq!(liveness_of(&m, now), "", "never active, parked ⇒ blank");
        m.cards[0].last_activity_at = Some(now);
        assert_eq!(
            liveness_of(&m, now),
            "now",
            "active just now, parked ⇒ now, not 0s and not blank"
        );
    }

    #[test]
    fn liveness_age_ticks_on_the_heartbeat_between_emissions() {
        // AC "refreshes on emission, ticks between": for a busy service, advancing the shared
        // `now` grows the `Last Activity` age off the 1 Hz heartbeat — the age climbs
        // `5s → 1m → 2h` (the two-unit `format_elapsed` shape, secs below the hour, dropped
        // above it; a whole unit drops the trailing zero), the "running but quiet, go look"
        // signal. A fresh stamp resets the age back
        // toward `0s`. The run elapsed no longer folds into this cell (it rides the `▶ Busy`
        // badge now), so the cell is a bare `{age}`. (Forward-only `Instant` arithmetic: the
        // anchor is `t0` and every read is `t0 + Δ`, so a freshly-booted `CLOCK_MONOTONIC` never
        // underflows.)
        let mut m = next_model(Badge::Busy);
        let t0 = Instant::now();
        m.cards[0].in_flight_since = Some(t0);
        m.cards[0].last_activity_at = Some(t0);
        assert_eq!(
            liveness_of(&m, t0 + Duration::from_secs(5)),
            "5s",
            "the age reads 5s"
        );
        // 60s in, no new emission → the heartbeat ticks the age into the minute band (secs shown).
        assert_eq!(
            liveness_of(&m, t0 + Duration::from_secs(60)),
            "1m",
            "the age grows off the shared `now` with no new stamp"
        );
        // A quiet-for-hours run reads coarse hours — secs dropped above the hour.
        assert_eq!(liveness_of(&m, t0 + Duration::from_secs(2 * 3600)), "2h");
        // A fresh emission re-anchors the age near zero (the badge elapsed keeps climbing
        // independently — the gap that flags a long silent run).
        m.cards[0].last_activity_at = Some(t0 + Duration::from_secs(2 * 3600));
        assert_eq!(
            liveness_of(&m, t0 + Duration::from_secs(2 * 3600 + 8)),
            "8s"
        );
    }

    #[test]
    fn liveness_cell_freezes_age_under_an_open_leaf() {
        // The seam branch: an in-flight `Last Activity` cell with an open command leaf drops the
        // climbing age entirely (a running command is not dead air) and reads `now` (active right
        // now); without the leaf it shows the bare `{age}` (the run elapsed rides the badge,
        // not this cell). The `leaf_open` flag is consulted *only* when in-flight — an idle
        // age-only cell ignores it.
        let t0 = Instant::now();
        let anchor = t0; // last output a long time before `now`
        let since = t0; // run started at `t0`
        let now = t0 + Duration::from_secs(884); // 14m 44s — the live `… | tail` case
        assert_eq!(
            liveness_cell(Some(since), Some(anchor), false, now).text,
            "14m 44s",
            "no open leaf ⇒ the silent age climbs (the dead-air signal)"
        );
        let frozen = liveness_cell(Some(since), Some(anchor), true, now);
        assert_eq!(
            frozen.text, "now",
            "an open leaf reads `now`, dropping the climbing age entirely — a command is executing \
             (the badge carries the elapsed)"
        );
        assert!(
            !frozen.stale,
            "a `now` (open-leaf) cell never dims, even at an old anchor: {frozen:?}"
        );
        // Defensive: in-flight with an open leaf but no anchor yet — nothing to age from and no
        // leaf output to call `now`, so this distinct arm stays blank.
        assert_eq!(
            liveness_cell(Some(since), None, true, now).text,
            "",
            "an open leaf with no anchor yet stays blank"
        );
        // Not in-flight: `leaf_open` is inert — the idle age-only cell is unaffected.
        assert_eq!(
            liveness_cell(None, Some(anchor), true, now).text,
            "14m 44s",
            "leaf_open is ignored when nothing is in flight"
        );
    }

    #[test]
    fn liveness_cell_now_is_fresh_past_the_window() {
        // AC: the `now` cell (in-flight + open leaf + anchor) reads FRESH even when the underlying
        // silence has run past `ACTIVITY_FRESH_WINDOW` — an executing command is the freshest
        // possible state, so a long buffered `… | tail` (anchor stamped once, then quiet for
        // minutes) must glow, not dim. Offsets derived *from* the const, mirroring
        // `liveness_cell_stale_flips_across_the_window`.
        let t0 = Instant::now();
        let now = t0 + (ACTIVITY_FRESH_WINDOW + Duration::from_secs(60)); // well past the window
        let cell = liveness_cell(Some(t0), Some(t0), true, now);
        assert_eq!(cell.text, "now", "an open-leaf cell reads `now`: {cell:?}");
        assert!(
            !cell.stale,
            "`now` is forced fresh even {}s of silence past the window: {cell:?}",
            (ACTIVITY_FRESH_WINDOW + Duration::from_secs(60)).as_secs()
        );
        // Contrast: the same old anchor with the leaf *closed* is genuine dead air, and dims.
        assert!(
            liveness_cell(Some(t0), Some(t0), false, now).stale,
            "with no open leaf the same silence past the window recedes"
        );
    }

    #[test]
    fn liveness_cell_sub_second_age_reads_now() {
        // A resting/gap age under a second reads `now` (an age of zero seconds *is* now —
        // never the meaningless `0s`), and it reads fresh; 1s and up climb as a duration. The
        // seam is one map, so both age-bearing arms — resting `(None, Some)` and in-flight with a
        // closed leaf `(Some, Some) if !leaf_open` — fold identically.
        let t0 = Instant::now();
        for leg in [
            // (in_flight_since, label)
            (None, "resting"),
            (Some(t0), "in-flight, no open leaf"),
        ] {
            let (since, label) = leg;
            // Exactly zero and a realistic non-zero-but-sub-second offset both read `now`.
            let at_zero = liveness_cell(since, Some(t0), false, t0);
            assert_eq!(at_zero.text, "now", "{label}: an age of 0s reads `now`");
            assert!(!at_zero.stale, "{label}: a sub-second `now` reads fresh");
            let mid_band = liveness_cell(since, Some(t0), false, t0 + Duration::from_millis(700));
            assert_eq!(
                mid_band.text, "now",
                "{label}: a 700ms age is still sub-second ⇒ `now`"
            );
            assert!(!mid_band.stale, "{label}: a 700ms `now` reads fresh");
            // The 1s boundary and beyond render the duration as before.
            for (offset, want) in [
                (Duration::from_secs(1), "1s"),
                (Duration::from_secs(27), "27s"),
                (Duration::from_secs(61), "1m 1s"),
            ] {
                assert_eq!(
                    liveness_cell(since, Some(t0), false, t0 + offset).text,
                    want,
                    "{label}: {}s reads the duration, not `now`",
                    offset.as_secs()
                );
            }
        }
    }

    #[test]
    fn busy_service_liveness_hides_climbing_age_while_cmd_runs() {
        // End-to-end through the service-row render: a busy card runs a long silent `run_cmd`
        // (the leaf opens once, stamps the anchor, then emits nothing). The row's `Last Activity`
        // must read `now` — no climbing age — while the badge still shows the ticking elapsed
        // (`elapsed_of == Some`), the whole point of the card. When the leaf closes, the genuine
        // inter-command gap age reappears and grows.
        let mut m = next_model(Badge::Busy);
        let t0 = Instant::now();
        m.cards[0].in_flight_since = Some(t0);
        open_cmd(&mut m, "svc", 1);
        // A stale anchor: without the freeze this would read `14m 44s`.
        m.cards[0].last_activity_at = Some(t0);
        let now = t0 + Duration::from_secs(884); // 14m 44s into the buffered command
        let v = view(&m, now);
        let row = service_rows(&v)[0];
        assert_eq!(
            row.liveness, "now",
            "a silently-executing command is active right now — the age reads `now`"
        );
        assert!(
            !row.liveness_stale,
            "the `now` cell glows fresh even 14m 44s past the anchor (an active command)"
        );
        assert_eq!(
            elapsed_of(row),
            Some("14m 44s".to_string()),
            "the badge still shows the run clock while the age is frozen"
        );

        // The command finishes — the gap age reappears (re-anchored at the close) and climbs.
        close_cmd(&mut m, "svc", 1);
        m.cards[0].last_activity_at = Some(now); // the close re-stamped the anchor
        let later = now + Duration::from_secs(30); // 30s into the gap before the next command
        let v = view(&m, later);
        let row = service_rows(&v)[0];
        assert_eq!(
            row.liveness, "30s",
            "with no open leaf the inter-command gap is real dead air and climbs"
        );
        assert_eq!(
            elapsed_of(row),
            Some("15m 14s".to_string()),
            "the badge elapsed climbs through the gap too"
        );
    }

    #[test]
    fn group_and_service_liveness_freeze_together_under_an_open_leaf() {
        // Parity (crates/app/src/parity.rs posture — one fixture, both surfaces): a group whose
        // sole in-flight member runs an open `Cmd` reads `now` on BOTH the group-header row's
        // Liveness and the member row's, off the one `liveness_cell` seam (the header via
        // `GroupRollup.any_leaf_open`, the member via `card.trace.has_open_leaf`). Neither may
        // drift: both read `now` while the leaf runs, both regain the gap age once it closes.
        let mut m = grouped(); // web.conf = s1 (cards[0]) + s2 (cards[2])
        let t0 = m.started;
        let s1 = m.cards[0].name.clone();
        // Only s1 is in flight, running a silent command; s2 stays idle.
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since = Some(t0);
        open_cmd(&mut m, &s1, 1);
        m.cards[0].last_activity_at = Some(t0);
        let now = t0 + Duration::from_secs(884);

        let member_liveness = |v: &ListView| {
            service_rows(v)
                .into_iter()
                .find(|r| r.name == s1)
                .expect("s1 row")
                .liveness
                .clone()
        };
        let v = view(&m, now);
        // Row 0 is the web.conf header; the member row is s1 among the service rows.
        let header = v.rows[0].liveness.clone();
        let member = member_liveness(&v);
        assert_eq!(
            header, "now",
            "the group header reads `now` with its busy member (active right now)"
        );
        assert_eq!(
            member, "now",
            "the member row reads `now` too — both drop the climbing age"
        );

        // Close the leaf — the age reappears on both surfaces (re-anchored at the close).
        close_cmd(&mut m, &s1, 1);
        m.cards[0].last_activity_at = Some(now);
        let later = now + Duration::from_secs(30);
        let v = view(&m, later);
        let header = v.rows[0].liveness.clone();
        let member = member_liveness(&v);
        assert_eq!(header, "30s", "the group age reappears in the gap");
        assert_eq!(member, "30s", "the member age reappears in the gap too");
    }

    #[test]
    fn group_and_service_liveness_read_now_for_a_sub_second_age() {
        // Parity (crates/app/src/parity.rs posture — one fixture, both surfaces): a group whose
        // sole idle member last acted a sub-second ago reads `now` on BOTH the group-header row's
        // Liveness (the rollup's `latest_activity`) and the member row's (the card's
        // `last_activity_at`), off the one `liveness_cell` seam — the resting sub-second case, not
        // the executing-leaf one. A 700ms age (a realistic non-zero-but-sub-second gap, not the
        // trivial exact-zero) folds to `now` on both, so neither surface leaks a bare `0s`.
        let mut m = grouped(); // web.conf = s1 (cards[0]) + s2 (cards[2])
        let t0 = m.started;
        let s1 = m.cards[0].name.clone();
        m.cards[0].badge = Badge::Idle;
        m.cards[0].last_activity_at = Some(t0);
        let now = t0 + Duration::from_millis(700);

        let member_liveness = |v: &ListView| {
            service_rows(v)
                .into_iter()
                .find(|r| r.name == s1)
                .expect("s1 row")
                .liveness
                .clone()
        };
        let v = view(&m, now);
        // Row 0 is the web.conf header; the member row is s1 among the service rows.
        let header = v.rows[0].liveness.clone();
        let member = member_liveness(&v);
        assert_eq!(
            header, "now",
            "the group header folds a sub-second age to `now`"
        );
        assert_eq!(
            member, "now",
            "the member row reads `now` too — the same seam"
        );
        assert!(
            !header.contains("0s") && !member.contains("0s"),
            "neither surface leaks the meaningless `0s`: {header:?} / {member:?}"
        );
    }

    #[test]
    fn an_idle_service_shows_its_last_run_final_output_age() {
        // An Idle service that last emitted output
        // (its last run's closing output, seeded live or by backfill) reads just that age, no
        // `busy …` — the anchor is not cleared when the run completes, so a parked service
        // answers "how long since anything happened here". Anchor at `t0`, read 2h forward.
        let mut m = next_model(Badge::Idle);
        let t0 = Instant::now();
        m.cards[0].last_activity_at = Some(t0);
        assert_eq!(liveness_of(&m, t0 + Duration::from_secs(2 * 3600)), "2h");
    }

    #[test]
    fn an_empty_model_yields_a_header_and_no_rows() {
        let m = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        let v = view(&m, m.started);
        assert!(v.rows.is_empty());
        assert_eq!(v.header.status, HeaderStatus::Counts { alive: 0, total: 0 });
        // No services ⇒ a calm `0 up` (alive == total, so no `down`).
        assert!(
            plan_header(&v.header, 200).left_rest.ends_with("· 0 up"),
            "got {:?}",
            plan_header(&v.header, 200).left_rest,
        );
    }

    #[test]
    fn many_services_each_get_a_row() {
        let cards = (0..40)
            .map(|i| CardModel::seed(format!("svc_{i}"), "Manual", false))
            .collect();
        let m = DashboardModel::seed("afkd.conf", Instant::now(), cards);
        let v = view(&m, m.started);
        // 40 empty-group (bare, un-namespaced) services each render as a top-level row, with no
        // group header — so 40 rows, one per service.
        assert_eq!(v.rows.len(), 40);
        let sr = service_rows(&v);
        assert_eq!(sr.len(), 40);
    }

    #[test]
    fn a_fresh_card_renders_the_starting_badge_glyph_and_label() {
        let m = model();
        let v = view(&m, m.started);
        // A freshly seeded card is `starting` (arming) until `service_armed` lands it idle.
        let sr = service_rows(&v);
        assert_eq!(badge_of(sr[0]), Badge::Starting);
        assert_eq!(badge_of(sr[0]).label(), "Starting");
        assert_eq!(badge_of(sr[0]).glyph(), '◌');
    }

    #[test]
    fn badges_render_the_state_vocabulary() {
        assert_eq!(Badge::Starting.label(), "Starting");
        assert_eq!(Badge::Idle.label(), "Idle");
        assert_eq!(Badge::Queued.label(), "Queued");
        assert_eq!(Badge::Checking.label(), "Checking");
        assert_eq!(Badge::Busy.label(), "Busy");
        assert_eq!(Badge::Stopping.label(), "Stopping");
        assert_eq!(Badge::Stopped.label(), "Stopped");
        assert_eq!(Badge::Crashed.label(), "Crashed");
        // All glyphs are the authored state-vocabulary set the table renders.
        for b in [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            assert!(['●', '▷', '◎', '▶', '✕', '■', '□', '◌'].contains(&b.glyph()));
        }
    }

    #[test]
    fn state_glyphs_are_pinned_to_codepoints() {
        // Alignment is load-bearing (ADR-0025): this is a REGRESSION PIN — it ties each
        // state-cell glyph to a known codepoint so a careless swap is caught. This set is
        // the deliberate authored vocabulary and is NOT uniformly East Asian Width Narrow:
        // `▶`(U+25B6), `▷`(U+25B7), `■`(U+25A0), `□`(U+25A1), `◎`(U+25CE) and the pre-existing
        // `●`(U+25CF) are EAW=Ambiguous, so a CJK-wide / emoji-first terminal *may* render them
        // double-width. The single-width guarantee is therefore best-effort (holds on
        // non-CJK / ambiguous=narrow terminals, the common default); `✕`(U+2715) and
        // `◌`(U+25CC) are unambiguously Narrow. The old `►`(U+25BA) / `◓`(U+25D3) /
        // `◒`(U+25D2) / `✗`(U+2717) forms are gone (the forbidden check below pins that).
        // Keyed by the actual variant, so every arm of `Badge::glyph()` — Crashed
        // included — is tied to its exact codepoint here (the pin bites the fn, not a
        // literal repeated back to itself).
        let pinned = [
            (Badge::Idle, '●', 0x25CF), // BLACK CIRCLE (EAW=Ambiguous; best-effort, see above)
            (Badge::Busy, '▶', 0x25B6), // BLACK RIGHT-POINTING TRIANGLE (EAW=Ambiguous)
            // WHITE RIGHT-POINTING TRIANGLE (EAW=Ambiguous) — `Busy`'s hollow twin.
            (Badge::Queued, '▷', 0x25B7),
            // BULLSEYE (EAW=Ambiguous) — a circle, so it arms; hollow-target, so it looks.
            (Badge::Checking, '◎', 0x25CE),
            (Badge::Crashed, '✕', 0x2715),  // MULTIPLICATION X (EAW=N)
            (Badge::Stopping, '■', 0x25A0), // BLACK SQUARE (EAW=Ambiguous)
            (Badge::Stopped, '□', 0x25A1),  // WHITE SQUARE (EAW=Ambiguous)
            (Badge::Starting, '◌', 0x25CC), // DOTTED CIRCLE (EAW=N)
        ];
        for (badge, glyph, codepoint) in pinned {
            assert_eq!(
                badge.glyph(),
                glyph,
                "{badge:?} drifted from its pinned glyph"
            );
            assert_eq!(
                glyph as u32, codepoint,
                "glyph {glyph:?} drifted from its pinned codepoint"
            );
            // A single `char` is always one Unicode scalar; the pin above is the
            // regression guard. All chosen glyphs are in the BMP (≤ 3 UTF-8 bytes).
            assert!(glyph.len_utf8() <= 3, "BMP glyph, one cell");
        }
        // The superseded forms no longer appear in any state cell.
        for old in ['►', '◓', '◒', '✗'] {
            assert!(
                ![
                    Badge::Starting,
                    Badge::Idle,
                    Badge::Busy,
                    Badge::Stopping,
                    Badge::Stopped,
                    Badge::Crashed,
                ]
                .iter()
                .any(|b| b.glyph() == old),
                "the superseded glyph {old:?} must not appear in a state cell",
            );
        }
    }

    #[test]
    fn a_transient_run_fault_counts_but_keeps_the_service_idle() {
        let mut m = model();
        let t = m.started;
        // One ok, then one failed → 2 runs, 1 fail.
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "deploy_stage".into(),
                elapsed: Duration::ZERO,
            },
            t,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "deploy_stage".into(),
                reason: "boom".into(),
                elapsed: Duration::ZERO,
            },
            t,
        );
        let v = view(&m, t);
        let sr = service_rows(&v);
        // The runs/fail counters (now info-view-only, ADR-0030) still fold as before; the
        // list no longer shows them, but the fold's correctness is unchanged.
        assert_eq!(m.cards[0].runs, 2);
        assert_eq!(m.cards[0].fail, 1);
        // A transient run fault does NOT change service state: the service stays armed
        // and returns to `idle`; only the fail count records the fault.
        assert_eq!(badge_of(sr[0]), Badge::Idle);
        assert_eq!(badge_of(sr[0]).label(), "Idle");
        assert_eq!(badge_of(sr[0]).glyph(), '●');
    }

    #[test]
    fn a_swallowed_diagnostic_bumps_errors_not_fail_and_keeps_state() {
        let mut m = model();
        let t = m.started;
        // A healthy card with no failures.
        assert_eq!(m.cards[0].fail, 0);
        // A swallowed trigger diagnostic bumps the internal `errors` tally but NOT the
        // per-run `fail` count, so a healthy service that merely had a background poll
        // hiccup never reads as broken (the healthy-service invariant, ADR-0030 §B). Both
        // counters live on the info view now, not the list row.
        m.apply(
            ServiceEvent::Errored {
                service: "deploy_stage".into(),
                reason: "afkd: board unreachable".into(),
            },
            t,
        );
        assert_eq!(
            m.cards[0].fail, 0,
            "a swallowed diagnostic is not a run fault"
        );
        assert_eq!(m.cards[0].errors, 1, "it bumps the separate errors tally");
        let v = view(&m, t);
        let sr = service_rows(&v);
        // A swallowed diagnostic is transient: it does NOT change service state (the card
        // keeps its prior badge).
        assert_eq!(badge_of(sr[0]), Badge::Starting);
    }

    #[test]
    fn liveness_shows_the_for_elapsed_for_a_busy_service_and_is_blank_otherwise() {
        let mut m = model();
        let t = m.started;
        // Park the second card to `Idle` — a normal armed, waiting service — so it is the
        // genuinely-idle comparison below (a bare seed is `Starting`, which now carries a
        // dwell elapsed and would not be the "never-active, no elapsed" case).
        m.cards[1].badge = Badge::Idle;
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        // 134s into the current run → the elapsed rides the `▶ Busy` badge as "2m 14s"
        // (word-form, two largest units). `RunStarted` stamps neither `last_activity_at` nor an
        // output, so this busy row has no age anchor yet — its `Last Activity` cell is blank
        // (the elapsed moved to the badge, it did not vanish).
        let v = view(&m, t + Duration::from_secs(134));
        let sr = service_rows(&v);
        assert_eq!(badge_of(sr[0]), Badge::Busy);
        assert_eq!(badge_of(sr[0]).label(), "Busy");
        assert_eq!(elapsed_of(sr[0]), Some("2m 14s".to_string()));
        assert_eq!(sr[0].liveness, "");
        // The idle, never-active service shows an empty badge elapsed and an empty Last Activity
        // cell (no run, no output).
        assert_eq!(elapsed_of(sr[1]), None);
        assert_eq!(sr[1].liveness, "");
    }

    #[test]
    fn footer_key_glyphs_stay_canonical() {
        // Drift guard (keybinding-glyph casing card): every named/modifier key in the list
        // footer spells its glyph in the help overlay's canonical Title-case form — no
        // lowercase `ctrl-`/`enter`/`esc` may creep back into a `Hint::Key` cell. Cover the
        // group footer expanded (`Enter/h`) and collapsed (`Enter/l`) plus the service footer
        // (`Ctrl+R`, `g/G`).
        let mut g = grouped();
        g.apply_intent(crate::model::UiIntent::SelectFirst); // group header, expanded
        crate::legend::assert_canonical_key_glyphs(&view(&g, g.started).footer);
        g.apply_intent(crate::model::UiIntent::ToggleCollapse); // collapsed → `Enter/l`
        crate::legend::assert_canonical_key_glyphs(&view(&g, g.started).footer);
        let m = model(); // a service row is selected
        crate::legend::assert_canonical_key_glyphs(&view(&m, m.started).footer);
        // …and the queue-lane arm, whose two verbs bind an arrow beside their letter — the
        // one place a lane footer could grow a lowercase `left`/`right`.
        let mut q = queue_board();
        q.apply_intent(crate::model::UiIntent::SelectLast);
        crate::legend::assert_canonical_key_glyphs(&view(&q, q.started).footer);
    }

    #[test]
    fn a_rebound_stop_key_shows_in_the_list_footer() {
        // A `keys {}` block that moves `service_stop` off `x` moves the
        // footer glyph with it — on the plain stop, on the wedged force-stop, and on the
        // group fan-out — with no stale `x` left anywhere.
        let keymap = keymap_of("keys { overview { service_stop [ \"d\" ] } }");
        let keys = Keys::from(&keymap);
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let idle = crate::legend::render_text(&list_view(&m, m.started, keys).footer);
        assert!(idle.contains("d stop"), "the bound key is shown: {idle}");
        assert!(!idle.contains("x stop"), "no stale glyph: {idle}");
        // The wedged `Stopping` slot advertises the same (rebound) key.
        let mut wedged = model();
        wedged.apply(
            ServiceEvent::Stopping {
                service: "deploy_stage".into(),
            },
            wedged.started,
        );
        let wedged = crate::legend::render_text(&list_view(&wedged, wedged.started, keys).footer);
        assert!(
            wedged.contains("d force-stop") && !wedged.contains("x force-stop"),
            "the force-stop slot tracks the rebind: {wedged}"
        );
        // And so does the group row's fan-out hint.
        let mut g = grouped();
        g.cards[0].badge = Badge::Idle; // an eligible member, so the group advertises stop
        g.apply_intent(crate::model::UiIntent::SelectFirst);
        let group = crate::legend::render_text(&list_view(&g, g.started, keys).footer);
        assert!(
            group.contains("d stop") && !group.contains("x stop"),
            "the group fan-out tracks the rebind: {group}"
        );
    }

    #[test]
    fn a_rebound_filter_key_shows_in_the_prompt_and_affordance() {
        // The two prose sites (`Bare` hints, not key cells): the typing prompt's leading
        // glyph is `overview.filter` and the active affordance carries both `filter` and
        // `filter_clear`. A prose-embedded key is a key — it tracks a rebind like any cell.
        // The needle is a realistic unicode one, so the prose is exercised with content that
        // is not plain ASCII.
        let keymap = keymap_of("keys { overview { filter [ \"w\" ]; filter_clear [ \"z\" ] } }");
        let keys = Keys::from(&keymap);
        let mut m = model();
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dép".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        let typing = crate::legend::render_text(&list_view(&m, m.started, keys).footer);
        assert_eq!(typing, "w filter: dép_");
        m.apply_intent(crate::model::UiIntent::FilterConfirm);
        let active = crate::legend::render_text(&list_view(&m, m.started, keys).footer);
        assert!(
            active.ends_with(" · wdép (z)"),
            "the affordance names both bound keys, lowercased: {active}"
        );
        assert!(
            !active.contains("(esc)") && !active.contains(" · /"),
            "no stale prose glyph survives: {active}"
        );
    }

    #[test]
    fn the_footer_marks_its_category_seams() {
        // The seams are semantic, not arithmetic: every arm cuts along the keymap scopes —
        // actions · inspect · view · global — and `Ctrl+R reload` is `Scope::Global`, so it
        // sits with `? help`/`q quit` rather than mid-legend where the flat array had it.
        let categories = |footer: &[Hint]| -> Vec<String> {
            footer
                .split(|h| matches!(h, Hint::Break))
                .map(crate::legend::render_text)
                .collect()
        };
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        assert_eq!(
            categories(&view(&m, m.started).footer),
            [
                "s start  x stop  t run now  r restart  + widen  - narrow",
                "o output  i info  Enter peek",
                "g/G first/last  v flat  b busy ○  / find",
                "Ctrl+R reload  ? help  q quit",
            ]
        );
        // A `Starting` card can take none of the four, and its actions category is the
        // **same** four cells all the same — the category's *text* no longer moves with the
        // badge, only its weight does.
        let starting = model();
        assert_eq!(
            categories(&view(&starting, starting.started).footer),
            categories(&view(&m, m.started).footer),
            "the seams and their cells are a constant of the arm"
        );
        // The group arm: the fan-out operators, then the view keys (no inspect category).
        let mut g = grouped();
        g.cards[0].badge = Badge::Idle;
        g.apply_intent(crate::model::UiIntent::SelectFirst);
        assert_eq!(
            categories(&list_view_stock(&g, g.started).footer),
            [
                "s start  x stop  t run now  r restart  + widen  - narrow",
                "Enter/h collapse  H/L fold all  v flat  g/G first/last  b busy ○  / find",
                "Ctrl+R reload  ? help  q quit",
            ]
        );
        // The no-selection arm: no actions category at all.
        let mut empty = model();
        empty.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "zzz".chars() {
            empty.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        empty.apply_intent(crate::model::UiIntent::FilterConfirm);
        assert_eq!(
            categories(&view(&empty, empty.started).footer),
            [
                "o output  i info",
                "g/G first/last  b busy ○  / find",
                "Ctrl+R reload  ? help  q quit · /zzz (esc)",
            ]
        );
    }

    #[test]
    fn no_list_footer_glyph_survives_a_total_rebind() {
        // Rendered against a keymap where **every** action is rebound to a
        // unique pool char, no key character in the footer may still be a default literal —
        // across the whole branch matrix: the group row, a service row under each `Badge`,
        // the poisoned note, no selection, and both filter states (the two prose branches).
        let keymap = total_rebind();
        let keys = Keys::from(&keymap);
        let check = |m: &DashboardModel| {
            assert_no_literal_key_survives(&list_view(m, m.started, keys).footer);
        };
        let mut g = grouped();
        g.cards[0].badge = Badge::Idle; // an eligible member lights every group operator key
        g.cards[2].badge = Badge::Stopping;
        g.apply_intent(crate::model::UiIntent::SelectFirst);
        check(&g);
        g.apply_intent(crate::model::UiIntent::ToggleCollapse); // the collapsed group verb
        check(&g);
        // Every badge a service row can wear, folded from the event that produces it.
        for event in [
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            ServiceEvent::Stopping {
                service: "deploy_stage".into(),
            },
            ServiceEvent::Starting {
                service: "deploy_stage".into(),
            },
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
        ] {
            let mut m = model();
            m.apply(event, m.started);
            check(&m);
        }
        // No selection (an empty visible set), plus the two filter prose branches.
        let mut empty = model();
        empty.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "zzz".chars() {
            empty.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        check(&empty);
        empty.apply_intent(crate::model::UiIntent::FilterConfirm);
        check(&empty);
        let mut filtered = model();
        filtered.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dep".chars() {
            filtered.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        check(&filtered);
        filtered.apply_intent(crate::model::UiIntent::FilterConfirm);
        check(&filtered);
    }

    #[test]
    fn footer_advertises_reload_and_restart() {
        // The overhaul re-labels reload to `Ctrl+R` and keeps restart (`r`); the
        // footer also advertises `? help` now. Arm the selected card to a settled
        // (Idle) state first — `[r] restart` is now omitted while it is Starting.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert!(v.footer_text().contains("quit"));
        assert!(
            v.footer_text().contains("Ctrl+R reload"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("r restart"),
            "got {:?}",
            v.footer_text()
        );
        // ADR-0030/ADR-0068: `[i] info` rides alongside `[o] output` (the default run view) in
        // the contextual footer.
        assert!(
            v.footer_text().contains("o output"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("i info"),
            "got {:?}",
            v.footer_text()
        );
        // The `g/G` first/last jump (bound in the list view) is advertised on a service row
        // too; the half-page nav key is gone from the list — it belongs to the long log only.
        assert!(
            v.footer_text().contains("g/G first/last"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            !v.footer_text().contains("Ctrl+U/D"),
            "got {:?}",
            v.footer_text()
        );
        // The service-only activity-peek toggle is advertised (the Enter/Space peek is
        // otherwise undiscoverable).
        assert!(
            v.footer_text().contains("Enter peek"),
            "got {:?}",
            v.footer_text()
        );
        // Keys whiten structurally now — no bracket survives, and a compound key
        // (`Ctrl+R`) stays one unit (a `Hint::Key`, never split).
        assert!(
            !v.footer_text().contains('['),
            "no bracket in the footer: {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("? help"),
            "got {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn rows_carry_the_orphan_flag_from_the_cards() {
        // ADR-0028: an orphan card surfaces the flag on its row so the shell can render the
        // small tag. The flag is independent of the badge.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Orphaned {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        let sr = service_rows(&v);
        assert!(!orphan_of(sr[0]), "the running service is not orphan");
        assert!(
            orphan_of(sr[1]),
            "the removed-but-running service is orphan"
        );
    }

    #[test]
    fn rows_carry_the_stale_flag_from_the_cards() {
        // ADR-0028: a stale card surfaces the flag on its row so the shell can render the `*`
        // sigil. The flag is independent of the badge (a stale service keeps running).
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Staled {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        let sr = service_rows(&v);
        assert!(!stale_of(sr[0]), "the running service is not stale");
        assert!(stale_of(sr[1]), "the changed-but-running service is stale");
    }

    #[test]
    fn quitting_suppresses_the_stale_tag() {
        // Like the orphan tag, the stale sigil is suppressed while quitting (the rows show
        // the drain overlay then, not a config-state hint).
        let mut m = model();
        m.apply(
            ServiceEvent::Staled {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        let v = view(&m, m.started);
        assert!(
            service_rows(&v).iter().all(|r| !stale_of(r)),
            "the stale tag is suppressed while quitting"
        );
    }

    #[test]
    fn quitting_suppresses_the_orphan_tag() {
        // While quitting every row is the `stopping` overlay; the reconcile tag is
        // suppressed so the drain frame is not cluttered with config-state hints.
        let mut m = model();
        m.apply(
            ServiceEvent::Orphaned {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        let v = view(&m, m.started);
        assert!(
            service_rows(&v).iter().all(|r| !orphan_of(r)),
            "the tag is suppressed while quitting"
        );
    }

    #[test]
    fn rows_reflect_only_visible_services_under_a_filter() {
        let mut m = model();
        // Park the cards (pin the small 🔹; a seeded card is `Starting` → large otherwise), then
        // filter to the docs service.
        park(&mut m);
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        let v = view(&m, m.started);
        // The one match sits under the `afkd.conf` header: header + one service row.
        assert_eq!(v.rows.len(), 2);
        let sr = service_rows(&v);
        assert_eq!(sr.len(), 1);
        assert_eq!(sr[0].service, "└─ 🔹 nightly_docs");
        // The boot selection (deploy_stage) is filtered out; the clamp pins it onto the one
        // remaining service row (row 1, under the header).
        assert_eq!(v.selected, Some(1));
    }

    #[test]
    fn the_selected_index_is_carried_and_clamped() {
        // Boot selects the first service (row 1); one down lands on row 2.
        let mut m = model();
        m.apply_intent(crate::model::UiIntent::SelectDown);
        let v = view(&m, m.started);
        assert_eq!(v.selected, Some(2));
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
                        "lunchbox::stäubchen-north",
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
                            service: "lunchbox::stäubchen-north".into(),
                        },
                        m.started,
                    );
                }
                // The config state is driven through the same reconcile events that raise the
                // row's 🪦/🕸️ marker, so the words the footer used to spell are live here.
                match config_state {
                    Some("orphan") => m.apply(
                        ServiceEvent::Orphaned {
                            service: "lunchbox::stäubchen-north".into(),
                        },
                        m.started,
                    ),
                    Some("stale") => m.apply(
                        ServiceEvent::Staled {
                            service: "lunchbox::stäubchen-north".into(),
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
                    "lunchbox::stäubchen-north".to_string(),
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
        // Selecting a nested header opens the
        // footer at a key too — no folder icon, no full path, no leaf, no worded member count,
        // and (it is not a tree row) no connector, guide or chevron. The row itself keeps all
        // of those, and the collapse hint words the chevron's state.
        let mut m = nested_open();
        for path in ["afkd", "afkd::selfdev", "ops"] {
            let v = select_named(&mut m, path);
            // The group arm's four operator cells are fixed too, so its opening hint is the
            // same constant — dim here, since a nested header's members are all `Starting`.
            assert_eq!(
                v.footer.first(),
                Some(&Hint::dim_key("s", "start")),
                "{path}: the footer opens on `s start`: {:?}",
                v.footer_cells()
            );
            let ft = v.footer_text();
            for absent in ["📦", "📜", path, leaf_segment(path), "service"] {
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
                row.service.contains(leaf_segment(path)) && row.service.contains('⊟'),
                "{path}: the row still spells its leaf under a chevron: {:?}",
                row.service
            );
        }
    }

    #[test]
    fn contextual_footer_dims_start_when_unavailable_and_keeps_stop_live() {
        let mut m = model();
        // Busy → only stop applies; `s start` still holds its slot, dim, and neither key
        // shows a `(…)` form.
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("x stop"),
            Some(true),
            "{:?}",
            v.footer_cells()
        );
        assert_eq!(
            v.footer_cell("s start"),
            Some(false),
            "{:?}",
            v.footer_cells()
        );
        assert!(
            !v.footer_text().contains("(s)"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            !v.footer_text().contains("(x)"),
            "got {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn contextual_footer_on_a_queued_card_lives_only_the_keys_it_can_take() {
        // The weights the operator is actually shown for a
        // lane-blocked card. `x stop` is live (it is what abandons the wait), while `s` is
        // dim — the service is not terminal — and so is `t`, even though `Queued` displaced
        // the runnable `Idle`: a run is already pending on it. Both are still *printed*, so
        // the block under the operator's eyes does not reflow when the lane frees up.
        let mut m = model();
        m.apply(
            ServiceEvent::Queued {
                service: "deploy_stage".into(),
                queue: "ops::heavy".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("x stop"),
            Some(true),
            "{:?}",
            v.footer_cells()
        );
        for dim in ["s start", "t run now"] {
            assert_eq!(
                v.footer_cell(dim),
                Some(false),
                "{dim:?} on a queued card: {:?}",
                v.footer_cells()
            );
        }
        for absent in ["(s)", "(x)", "(t)"] {
            assert!(
                !v.footer_text().contains(absent),
                "{absent:?}: {:?}",
                v.footer_text()
            );
        }
        // `r restart` is still live: a queued card is not mid-transition.
        assert_eq!(
            v.footer_cell("r restart"),
            Some(true),
            "{:?}",
            v.footer_cells()
        );
    }

    #[test]
    fn contextual_footer_lives_start_when_available_and_dims_stop() {
        let mut m = model();
        // Crashed → only start applies; `x stop` recedes rather than vanishing, and neither
        // key shows a `(…)` form.
        m.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("s start"),
            Some(true),
            "{:?}",
            v.footer_cells()
        );
        assert_eq!(
            v.footer_cell("x stop"),
            Some(false),
            "{:?}",
            v.footer_cells()
        );
        assert!(
            !v.footer_text().contains("(x)"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            !v.footer_text().contains("(s)"),
            "got {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn footer_advertises_force_stop_for_a_wedged_stopping_card() {
        // The second `x` gesture (ADR-0026): a service wedged in `Stopping` reads
        // `x force-stop`, live — pressing `x` there opens the confirm modal. It is the
        // **same** cell, relabelled, not a second one: `x` has one meaning at a time, so the
        // real claim is the *count*.
        let mut m = model();
        m.apply(
            ServiceEvent::Stopping {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        let stops: Vec<(String, bool)> = v
            .footer_cells()
            .into_iter()
            .filter(|(text, _)| text.starts_with("x "))
            .collect();
        assert_eq!(
            stops,
            vec![("x force-stop".to_string(), true)],
            "one `x` cell, labelled force-stop and live: {:?}",
            v.footer_cells()
        );
    }

    #[test]
    fn the_action_cells_are_constant_across_every_badge() {
        // Only the weights move, which is what stops the block reflowing under the operator.
        // Over the wide-glyph, namespace-qualified, non-ASCII-named fixture the other footer
        // tests ship.
        let arm = |badge: Badge, poisoned: bool| -> Vec<(String, bool)> {
            let mut m = DashboardModel::seed(
                "lunchbox.conf",
                Instant::now(),
                vec![CardModel::seed(
                    "lunchbox::stäubchen-north",
                    "Every 5m",
                    false,
                )],
            );
            m.cards[0].badge = badge;
            m.cards[0].poisoned = poisoned;
            m.select_initial();
            let v = view(&m, m.started);
            // The actions category is everything up to the first seam. The poisoned card's
            // `✕` line rides there too but is a `Note`, not a cell — `decompose` lifts it to
            // its own full-width row — so it is skipped rather than counted as a slot.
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
        };
        let text = |cells: &[(String, bool)]| -> Vec<String> {
            cells.iter().map(|(t, _)| t.clone()).collect()
        };
        // The lane cells close the row: this fixture names no `queue`, so both are dim
        // throughout — their *text* is a constant of the arm exactly as the other four are.
        let stock_text = [
            "s start",
            "x stop",
            "t run now",
            "r restart",
            "+ widen",
            "- narrow",
        ];
        let every_badge = [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ];
        for badge in every_badge {
            let cells = arm(badge, false);
            let want: Vec<String> = if matches!(badge, Badge::Stopping) {
                [
                    "s start",
                    "x force-stop",
                    "t run now",
                    "r restart",
                    "+ widen",
                    "- narrow",
                ]
                .map(str::to_string)
                .to_vec()
            } else {
                stock_text.map(str::to_string).to_vec()
            };
            assert_eq!(text(&cells), want, "{badge:?}");
        }
        // The ninth state: a poisoned `Crashed` card, whose cells are the stock four as well
        // (its `✕` note lives past the seam, and is a `Note`, not a key).
        assert_eq!(
            text(&arm(Badge::Crashed, true)),
            stock_text.map(str::to_string).to_vec()
        );
        // The live/dim split per badge is the dispatch gate, spelled once here as the
        // documented table; `crates/app` folds the *real* dispatch against it. The two trailing
        // `false`s are the lane cells: this card names no lane, so no badge lights them.
        for (badge, poisoned, want) in [
            // `Starting` reads exactly like `Busy`: a service still running its `init` is
            // live (its thread holds a `StopToken`), so `x`/`r` reach it — the one badge
            // whose row this change moved.
            (Badge::Starting, false, [false, true, false, true]),
            (Badge::Idle, false, [false, true, true, true]),
            (Badge::Queued, false, [false, true, false, true]),
            (Badge::Checking, false, [false, true, false, true]),
            (Badge::Busy, false, [false, true, false, true]),
            (Badge::Stopping, false, [false, true, false, false]),
            (Badge::Stopped, false, [true, false, false, true]),
            (Badge::Crashed, false, [true, false, false, true]),
            (Badge::Crashed, true, [false, false, false, false]),
        ] {
            let live: Vec<bool> = arm(badge, poisoned).iter().map(|(_, l)| *l).collect();
            let want: Vec<bool> = want.into_iter().chain([false, false]).collect();
            assert_eq!(live, want, "{badge:?} poisoned={poisoned}");
        }
    }

    #[test]
    fn a_mixed_group_advertises_one_stop_cell() {
        // The over-advertisement fix: a group holding a `Stopping` member alongside a
        // stoppable one used to print `x stop` *and* `x force-stop`, though pressing `x`
        // there can only ever open the force modal. One cell, one meaning.
        let mut m = grouped();
        m.cards[0].badge = Badge::Stopping; // s1 in web.conf — wedged
        m.cards[2].badge = Badge::Idle; // s2 in web.conf — plainly stoppable
        m.apply_intent(crate::model::UiIntent::SelectFirst); // web.conf header
        let v = view(&m, m.started);
        let stops: Vec<(String, bool)> = v
            .footer_cells()
            .into_iter()
            .filter(|(text, _)| text.starts_with("x "))
            .collect();
        assert_eq!(
            stops,
            vec![("x force-stop".to_string(), true)],
            "one `x` cell on a mixed group: {:?}",
            v.footer_cells()
        );
        // With no wedged member the same group reads the plain verb, still one cell.
        m.cards[0].badge = Badge::Idle;
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cells()
                .into_iter()
                .filter(|(text, _)| text.starts_with("x "))
                .collect::<Vec<_>>(),
            vec![("x stop".to_string(), true)],
            "{:?}",
            v.footer_cells()
        );
    }

    #[test]
    fn footer_dims_start_and_restart_for_a_poisoned_crashed_card() {
        // A force-abandoned (poisoned) `Crashed` card refuses a re-arm (Decision 2), so
        // **both** re-arming keys recede — `[s] start` and `[r] restart`, matching the two
        // `command_for_card` dispatch gates. A plain (non-poisoned) crash keeps both live,
        // and that asymmetry is the whole signal, so both halves are asserted over the same
        // fixture.
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("s start"),
            Some(false),
            "{:?}",
            v.footer_cells()
        );
        assert_eq!(
            v.footer_cell("r restart"),
            Some(false),
            "a poisoned card's restart is a daemon-side no-op, so it is not offered as live: \
             {:?}",
            v.footer_cells()
        );
        // The two muted operator slots are explained by an inert `✕` note, not left
        // unaccounted for: it states why the keys cannot be pressed and what lifts the gate
        // (the shared `POISON_RECOVERY` wording, aligned with the info-view row and the
        // modal). Unlike the keys the note is *conditional* — it explains a state rather than
        // holding a slot.
        assert!(
            v.footer_text()
                .contains(&format!("✕ {}", crate::model::POISON_RECOVERY)),
            "got {:?}",
            v.footer_text()
        );

        // A plain (non-poisoned) crash keeps both keys live and shows no recovery note.
        let mut plain = model();
        plain.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            plain.started,
        );
        let v = view(&plain, plain.started);
        assert_eq!(
            (v.footer_cell("s start"), v.footer_cell("r restart")),
            (Some(true), Some(true)),
            "{:?}",
            v.footer_cells()
        );
        assert!(
            !v.footer_text().contains("force-abandoned"),
            "got {:?}",
            v.footer_text()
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
    fn footer_lives_trigger_for_any_selected_idle_service() {
        // The selected-service footer lives `[t] trigger` for ANY idle service (whatever
        // its trigger kind), gated only by the badge `can_run()` (Idle) — matching the
        // `run_selected` dispatch gate, which now forces a run of any idle service.
        let a = CardModel::seed("deploy", "Manual", false);
        let b = CardModel::seed("nightly", "Every 1h", false);
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), vec![a, b]);
        // Arm both to Idle (the state `t` pairs with).
        m.apply(
            ServiceEvent::Armed {
                service: "deploy".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Armed {
                service: "nightly".into(),
            },
            m.started,
        );

        // Row 0 (`manual`, Idle) selected → the footer lives `[t] trigger`.
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("t run now"),
            Some(true),
            "idle manual footer: {:?}",
            v.footer_cells()
        );

        // Select row 1 (a scheduled interval service) → it is idle too, so the hint is STILL
        // live: `t` forces a run of any idle service, not just a `manual` one.
        m.apply_intent(crate::model::UiIntent::SelectDown);
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("t run now"),
            Some(true),
            "any idle service can take `t`: {:?}",
            v.footer_cells()
        );

        // The badge dimension: a selected idle row lives `[t] trigger` **only** when it can
        // run (Idle). Drive it through each non-Idle state and assert the cell is still
        // *there* but dim — the dispatch is inert there, so the weight must say so; dropping
        // it is what used to reflow the whole key block.
        //
        // A fresh card driven by `events` to the target state, selected at row 0.
        fn state_footer(events: &[ServiceEvent]) -> Option<bool> {
            let card = CardModel::seed("deploy", "Every 1h", false);
            let mut m = DashboardModel::seed("afkd.conf", Instant::now(), vec![card]);
            for ev in events {
                m.apply(ev.clone(), m.started);
            }
            view(&m, m.started).footer_cell("t run now")
        }
        let deploy = || "deploy".to_string();
        let non_idle: [(&str, Vec<ServiceEvent>); 5] = [
            // Starting: the default seed, before any `Armed`.
            ("Starting", vec![]),
            // Busy: armed, then a run begins.
            (
                "Busy",
                vec![
                    ServiceEvent::Armed { service: deploy() },
                    ServiceEvent::RunStarted { service: deploy() },
                ],
            ),
            // Stopping: armed, then draining mid-transition.
            (
                "Stopping",
                vec![
                    ServiceEvent::Armed { service: deploy() },
                    ServiceEvent::Stopping { service: deploy() },
                ],
            ),
            // Stopped: paused (settled terminal).
            (
                "Stopped",
                vec![ServiceEvent::Paused {
                    service: deploy(),
                    paused: true,
                }],
            ),
            // Crashed: terminal alarm.
            (
                "Crashed",
                vec![ServiceEvent::Crashed {
                    service: deploy(),
                    reason: "boom".into(),
                    poisoned: false,
                }],
            ),
        ];
        for (state, events) in non_idle {
            assert_eq!(
                state_footer(&events),
                Some(false),
                "{state} still prints `t run now`, dim — the dispatch is inert there"
            );
        }
        // Re-assert the Idle case lives it, through the same helper.
        assert_eq!(
            state_footer(&[ServiceEvent::Armed { service: deploy() }]),
            Some(true),
            "an idle footer lives `t run now`"
        );
    }

    #[test]
    fn contextual_footer_dims_every_control_key_for_a_poisoned_crash() {
        // The force-abandoned `Crashed` card is the one arm where all four operator cells
        // gate off — `s`/`r` on the poison, `x`/`t` on the terminal badge. All four are
        // still printed, in order, wholly dim: this is the state that used to drop the whole
        // actions column and slide the remaining three 13 columns left. The always-on keys
        // are untouched.
        let mut m = model();
        m.cards[0].badge = Badge::Crashed;
        m.cards[0].poisoned = true;
        let v = view(&m, m.started);
        for dim in ["s start", "x stop", "t run now", "r restart"] {
            assert_eq!(
                v.footer_cell(dim),
                Some(false),
                "{dim:?} is printed dim: {:?}",
                v.footer_cells()
            );
        }
        for absent in ["(s)", "(x)"] {
            assert!(
                !v.footer_text().contains(absent),
                "{absent:?}: {:?}",
                v.footer_text()
            );
        }
        assert!(
            v.footer_text().contains("Ctrl+R reload"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("q quit"),
            "got {:?}",
            v.footer_text()
        );
        // The contextual footer whitens keys structurally — no bracket survives.
        assert!(
            !v.footer_text().contains('['),
            "no bracket in the footer: {:?}",
            v.footer_text()
        );
        // The footer opens *on* `s start` — the actions category is never empty now, so the
        // arm's first cell is a constant and no leading gap or dangling connector precedes it.
        assert!(
            v.footer_text().starts_with("s start"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            !v.footer_text().contains("    "),
            "no four-space gap: {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn footer_dims_restart_for_a_stopping_card() {
        // A selected `Stopping` card: `[r] restart` recedes (matching the inert restart
        // routing) rather than vanishing, the global keys remain and spacing stays clean.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("r restart"),
            Some(false),
            "{:?}",
            v.footer_cells()
        );
        assert!(
            v.footer_text().contains("Ctrl+R reload"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("q quit"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            !v.footer_text().contains("    "),
            "no four-space gap: {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn footer_lives_restart_for_a_settled_card() {
        // A settled (Idle) card can take `[r] restart`, so the cell reads live again.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("r restart"),
            Some(true),
            "{:?}",
            v.footer_cells()
        );
        // A settled orphan keeps it live too (it does the drop).
        m.apply(
            ServiceEvent::Orphaned {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        assert_eq!(
            v.footer_cell("r restart"),
            Some(true),
            "a settled orphan still lives restart: {:?}",
            v.footer_cells()
        );
    }

    #[test]
    fn the_footer_shows_the_filter_prompt_while_filtering() {
        let mut m = model();
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dep".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        let v = view(&m, m.started);
        assert_eq!(v.footer_text(), "/ filter: dep_");
    }

    #[test]
    fn the_footer_is_contextual_after_confirming_a_filter() {
        // The confirm bug: a confirmed (Active) filter must NOT leave the footer stuck
        // on the typing prompt — it returns to the contextual footer plus an
        // Esc-clear affordance.
        let mut m = model();
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dep".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        m.apply_intent(crate::model::UiIntent::FilterConfirm);
        let v = view(&m, m.started);
        // Not the typing prompt.
        assert!(
            !v.footer_text().starts_with("/ filter:"),
            "got {:?}",
            v.footer_text()
        );
        // The contextual footer for the surviving match (deploy_stage): hotkeys, opening on
        // the service arm's constant first cell, naming neither card nor needle-match.
        assert!(
            v.footer_text().starts_with("s start") && !v.footer_text().contains("deploy_stage"),
            "got {:?}",
            v.footer_text()
        );
        assert!(v.footer_text().contains("q quit"));
        // The active-filter affordance (compact: needle + esc-clear hint) is present.
        assert!(
            v.footer_text().contains("/dep"),
            "got {:?}",
            v.footer_text()
        );
        assert!(
            v.footer_text().contains("(esc)"),
            "got {:?}",
            v.footer_text()
        );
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
    fn a_flash_shows_in_the_footer_without_flipping_the_header() {
        let mut m = model();
        let t0 = m.started;
        let refused = Notice::Reload {
            message: "sandbox `bwrap` is not executable · previous config still active".into(),
            failed: true,
        };
        m.flash(refused, t0);
        let v = view(&m, t0);
        assert_eq!(
            v.footer_text(),
            "✕ sandbox `bwrap` is not executable · previous config still active"
        );
        // A transient flash does NOT flip the header to stopped — the run-state is
        // explicit (`Running`), not inferred from a flash.
        assert_eq!(v.header.state_word, "Running");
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

    #[test]
    fn a_new_flash_resets_the_timer() {
        let mut m = model();
        let t0 = m.started;
        m.flash(Notice::Ack(crate::notice::Ack::Reload), t0);
        let t1 = t0 + Duration::from_secs(2);
        let verdict = Notice::Reload {
            message: "Config reloaded · 2 changed".into(),
            failed: false,
        };
        m.flash(verdict, t1);
        // Past the first post's window, but inside the second's, the second is live (A5).
        assert_eq!(
            view(&m, t0 + crate::model::FLASH_TIMEOUT).footer_text(),
            "Config reloaded · 2 changed"
        );
    }

    /// The flash the precedence tests post: a refusal naming a wide-glyph service, as a gated
    /// `s` would post it.
    fn a_flash() -> Notice {
        Notice::Refused(crate::notice::Refusal::CardState {
            service: "lunchbox::デプロイ".into(),
            badge: Badge::Idle,
        })
    }

    /// [`a_flash`]'s line.
    const A_FLASH: &str = "✕ lunchbox::デプロイ is idle";

    #[test]
    fn flash_loses_to_typing() {
        // Precedence (R6): a flash replaces the contextual footer but loses to the live
        // filter-typing prompt. A drain no longer owns a precedence level of its own, so a
        // flash raised on the way into one still owns the line.
        let mut m = model();
        m.flash(a_flash(), m.started);
        m.begin_quitting(m.started);
        assert_eq!(
            view(&m, m.started).footer_text(),
            A_FLASH,
            "a flash still beats the quitting contextual footer"
        );

        let mut m = model();
        m.flash(a_flash(), m.started);
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dep".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        assert!(
            view(&m, m.started).footer_text().starts_with("/ filter:"),
            "typing beats a flash: {:?}",
            view(&m, m.started).footer_text()
        );
    }

    // ---- ADR-0026 slice 5: quitting-mode render + footer precedence -----------

    #[test]
    fn quitting_renders_draining_cards_stopping_and_settled_cards_stopped() {
        // ADR-0026 quit frame: while quitting, each row renders its REAL drain state (no
        // `is_quitting()` remap — the engine's `service_stopping` puts a genuine `Stopping`
        // in the model via `ServiceEvent::Draining`). A still-draining busy card reads
        // `stopping`; per Decision 1 the run elapsed rides only the `▶ Busy` badge, so a
        // draining `Stopping` run no longer surfaces its elapsed anywhere (an accepted
        // transient quit-frame drop) — `elapsed_of == None` and a blank `Last Activity` cell.
        // A card the engine has settled (`Paused(true)` → `Stopped`) reads `stopped` likewise.
        // The header still announces the drain with the in-flight count.
        let mut m = model();
        // deploy_stage busy (in-flight), nightly_docs armed then idle.
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Armed {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        // The engine drains every running service: `service_stopping` flips each card to a
        // real `Stopping` (folded from `ServiceEvent::Draining`), exactly as `drain_or_force`
        // now emits at the token-flip.
        m.apply(
            ServiceEvent::Draining {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Draining {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        // The idle card settles first: the engine emits `service_paused(true)` for it as its
        // thread joins after its `on_stop`, while the busy card is still draining its
        // in-flight run — the frame only reads each card's state.
        m.apply(
            ServiceEvent::Paused {
                service: "nightly_docs".into(),
                paused: true,
            },
            m.started,
        );
        // 134s into the busy card's in-flight run, so its elapsed cell is non-empty.
        let now = m.started + Duration::from_secs(134);
        let v = view(&m, now);

        // The still-draining busy card: `stopping`, now carrying its **dwell** elapsed (time
        // since it entered Stopping, from `state_entered_at` — it entered at `m.started`, so
        // 134s = "2m 14s"), and a blank `Last Activity` cell (no output anchor). The dwell
        // sources `state_entered_at`, not the in-flight run clock. Rows carry the tree
        // connector on the name, so match on the suffix.
        let busy = service_rows(&v)
            .into_iter()
            .find(|r| r.service.ends_with("deploy_stage"))
            .unwrap();
        assert_eq!(
            badge_of(busy),
            Badge::Stopping,
            "a still-draining card is stopping"
        );
        assert_eq!(
            elapsed_of(busy),
            Some("2m 14s".to_string()),
            "a draining Stopping card shows its dwell elapsed: {:?}",
            elapsed_of(busy),
        );
        assert_eq!(
            busy.liveness, "",
            "a draining card's Last Activity cell is blank (no output anchor): {:?}",
            busy.liveness,
        );
        // The header `up` count reads the REAL badge (remap removed): a genuinely-
        // `Stopping` card is still alive, so it counts toward `up`.
        assert!(
            badge_of(busy).is_alive(),
            "a draining Stopping card still counts as alive"
        );

        // The settled idle card: `stopped`, with no badge elapsed (nothing in flight).
        let settled = service_rows(&v)
            .into_iter()
            .find(|r| r.service.ends_with("nightly_docs"))
            .unwrap();
        assert_eq!(
            badge_of(settled),
            Badge::Stopped,
            "a settled card is stopped"
        );
        assert_eq!(
            elapsed_of(settled),
            None,
            "a settled card shows no badge elapsed: {:?}",
            elapsed_of(settled),
        );

        // The header still announces quitting + the one in-flight service. The run-state word
        // is capitalized (ADR-0032); the drain count rides the label as a compact `(1 busy)`
        // suffix, not the old lowercase `draining 1 in-flight` clause.
        assert_eq!(v.header.dot, '■');
        assert_eq!(v.header.state_word, "Quitting");
        assert_eq!(v.header.status, HeaderStatus::Draining(1));
        assert!(
            header_text(&v).contains("■ Quitting"),
            "got {:?}",
            header_text(&v),
        );
        assert!(
            header_text(&v).contains("(1 busy)"),
            "got {:?}",
            header_text(&v),
        );
        assert!(
            !header_text(&v).contains("in-flight"),
            "got {:?}",
            header_text(&v),
        );
    }

    #[test]
    fn quitting_renders_a_later_bucket_idle_card_in_its_own_state() {
        // ADR-0026's 2026-10-07 quit order: the engine stops services band by band, slowest
        // first, and a service whose band has not been reached keeps working, emitting only
        // its real edges — so its idle card keeps reading `idle` (it really is still up, and
        // will run before its band stops it) while the busy card of the band being stopped
        // reads `stopping` and the header announces the drain.
        let mut m = model();
        for service in ["deploy_stage", "nightly_docs"] {
            m.apply(
                ServiceEvent::Armed {
                    service: service.into(),
                },
                m.started,
            );
        }
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        m.apply(
            ServiceEvent::Draining {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started + Duration::from_secs(134));
        let row = |name: &str| {
            service_rows(&v)
                .into_iter()
                .find(|r| r.service.ends_with(name))
                .unwrap()
        };
        assert_eq!(badge_of(row("deploy_stage")), Badge::Stopping);
        assert_eq!(
            badge_of(row("nightly_docs")),
            Badge::Idle,
            "a later band's idle card keeps its own state while quitting"
        );
        assert_eq!(v.header.state_word, "Quitting");
        assert_eq!(v.header.status, HeaderStatus::Draining(1));
    }

    #[test]
    fn a_quit_drain_renders_the_byte_for_byte_quitting_strings() {
        // A `begin_quitting()` drain renders the `Quitting` header byte-for-byte — `■
        // Quitting` with the `(1 busy)` count — and reports the drain **there and only
        // there**: the footer keeps its contextual legend and says nothing about it. There is
        // only the one quit flavour now — `afkd_quit` folds onto this same surface.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        let v = view(&m, m.started);
        assert_eq!(v.header.dot, '■');
        assert_eq!(v.header.state_word, "Quitting");
        assert!(
            header_text(&v).contains("■ Quitting"),
            "got {:?}",
            header_text(&v),
        );
        assert!(
            header_text(&v).contains("(1 busy)"),
            "the header is where the drain count is reported: {:?}",
            header_text(&v),
        );
        for prose in ["Quitting", "draining", "(1 busy)", "version"] {
            assert!(
                !v.footer_text().contains(prose),
                "the footer carries no {prose:?} prose: {:?}",
                v.footer_text()
            );
        }
        // AC: the drain count appears exactly once on screen — the header states it, the
        // footer spends its line on the legend instead of restating it. The footer's own
        // `b busy ○` lens cell is not a restatement: it is a key hint whose `○` reports the
        // lens, and it names no count — so the *count*, not the word, is what is counted here.
        let screen = format!("{}\n{}", header_text(&v), v.footer_text());
        assert_eq!(
            screen.matches("busy)").count(),
            1,
            "the drain is reported once, by the header: {screen:?}"
        );
        assert_eq!(
            v.footer_text().matches("busy").count(),
            1,
            "the footer's only `busy` is the lens key cell: {:?}",
            v.footer_text()
        );
    }

    #[test]
    fn quitting_shows_drained_card_as_stopping_until_settled() {
        // The drain-then-settle path: a drained card whose `Paused(true)` has not yet
        // arrived renders `stopping` (not `stopped`) — the engine's `service_stopping`
        // (folded from `ServiceEvent::Draining`) has put a real `Stopping` in the model,
        // held until the engine confirms its stop.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        // The engine drains it: a real `Stopping` lands in the model.
        m.apply(
            ServiceEvent::Draining {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        let v = view(&m, m.started);
        let row = service_rows(&v)
            .into_iter()
            .find(|r| r.service.ends_with("deploy_stage"))
            .unwrap();
        assert_eq!(badge_of(row), Badge::Stopping);
        assert_eq!(badge_of(row).label(), "Stopping");
        assert_eq!(badge_of(row).glyph(), '■');
        // The row renders the card's REAL badge (no remap): the stored badge is `Stopping`.
        let card = m.cards.iter().find(|c| c.name == "deploy_stage").unwrap();
        assert_eq!(card.badge, Badge::Stopping);
    }

    #[test]
    fn global_quit_drives_every_unsettled_card_to_stopping() {
        // No card ever renders as a distinct quit-drain state. As the engine drains
        // every running service (`service_stopping` → `ServiceEvent::Draining`), every
        // not-yet-settled card — busy or idle — displays `stopping` (glyph `■`), and only a
        // card the engine has settled (`Paused(true)` → `Stopped`) shows `stopped` (glyph
        // `□`). A whole-view property, complementing the per-card render.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "Manual", false),
                CardModel::seed("nightly_docs", "Every 1h", true),
                CardModel::seed("weekly_report", "Every 1w", true),
            ],
        );
        // deploy_stage busy (in-flight), nightly_docs idle, weekly_report settled.
        for svc in ["deploy_stage", "nightly_docs", "weekly_report"] {
            m.apply(
                ServiceEvent::Armed {
                    service: svc.into(),
                },
                m.started,
            );
        }
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        // The engine drains every running service: each card takes a real `Stopping`.
        for svc in ["deploy_stage", "nightly_docs", "weekly_report"] {
            m.apply(
                ServiceEvent::Draining {
                    service: svc.into(),
                },
                m.started,
            );
        }
        // The engine settles weekly_report as its drain thread joins.
        m.apply(
            ServiceEvent::Paused {
                service: "weekly_report".into(),
                paused: true,
            },
            m.started,
        );
        let v = view(&m, m.started);

        for row in service_rows(&v) {
            if row.service.ends_with("weekly_report") {
                assert_eq!(badge_of(row), Badge::Stopped, "the settled card is stopped");
                assert_eq!(badge_of(row).glyph(), '□');
            } else {
                assert_eq!(
                    badge_of(row),
                    Badge::Stopping,
                    "the unsettled {} card is stopping",
                    row.service
                );
                assert_eq!(badge_of(row).glyph(), '■');
            }
            // No row ever renders the superseded stopping/stopped glyphs.
            assert_ne!(
                badge_of(row).glyph(),
                '◓',
                "no card renders the old stopping glyph"
            );
            assert_ne!(
                badge_of(row).glyph(),
                '◒',
                "no card renders the old stopped glyph"
            );
        }
    }

    // A service stopped mid-run (`Stopping`, run still in flight) that the header /
    // footer aggregate must count as one in-flight service (AC-A2). Shared setup.
    fn quitting_with_a_stopping_in_flight_service() -> DashboardModel {
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        m.begin_quitting(m.started);
        m
    }

    #[test]
    fn the_quitting_dot_is_the_stopping_badges_own_glyph() {
        // The header's drain glyph is SOURCED from `Badge::Stopping`, not a second copy of
        // `■` — so re-glyphing the badge moves the header with it. (The literal pins above
        // say what that is today; this one says where it comes from.) The running dot is
        // deliberately *not* re-pointed at a badge: `●` there is an unrelated fact.
        let m = quitting_with_a_stopping_in_flight_service();
        assert_eq!(view(&m, m.started).header.dot, Badge::Stopping.glyph());
        let mut running = model();
        running.run_state = RunState::Running;
        assert_eq!(view(&running, running.started).header.dot, '●');
    }

    #[test]
    fn quitting_header_counts_a_stopping_in_flight_service() {
        // AC-A2: a still-`Stopping` service with a live run is one a forced shutdown would
        // interrupt, so the header counts it — the `(1 busy)` suffix, not `(0 busy)`/nothing.
        let m = quitting_with_a_stopping_in_flight_service();
        let v = view(&m, m.started);
        assert_eq!(v.header.status, HeaderStatus::Draining(1));
        assert!(
            header_text(&v).contains("■ Quitting"),
            "got {:?}",
            header_text(&v),
        );
        assert!(
            header_text(&v).contains("(1 busy)"),
            "got {:?}",
            header_text(&v),
        );
        assert!(
            !header_text(&v).contains("in-flight"),
            "got {:?}",
            header_text(&v),
        );
    }

    #[test]
    fn quitting_header_omits_the_busy_suffix_when_nothing_in_flight() {
        // AC: a quit with 0 in-flight reads a calm `■ Quitting <elapsed>` — no `(0 busy)`, no
        // parens, no `·` health cluster, no leftover `in-flight` jargon. Mirrors the
        // `M down`-only-when-nonzero suppression on the running health slot.
        let mut m = model();
        m.begin_quitting(m.started);
        let v = view(&m, m.started);
        assert_eq!(v.header.status, HeaderStatus::Draining(0));
        assert!(
            header_text(&v).contains("■ Quitting"),
            "got {:?}",
            header_text(&v),
        );
        for needle in ["(", "busy", "in-flight"] {
            assert!(
                !header_text(&v).contains(needle),
                "expected no {needle:?}, got {:?}",
                header_text(&v),
            );
        }
    }

    #[test]
    fn quitting_keeps_the_selection_bar() {
        // A live drain still navigates, so the bar keeps tracking the cursor. This is also
        // the local `-i` quit case: only `await_reconnect` ever marks a model disconnected,
        // so a local model quitting is always connected.
        let mut m = model();
        // The boot selection is the first service row, row 1, under the `afkd.conf` header.
        assert_eq!(view(&m, m.started).selected, Some(1));
        m.begin_quitting(m.started);
        assert_eq!(
            view(&m, m.started).selected,
            Some(m.selected_index()),
            "a connected drain keeps the bar on the cursor row"
        );
        assert_eq!(view(&m, m.started).selected, Some(1));
        // …and moving the cursor moves the bar, mid-drain.
        m.apply_intent(crate::model::UiIntent::SelectDown);
        assert_eq!(
            view(&m, m.started).selected,
            Some(m.selected_index()),
            "the bar follows a mid-drain cursor move"
        );
        assert_eq!(view(&m, m.started).selected, Some(2));
    }

    #[test]
    fn quitting_keeps_the_selection_in_either_connectivity_state() {
        // An `afkd top` client folds the daemon's drain edge, then loses the socket and
        // redraws the frozen board for the whole restart. The bar no longer flips on
        // connectedness at all — it is there on both legs.
        let mut m = model();
        m.begin_quitting(m.started);
        assert_eq!(
            view(&m, m.started).selected,
            Some(m.selected_index()),
            "quitting and still connected: the live drain frame keeps the bar"
        );
        m.mark_disconnected();
        assert_eq!(
            view(&m, m.started).selected,
            Some(m.selected_index()),
            "quitting but disconnected: the frozen last-known board keeps the cursor"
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
    fn quitting_keeps_the_contextual_legend() {
        // A drain can be held for an hour by one wedged service, so the footer the
        // operator stares at stays the normal contextual legend — everything still pressable
        // is still advertised, the service verbs included, since a quit serves them per
        // service (ADR-0026, 2026-10-07) — and the refused reload is the only thing it
        // loses. The drain prose itself is gone: the header is the sole place it is reported.
        let mut m = draining();
        m.begin_quitting(m.started);

        // Cursor on a service row (the `Idle` one, which would otherwise advertise
        // stop/trigger/restart).
        m.apply_intent(crate::model::UiIntent::SelectDown); // row 1 — deploy_stage
        let svc = view(&m, m.started).footer_text();
        // The drained footer opens on the service verbs, as any footer does, and names
        // nothing (the row bar carries the selection).
        assert!(
            svc.starts_with("s start")
                && !svc.contains("deploy_stage")
                && !svc.contains(DEFAULT_ICON),
            "the drained footer opens at a live key and names nothing: {svc}"
        );
        for live in [
            "x stop",
            "t run now",
            "r restart",
            "o output",
            "i info",
            "Enter peek",
            "g/G first/last",
            "/ find",
            "? help",
            "q quit",
        ] {
            assert!(svc.contains(live), "a live hint survives {live:?}: {svc}");
        }

        // Cursor on a group header row: the fold hints are the ones that apply there.
        m.apply_intent(crate::model::UiIntent::SelectFirst); // row 0 — web.conf header
        let group = view(&m, m.started).footer_text();
        for live in ["collapse", "H/L fold all", "? help", "q quit"] {
            assert!(
                group.contains(live),
                "a live group hint survives {live:?}: {group}"
            );
        }

        // Neither footer advertises the refused reload, and neither restates the drain.
        for footer in [&svc, &group] {
            for gone in ["reload", "Ctrl+R", "Quitting", "draining"] {
                assert!(
                    !footer.contains(gone),
                    "a drained footer must not carry {gone:?}: {footer}"
                );
            }
        }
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
    }

    #[test]
    fn footer_precedence_is_typing_over_flash_over_contextual() {
        // Precedence (slice 5), now three levels deep: filter-typing > transient flash >
        // normal contextual. Quitting owns no level — the drain is the header's report.
        let mut m = model();
        m.flash(a_flash(), m.started);
        m.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "dep".chars() {
            m.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        assert!(
            view(&m, m.started).footer_text().starts_with("/ filter:"),
            "typing beats a live flash: {:?}",
            view(&m, m.started).footer_text()
        );
        // Confirming the filter ends the typing; the still-live flash takes the line.
        m.apply_intent(crate::model::UiIntent::FilterConfirm);
        assert_eq!(
            view(&m, m.started).footer_text(),
            A_FLASH,
            "a flash beats the contextual footer"
        );

        // Quitting changes none of that: with a live flash the flash still owns the footer,
        // and once it expires the contextual legend returns rather than a drain banner.
        m.begin_quitting(m.started);
        assert_eq!(view(&m, m.started).footer_text(), A_FLASH);
        let expired = view(&m, m.started + crate::model::FLASH_TIMEOUT);
        let ft = expired.footer_text();
        assert!(
            ft.contains("o output") && ft.contains("? help") && !ft.contains("deploy_stage"),
            "the expired flash reverts to the contextual legend, not a drain prompt: {ft:?}"
        );
    }

    #[test]
    fn in_flight_count_tracks_busy_cards() {
        let mut m = model();
        assert_eq!(m.in_flight_count(), 0);
        m.apply(
            ServiceEvent::RunStarted {
                service: "nightly_docs".into(),
            },
            m.started,
        );
        assert_eq!(m.in_flight_count(), 1);
        // The run completing clears it — the count falls with no new engine event.
        m.apply(
            ServiceEvent::RunOk {
                service: "nightly_docs".into(),
                elapsed: Duration::ZERO,
            },
            m.started,
        );
        assert_eq!(m.in_flight_count(), 0);
    }

    #[test]
    fn format_elapsed_uses_word_forms_with_the_two_largest_units() {
        // Sub-minute → bare seconds.
        assert_eq!(format_elapsed(Duration::from_secs(45)), "45s");
        // Under an hour → minutes + seconds.
        assert_eq!(format_elapsed(Duration::from_secs(62)), "1m 2s");
        assert_eq!(format_elapsed(Duration::from_secs(2 * 60 + 14)), "2m 14s");
        // Under a day → hours + minutes (seconds dropped: the two largest units).
        assert_eq!(
            format_elapsed(Duration::from_secs(4 * 3600 + 3 * 60 + 9)),
            "4h 3m"
        );
        // A whole unit drops the trailing zero: `1h`, not `1h 0m`; `1d`, not `1d 0h`.
        assert_eq!(format_elapsed(Duration::from_secs(3600)), "1h");
        // At/over a day → days + hours.
        assert_eq!(
            format_elapsed(Duration::from_secs(3 * 86_400 + 4 * 3600)),
            "3d 4h"
        );
        assert_eq!(format_elapsed(Duration::from_secs(86_400)), "1d");
    }

    #[test]
    fn format_two_units_spaces_no_pads_and_drops_a_trailing_zero() {
        // The one canonical composite shape: space between units, no zero-padding, and a whole
        // `hi` collapses to the single unit.
        assert_eq!(format_two_units(1, 'm', 1, 's'), "1m 1s");
        assert_eq!(format_two_units(16, 'm', 40, 's'), "16m 40s");
        assert_eq!(format_two_units(1, 'h', 2, 'm'), "1h 2m");
        // Drop the trailing zero at every tier.
        assert_eq!(format_two_units(1, 'm', 0, 's'), "1m");
        assert_eq!(format_two_units(10, 'm', 0, 's'), "10m");
        assert_eq!(format_two_units(1, 'h', 0, 'm'), "1h");
        assert_eq!(format_two_units(3, 'd', 0, 'h'), "3d");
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

    /// The Service-cell text of `m`'s (sole) rendered peek row.
    fn peek_service(m: &DashboardModel) -> String {
        list_view_stock(m, Instant::now())
            .rows
            .into_iter()
            .find(|r| matches!(r.kind, RowKind::Peek { .. }))
            .expect("an expanded service emits a peek row")
            .service
    }

    #[test]
    fn peek_line_shows_the_result_duration_and_output_like_the_tree() {
        // AC: a peeked closed Cmd shows the same OUT (`N ln`), TOOK (duration), and ST (result
        // glyph) the `o` tree renders for the same node — the metadata rail, not just the label.
        use afkd_engine::trace::{NodeKind, NodeStatus, OutSize};
        let mut m = peeked_closed(
            NodeKind::Cmd,
            "cargo test",
            "",
            NodeStatus::Ok,
            1_200,
            Some(OutSize::Lines(14)),
            None,
        );
        m.set_list_content_width(80); // wide enough that nothing sheds (OUT shows at ≥64)
        let service = peek_service(&m);
        assert!(service.contains("14 ln"), "OUT (output size): {service:?}");
        assert!(service.contains("1.2s"), "TOOK (duration): {service:?}");
        assert!(
            service.ends_with("✓\u{fe0e}"),
            "ST (result glyph) is last: {service:?}"
        );
    }

    #[test]
    fn peek_line_shows_the_agent_subtree_cost() {
        // AC: cost shows where the node carries one (an Agent's subtree cost renders in the OUT
        // cell as `$x.xx`, exactly as the tree does) — the peek reads a compact slice of the tree.
        use afkd_engine::trace::{NodeKind, NodeStatus};
        let mut m = peeked_closed(
            NodeKind::Agent,
            "builder",
            "20-plan-build.md",
            NodeStatus::Ok,
            243_000,
            None,
            Some(0.42),
        );
        m.set_list_content_width(80);
        let service = peek_service(&m);
        assert!(
            service.contains("$0.42"),
            "the agent cost cell: {service:?}"
        );
        assert!(service.contains("4m 3s"), "the agent duration: {service:?}");
        assert!(service.ends_with("✓\u{fe0e}"), "ST is last: {service:?}");
    }

    #[test]
    fn peek_line_shows_empty_cells_not_zeros_for_a_metric_less_node() {
        // AC: a leaf with no output/cost of its own shows **empty** cells, not fabricated
        // `0`/`$0.00` noise — the card's `⊘ …  0.0s  ✗` mock. A closed guard still shows its
        // real TOOK (it took wall time) and its ✗ result.
        use afkd_engine::trace::{NodeKind, NodeStatus};
        let mut m = peeked_closed(
            NodeKind::Guard,
            "test -f blocked",
            "",
            NodeStatus::Failed,
            0,
            None,
            None,
        );
        m.set_list_content_width(60);
        let service = peek_service(&m);
        assert!(!service.contains('$'), "no fabricated cost: {service:?}");
        assert!(
            !service.contains(" ln"),
            "no fabricated line count: {service:?}"
        );
        assert!(
            service.contains("0.0s"),
            "a closed guard shows its real TOOK: {service:?}"
        );
        assert!(
            service.ends_with("✗\u{fe0e}"),
            "ST is the ✗ result: {service:?}"
        );
    }

    #[test]
    fn a_running_peek_node_ticks_its_duration_on_the_heartbeat() {
        // AC: a still-open node's TOOK ticks against the shell-stamped civil clock, so a later
        // heartbeat frame (which re-stamps `set_civil_now`) advances it — the peek is not frozen.
        use afkd_engine::logclock::StampTime;
        let mut m = peeked_service("long-running-build"); // an open (Running) Cmd at 09:00:00
        m.set_list_content_width(60);
        let at = |second: u8| StampTime {
            year: 2026,
            month: 7,
            day: 16,
            hour: 9,
            minute: 0,
            second,
            millis: 0,
        };
        m.set_civil_now(at(5));
        let took5 = peek_service(&m);
        m.set_civil_now(at(10));
        let took10 = peek_service(&m);
        assert!(took5.contains("5.0s"), "the TOOK reads now − at: {took5:?}");
        assert!(
            took10.contains("10.0s"),
            "the TOOK advanced on the next heartbeat: {took10:?}"
        );
        assert_ne!(took5, took10, "a running node's duration is not frozen");
    }

    #[test]
    fn peek_line_truncates_the_label_and_right_flushes_the_rail() {
        // A peek line longer than the stamped full content width sheds the **label** to
        // `…` (never clipping past the ellipsis) while the right-flushed rail keeps the result
        // glyph (ST) on the last column. The whole line spans the full budget (right-flush), and
        // every other cell of a peek row is empty (no state/counts/timing).
        use crate::tracetree::NodeStatus;
        use unicode_width::UnicodeWidthStr;
        let mut m = peeked_service("a-very-long-command-line-that-overruns-the-narrow-column");
        m.set_list_content_width(14); // a tight budget forces truncation
        let v = list_view_stock(&m, Instant::now());
        let peek = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Peek { .. }))
            .expect("an expanded service emits a peek row");
        assert!(
            peek.service.contains('…'),
            "the label sheds to an ellipsis: {:?}",
            peek.service
        );
        assert!(
            peek.service
                .ends_with(crate::treeview::status_glyph(NodeStatus::Running, false)),
            "the result glyph (ST) is the last thing, never truncated away: {:?}",
            peek.service
        );
        assert_eq!(
            UnicodeWidthStr::width(peek.service.as_str()),
            14,
            "the line right-flushes to fill the full stamped budget: {:?}",
            peek.service
        );
        // A peek carries no state/trigger/liveness/next.
        assert!(
            peek.trigger.is_empty() && peek.liveness.is_empty() && peek.next.is_empty(),
            "a peek row carries only its Service cell"
        );
    }

    #[test]
    fn peek_line_with_a_detail_truncates_with_an_ellipsis() {
        // A longer `label detail` (a tool node's shape) still sheds its label to `…`
        // at the stamped full width — it never reflows onto a second row — with the rail
        // right-flushed after it and the ST glyph surviving on the last column.
        use crate::tracetree::NodeStatus;
        use unicode_width::UnicodeWidthStr;
        let mut m = peeked_service_detail("Bash", "cargo test -p afkd-lang --all-features");
        m.set_list_content_width(14); // a tight budget forces truncation
        let v = list_view_stock(&m, Instant::now());
        let peeks: Vec<_> = v
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Peek { .. }))
            .collect();
        assert_eq!(peeks.len(), 1, "the long line stays a single peek row");
        let peek = peeks[0];
        assert!(
            peek.service.contains('…'),
            "the composed label detail sheds to an ellipsis: {:?}",
            peek.service
        );
        assert!(
            peek.service
                .ends_with(crate::treeview::status_glyph(NodeStatus::Running, false)),
            "the ST glyph survives at the end of a truncated peek line: {:?}",
            peek.service
        );
        assert_eq!(
            UnicodeWidthStr::width(peek.service.as_str()),
            14,
            "the line right-flushes to fill the full stamped budget: {:?}",
            peek.service
        );
    }

    #[test]
    fn peek_row_is_indented_one_level_under_its_service() {
        // The peek's Service cell leads with the gutter
        // that reserves the service's 2-cell icon width **minus one**, so its `▏` bar descends
        // from the icon's last cell (a top-level service, so no group guide precedes it). With no
        // reconcile-marker slot reserved, the gutter ends exactly at the service's name column —
        // the peek content (after the `▏ ` bar) lands under the name *and* the bar under the icon.
        use unicode_width::UnicodeWidthStr;
        let m = peeked_service("bcx");
        let v = list_view_stock(&m, Instant::now());
        let svc = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Service { .. }))
            .unwrap();
        let peek = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Peek { .. }))
            .unwrap();
        // The name column is everything the service prefix reserves before its name — here
        // `icon(2) + space(1)`: a top-level row on the flat board the model boots to, so it
        // spends no lead-in either. The identity below holds only because the peek gutter reads
        // the same view-keyed lead the row does.
        assert!(m.is_flat(), "the model boots flat, so the lead is empty");
        let name_col = UnicodeWidthStr::width(svc.service.as_str())
            - UnicodeWidthStr::width(svc.name.as_str());
        let gutter = peek_gutter("", &[], 2);
        assert!(
            peek.service.starts_with(&gutter),
            "the peek leads with the icon-reserving gutter: {:?}",
            peek.service
        );
        // The gutter (up to and including the `▏ ` bar's trailing space) ends exactly at the name
        // column: the bar hangs off the icon and the content still starts under the name.
        assert_eq!(
            UnicodeWidthStr::width(gutter.as_str()),
            name_col,
            "the peek content starts under the service name: {:?}",
            peek.service
        );

        // The one row that pays: mark the same service orphan and its name shifts right by the
        // marker's width, so its peek content sits that far left of it (the documented, deliberate
        // ragged case). Derived from the glyph, never a literal.
        let mut marked = m;
        marked.cards[0].orphan = true;
        let v = list_view_stock(&marked, Instant::now());
        let svc = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Service { orphan: true, .. }))
            .expect("the orphan service row");
        let marked_name_col = UnicodeWidthStr::width(svc.service.as_str())
            - UnicodeWidthStr::width(svc.name.as_str());
        assert_eq!(
            UnicodeWidthStr::width(gutter.as_str()),
            marked_name_col - UnicodeWidthStr::width(ORPHAN_MARKER),
            "under a marked parent the peek content sits marker-width left of the name: {:?}",
            svc.service
        );
    }

    #[test]
    fn top_level_peek_bar_sits_under_the_service_icon_in_both_views() {
        // The service row and its peek row are read
        // as rendered strings and their columns derived, so this fails if only one of the two
        // top-level arms (the `to_row` connector, the `peek_gutter` lead) reads the view-keyed
        // lead — including the slip of wiring the call site as `peek_gutter("", …)`, which every
        // direct-call gutter test would happily miss. Adversarial peek content: a wide-CJK label
        // with a long detail, so the bar column is proven independent of what the peek line says.
        use unicode_width::UnicodeWidthStr;
        let mut m = peeked_service_detail(
            "日本語のラベル",
            "/home/marisa/Projects/afkd/crates/tui/src/layout.rs --check --very-long-flag",
        );
        // The icon column the service row lands on, having asserted the bar descends from its
        // last cell — the identity that must hold in either view.
        let icon_col = |m: &DashboardModel| {
            let v = list_view_stock(m, Instant::now());
            let svc = v
                .rows
                .iter()
                .find(|r| matches!(r.kind, RowKind::Service { .. }))
                .expect("the service row");
            let peek = v
                .rows
                .iter()
                .find(|r| matches!(r.kind, RowKind::Peek { .. }))
                .expect("the peek row");
            let icon = card_icon(&m.cards[0]);
            let icon_col = UnicodeWidthStr::width(
                &svc.service[..svc.service.find(icon).expect("the row carries its icon")],
            );
            let icon_width = UnicodeWidthStr::width(icon);
            let bar_col = UnicodeWidthStr::width(
                &peek.service[..peek
                    .service
                    .find('▏')
                    .expect("the peek carries its body bar")],
            );
            assert_eq!(
                bar_col,
                icon_col + icon_width - 1,
                "the peek bar hangs off the icon's last cell: {:?} under {:?}",
                peek.service,
                svc.service
            );
            icon_col
        };
        // Flat (the boot view): the row and its peek flush to column 0.
        assert!(m.is_flat());
        assert_eq!(
            icon_col(&m),
            0,
            "the flat row opens on its icon at column 0"
        );
        // Grouped: the same card is a peer row of the group headers, so both step in by the
        // chevron lead-in. `toggle_view` flips nothing but the view flag, so the open peek and
        // the card's empty group survive the flip.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        assert!(!m.is_flat());
        assert_eq!(
            icon_col(&m),
            UnicodeWidthStr::width(TREE_TOP_LEVEL_INDENT),
            "the grouped peer row keeps the chevron lead-in"
        );
    }

    #[test]
    fn peek_renders_nested_branch_indented_without_connectors() {
        // AC "a leaf under an agent under a workflow renders indented under its real parents —
        // not flat": drive a real `wf → agent → 3 leaves` branch on a peeked service (the
        // innermost leaf an adversarial multi-line + unicode + long command), render the list,
        // and assert each peek row's Service cell carries the `▏` body bar then the mini-tree's
        // flat `PEEK_INDENT_W`-per-level indent from the shared `connector_prefix` — the
        // ancestor path always shown, no box-drawing anywhere.
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "Manual", false)], // top-level (no group)
        );
        let at = StampTime {
            year: 2026,
            month: 7,
            day: 16,
            hour: 9,
            minute: 0,
            second: 0,
            millis: 0,
        };
        let open = |id: u64, parent: Option<u64>, kind: NodeKind, label: &str, detail: &str| {
            TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: detail.into(),
                },
                at,
            }
        };
        m.apply_trace(
            "svc",
            open(1, None, NodeKind::Workflow, "build the card", ""),
        );
        m.apply_trace("svc", open(2, Some(1), NodeKind::Agent, "implementer", ""));
        m.apply_trace("svc", open(3, Some(2), NodeKind::Cmd, "cargo build", ""));
        m.apply_trace(
            "svc",
            open(4, Some(2), NodeKind::Fs, "crates/tui/src/treeview.rs", ""),
        );
        // The newest (innermost) leaf: multi-line + unicode/wide + long — the input that breaks a
        // naive flat/one-line render. `Tool` label + command detail (the `Bash` shape).
        m.apply_trace(
            "svc",
            open(
                5,
                Some(2),
                NodeKind::Tool,
                "Bash",
                "grep -R 'активная ветвь 🌿' . \\\n  | sort -u | awk '{print $2}' | xargs -I{} \
                 echo 'a deliberately very long multi-line command that must elide' {} ✨",
            ),
        );
        m.select_initial();
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek svc
        m.set_list_content_width(120);

        let peeks: Vec<String> = list_view_stock(&m, Instant::now())
            .rows
            .into_iter()
            .filter(|r| matches!(r.kind, RowKind::Peek { .. }))
            .map(|r| r.service)
            .collect();
        assert_eq!(
            peeks.len(),
            5,
            "wf + agent ancestors then the 3 leaves: {peeks:?}"
        );

        // Every peek row still nests under its service via the `▏` body bar (kept, per plan).
        for svc in &peeks {
            assert!(
                svc.contains(TREE_BODY_BAR),
                "peek keeps the body bar: {svc:?}"
            );
        }
        // The mini-tree indent is the shared `connector_prefix`, drawn after the bar. The
        // ancestor path (wf root, agent) is always shown; the leaves nest one level deeper.
        let bar = TREE_BODY_BAR;
        let cp = crate::treeview::connector_prefix;
        use crate::treeview::{Connector, Guide};
        // The peek's uniform indent columns: one `PEEK_INDENT_W` pad per ancestor, no
        // box-drawing on any row.
        let pads = |ws: &[usize]| -> Vec<Guide> { ws.iter().copied().map(Guide::pad).collect() };
        // Workflow root: no connector (index 0) — the ancestor row is present and flat under the
        // bar, prefixed by its kind glyph (read through `kind_glyph`, so a future re-swap tracks).
        assert!(
            peeks[0].contains(&format!(
                "{} build the card",
                crate::treeview::kind_glyph(afkd_engine::trace::NodeKind::Workflow)
            )),
            "workflow ancestor row: {:?}",
            peeks[0]
        );
        // agent: one indent column in from the root, no connector.
        assert!(
            peeks[1].contains(&format!("{bar}{}", cp(&pads(&[2]), Connector::None))),
            "agent indents one level after the bar: {:?}",
            peeks[1]
        );
        // Leaves under the agent: two indent columns (root + agent), still no connector.
        for leaf in &peeks[2..] {
            assert!(
                leaf.contains(&format!("{bar}{}", cp(&pads(&[2, 2]), Connector::None))),
                "leaf indents two levels: {leaf:?}"
            );
        }
        // The geometry this change installs, measured off the **rendered** rows rather than a
        // hardcoded column: level *n*'s icon starts `PEEK_INDENT_W * n` past the root's, and no
        // box-drawing survives anywhere in the block.
        use crate::treeview::icon_col;
        let wf_icon = crate::treeview::kind_glyph(NodeKind::Workflow);
        let agent_icon = crate::treeview::kind_glyph(NodeKind::Agent);
        let root_col = icon_col(&peeks[0], wf_icon);
        assert_eq!(
            icon_col(&peeks[1], agent_icon) - root_col,
            PEEK_INDENT_W,
            "agent sits one indent right of the workflow: {:?} / {:?}",
            peeks[0],
            peeks[1]
        );
        for (leaf, kind) in peeks[2..]
            .iter()
            .zip([NodeKind::Cmd, NodeKind::Fs, NodeKind::Tool])
        {
            assert_eq!(
                icon_col(leaf, crate::treeview::kind_glyph(kind)) - root_col,
                2 * PEEK_INDENT_W,
                "leaf sits two indents right of the workflow: {:?} / {leaf:?}",
                peeks[0]
            );
        }
        // The whole rendered row, outer gutter included — the service is top-level, so nothing
        // but the peek could contribute a box-drawing glyph here.
        for svc in &peeks {
            assert!(
                !svc.contains(['├', '└', '─', '│']),
                "the peek draws no box-drawing: {svc:?}"
            );
        }

        // The adversarial multi-line command is folded to one logical line — no `\n` leaks and
        // the wide/long text elides with a `…` rather than wrapping or blowing the row.
        assert!(
            !peeks[4].contains('\n'),
            "multi-line leaf folds to one line: {:?}",
            peeks[4]
        );
        assert!(
            peeks[4].contains('…'),
            "the long leaf elides: {:?}",
            peeks[4]
        );
        assert!(
            peeks[4].contains("активная"),
            "unicode survives the fold: {:?}",
            peeks[4]
        );
    }

    #[test]
    fn peek_gutter_nests_under_grouped_and_top_level_services() {
        // For the default 2-cell diamond the gutter reserves just the icon's extra cell
        // past the guide (so the `▏` bar lands under the icon's **last** cell — the reconcile
        // marker is no longer reserved): a grouped board's top-level peek reads `"   ▏ "` (its
        // service row's lead-in, then the icon's extra cell), a mid member `"│   ▏ "`, a last
        // member `"    ▏ "`.
        assert_eq!(
            peek_gutter(TREE_TOP_LEVEL_INDENT, &[], 2),
            format!("{TREE_TOP_LEVEL_INDENT} {TREE_BODY_BAR}")
        );
        assert_eq!(
            peek_gutter(TREE_TOP_LEVEL_INDENT, &[Guide::fixed(true)], 2),
            format!("{TREE_GUIDE_BAR} {TREE_BODY_BAR}")
        );
        assert_eq!(
            peek_gutter(TREE_TOP_LEVEL_INDENT, &[Guide::fixed(false)], 2),
            format!("{TREE_GUIDE_BLANK} {TREE_BODY_BAR}")
        );
        // The flat overview spends no lead-in, so its peek starts one icon-reserve in: the bar
        // lands at column 1, under the 2-cell icon's last cell.
        assert_eq!(peek_gutter("", &[], 2), format!(" {TREE_BODY_BAR}"));
        // A 1-cell custom icon reserves nothing — the bar lands right under the 1-cell icon.
        assert_eq!(
            peek_gutter(TREE_TOP_LEVEL_INDENT, &[], 1),
            format!("{TREE_TOP_LEVEL_INDENT}{TREE_BODY_BAR}")
        );
        assert_eq!(peek_gutter("", &[], 1), TREE_BODY_BAR);
        assert_eq!(
            peek_gutter(TREE_TOP_LEVEL_INDENT, &[Guide::fixed(true)], 1),
            format!("{TREE_GUIDE_BAR}{TREE_BODY_BAR}")
        );
        // A grouped member's lead **is** its guide columns, so the argument is inert there — the
        // flat/grouped decision can only move a top-level row.
        assert_eq!(
            peek_gutter("", &[Guide::fixed(true)], 2),
            peek_gutter(TREE_TOP_LEVEL_INDENT, &[Guide::fixed(true)], 2)
        );
    }

    #[test]
    fn peek_gutter_bar_aligns_under_service_icon() {
        // The peek's `▏` body bar sits under the parent icon's **last** cell in every
        // variant — top-level under either view's lead, mid member, last member — at both icon
        // widths, proven structurally (not hand-typed columns) off
        // the same width identity the service prefix uses: the icon's last cell is at
        // `connector + (icon_width − 1)`, with **no** reconcile-marker term (the peek gutter no
        // longer reserves it). The bar column is the width of the gutter text before the `▏`.
        use unicode_width::UnicodeWidthStr;
        for icon_width in [1, 2] {
            // Top-level: no connector, only the service row's own view-keyed lead — so the bar
            // sits at `lead + (icon_width − 1)`, the same identity one term shorter than a
            // member's, in **both** views (flat's empty lead, grouped's chevron lead-in).
            for lead in ["", TREE_TOP_LEVEL_INDENT] {
                let lead_w = UnicodeWidthStr::width(lead);
                let top = peek_gutter(lead, &[], icon_width);
                let before_bar = top.split(TREE_BODY_BAR.trim_end()).next().unwrap();
                assert_eq!(
                    UnicodeWidthStr::width(before_bar),
                    lead_w + icon_width - 1,
                    "top-level peek bar lands under the icon's last cell \
                     (lead={lead:?}, icon_width={icon_width})"
                );
            }
            // Grouped: a 3-cell connector precedes the icon, so the bar sits at
            // `connector + (icon_width − 1)`.
            let connector_w = UnicodeWidthStr::width(TREE_CONNECTOR_MID);
            assert_eq!(connector_w, UnicodeWidthStr::width(TREE_CONNECTOR_LAST));
            for last in [false, true] {
                let g = peek_gutter(TREE_TOP_LEVEL_INDENT, &[Guide::fixed(!last)], icon_width);
                let before_bar = g.split(TREE_BODY_BAR.trim_end()).next().unwrap();
                assert_eq!(
                    UnicodeWidthStr::width(before_bar),
                    connector_w + icon_width - 1,
                    "grouped peek bar lands under the icon's last cell (last={last}, icon_width={icon_width})"
                );
            }
        }
    }

    #[test]
    fn split_header_row_equals_the_list_row_for_the_same_service() {
        // ADR-0071 header↔list **parity**: the run view's pinned header is built by the SHARED
        // `service_row` seam, so it must equal — cell for cell — the `Row` `list_view` emits
        // for the same top-level service. One adversarial BUSY fixture (a wide-unicode name, a
        // running `▶ Busy` badge with a live elapsed, a real trigger, and a recent activity
        // age), so parity holds over a *rich* row, not the empty idle case a `foo` fixture hides
        // behind. The two paths reading one builder is the guarantee the header can't drift.
        let now = Instant::now();
        let mut m = DashboardModel::seed(
            "afkd.conf",
            now,
            // Empty group ⇒ top-level (bare, un-namespaced), and the model boots flat, so the
            // list row carries no prefix at all — neither a tree connector nor a lead-in.
            vec![CardModel::seed("宽字符服务_afkd_selfdev", "Kanban", false)],
        );
        let card = &mut m.cards[0];
        card.badge = Badge::Busy;
        card.in_flight_since = Some(now - Duration::from_secs(712)); // ▶ Busy 11m 52s
        card.last_activity_at = Some(now - Duration::from_secs(1)); // 1s ago

        let list = list_view_stock(&m, now);
        let list_row = list
            .rows
            .iter()
            .find(|r| r.name == "宽字符服务_afkd_selfdev")
            .expect("the service's list row");
        // The header row through the shared seam (empty connector — a header sits at column 0).
        let header = service_row(&m, &m.cards[0], "", NameStyle::Qualified, now);
        // Parity is now **exact**, with nothing to discount: the flat overview spends no lead-in
        // either, so the list row for a top-level service is byte-identical to the pinned header
        // row — every cell out of the one shared builder, including the composed `service` string
        // and the `name_range` composed from its prefix.
        assert_eq!(
            list_row.service, header.service,
            "the list row's cell is the header row's cell, byte for byte"
        );
        assert_eq!(
            &header, list_row,
            "the run-view header row equals the list row (one shared `service_row` seam)"
        );
        // The fixture is genuinely BUSY/rich, not the empty idle case, so the parity is meaningful.
        assert!(
            matches!(
                header.kind,
                RowKind::Service {
                    badge: Badge::Busy,
                    elapsed: Some(_),
                    ..
                }
            ),
            "the header carries the running badge + its live elapsed: {:?}",
            header.kind
        );
        assert_eq!(header.liveness, "1s", "a recent activity age renders");
        assert!(header.service.contains("宽字符服务_afkd_selfdev"));
        assert_eq!(
            header.service.find(card_icon(&m.cards[0])),
            Some(0),
            "the header's icon sits at column 0 — no connector and no indent: {:?}",
            header.service
        );
    }

    #[test]
    fn a_family_runs_header_row_equals_its_list_row() {
        // The same header↔list parity for a multi-copy family: the run view on the family row
        // pins the family's row card through the shared `service_row` seam, so its header
        // carries the very count and busy share the list row does. Over the shared family
        // board, both families — the busy `instances 3` pool and the wide-unicode pool of one.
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
    fn the_attach_seed_draws_even_when_it_lands_after_the_render_instant() {
        // ADR-0080 §3's attach seed: the host replays its last reading onto a new client's
        // queue, and `drive_top` sampled its first `render_now` *before* that frame folded — so
        // the only reading in the ring is stamped past the render instant. Quantization exists
        // to hold a *drawn* lane still and there is none yet, so the strip populates at attach
        // rather than sitting blank for a cadence.
        let now = Instant::now();
        let mut m = model();
        m.set_list_content_width(100);
        m.set_host_load(load(), now + Duration::from_millis(5));
        let strip = view(&m, now).load.expect("the attach seed draws a strip");
        assert_eq!(strip_width(&strip), 99);
        assert_eq!(lane_widths(&strip), vec![13, 13, 12, 12]);
        assert_eq!(
            lanes(&strip),
            vec![
                "            ▄".to_string(),
                "            ▅".to_string(),
                "           ▅".to_string(),
                "           ▁".to_string()
            ],
            "the seed draws one lit cell behind blanks, as any one-sample client does"
        );
    }

    #[test]
    fn the_strips_geometry_holds_still_as_the_readings_change_magnitude() {
        // The row's own geometry must not move under the lanes as the traffic crosses a
        // magnitude: [`format_bytes`] spells one in anything from one cell (`0`) to five
        // (`9.9T`), and an unpadded value shifts the whole row sideways and re-slices all four
        // lanes to a different depth of the ring every time a rate crosses an octave. Five
        // windows at one width, from silent to gigabit.
        let mut geometry: Option<(Vec<usize>, Option<LoadSpan>, usize)> = None;
        // Whatever the traffic, the row still opens on the cpu label at column 0.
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
            let (widths, head, width) = (
                lane_widths(&strip),
                strip.spans.first().cloned(),
                strip_width(&strip),
            );
            assert_eq!(
                widths,
                vec![13, 13, 12, 12],
                "the lanes re-sliced at {rate} B/s"
            );
            assert_eq!(
                head.as_ref().map(|s| s.text.as_str()),
                Some(LOAD_CPU_LABEL),
                "the row opened on something other than the cpu label at {rate} B/s"
            );
            assert_eq!(width, 99, "the row left the pane edge at {rate} B/s");
            let drawn = (widths, head, width);
            match &geometry {
                None => geometry = Some(drawn),
                Some(first) => assert_eq!(&drawn, first, "the row moved at {rate} B/s"),
            }
        }

        // The pad is a **minimum**, never a clip: an absurd rate off the wire overruns it, and
        // `plan_load_strip`'s measure-then-shed loop — not the pad — is what keeps "never
        // clips" a property.
        let absurd = vec![
            HostLoad {
                rx_bps: u64::MAX,
                tx_bps: u64::MAX,
                ..load()
            };
            TREND_MAX_CELLS
        ];
        let strip = plan_load_strip(&absurd, 100).expect("an absurd reading still draws");
        assert!(
            strip_width(&strip) <= 100,
            "the strip overran the pane: {:?}",
            strip_text(&strip)
        );
        assert!(
            strip_text(&strip).contains("16777216T/s"),
            "the value was clipped rather than the lanes shortened: {:?}",
            strip_text(&strip)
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
    }

    #[test]
    fn the_shed_rungs_light_their_values_and_dim_their_labels() {
        // The other half of the fix, at every rung below the trends: with no lane to light,
        // the **values** take normal weight while the labels, arrows and connectors stay dim,
        // so the loud thing in the row is the reading rather than a texture beside it. The
        // values also lose the leading space the lanes were separated by — `mem 9.7G/16G`,
        // never `mem  9.7G/16G`.
        for (w, text, lit) in [
            (
                71,
                "CPU  38% · Mem 9.7G/16G · Net ↓1.2M/s ↑88k/s",
                vec![" 38%", "9.7G/16G", "1.2M/s", "88k/s"],
            ),
            (43, "CPU  38% · Mem 9.7G/16G", vec![" 38%", "9.7G/16G"]),
            (22, "CPU  38%", vec![" 38%"]),
        ] {
            let strip = plan_load_strip(&window(), w).unwrap();
            assert_eq!(strip_text(&strip), text, "the shed rung at {w}");
            assert_eq!(strip_lit(&strip), lit, "the lit runs at {w}");
            assert!(
                lane_widths(&strip).is_empty(),
                "a shed rung still carries a lane at {w}"
            );
        }
    }

    #[test]
    fn the_strip_renders_only_the_reading_it_was_given() {
        // The strip draws the numbers it was handed and nothing else, so
        // the machine it describes is whichever one sent them. Driven over a reading no
        // machine running this test could produce — a 7.6 TB working set on an 8 TiB box
        // moving 3 GiB/s — which a strip fed by a local `/proc` read could never show.
        // `top::tests::a_host_load_frame_folds_the_daemons_numbers_verbatim` is the other
        // half: those same numbers arriving off the wire.
        let remote = HostLoad {
            cpu_pct: 97,
            mem_used: 7_600_000_000_000,
            mem_total: 8 * 1024 * 1024 * 1024 * 1024,
            rx_bps: 3 * 1024 * 1024 * 1024,
            tx_bps: 0,
        };
        let strip =
            plan_load_strip(&vec![remote; TREND_MAX_CELLS], 100).expect("a wide pane draws it");
        assert_eq!(
            strip_text(&strip),
            "CPU █████████████  97% · Mem ▇▇▇▇▇▇▇▇▇▇▇▇▇ 6.9T/8.0T · Net ↓▆▆▆▆▆▆▆▆▆▆▆▆ 3.0G/s ↑▁▁▁▁▁▁▁▁▁▁▁▁    0/s"
        );
    }

    #[test]
    fn the_strip_blanks_when_the_sample_is_stale_or_missing_or_frozen() {
        // Blank, never stale and never frozen: the four ways a strip has nothing honest to
        // say all resolve to the same `None`, which the shell paints as the row it reserves
        // anyway. Driven through `list_view` — the surface that owns the staleness decision —
        // with the pane width the shell stamps.
        let now = Instant::now();
        let mut m = model();
        m.set_list_content_width(100);
        assert_eq!(view(&m, now).load, None, "no sample yet → a blank row");

        m.set_host_load(load(), now - Duration::from_secs(2));
        assert!(
            view(&m, now).load.is_some(),
            "two heartbeats old is still live — a dropped frame must not blank the strip"
        );

        m.set_host_load(load(), now - Duration::from_secs(4));
        assert_eq!(
            view(&m, now).load,
            None,
            "past three cadences the reading is stale, so it is not drawn"
        );

        // A daemon that went away mid-session: the client pins its render clock at the drop,
        // so age alone would stop growing and a reading captured a second earlier would sit
        // there looking live. The disconnected flag is what makes the blanking honest.
        m.set_host_load(load(), now);
        assert!(view(&m, now).load.is_some(), "a fresh reading draws");
        m.mark_disconnected();
        assert_eq!(
            view(&m, now).load,
            None,
            "the frozen board carries no live-looking load numbers"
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
    /// the widest lane name (`ops::gpu`) exactly fits past the floor's 50, the very number
    /// ADR-0025 quotes. Here the section has no slack at all, so `Capacity` sits at
    /// `QUEUE_CAPACITY_MIN` and every golden below is the section's narrow-end picture
    /// (`the_stretch_is_purely_additive_below_its_floor` pins that it is the pre-stretch one,
    /// modulo the counts' retired leading pad). An **unstamped** model reads 0 and floors the
    /// name column at `QUEUE_NAME_COL_MIN`, which
    /// `an_unstamped_model_still_composes_a_whole_line` pins.
    fn stamped_queue_board() -> DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        m.set_list_content_width(
            QUEUE_LANE_PREFIX_W + UnicodeWidthStr::width("ops::gpu") + queue_floor_cols(),
        );
        m
    }

    /// The same fixture on a **wide** terminal, where the stretch has slack to spend: `Capacity`
    /// takes every cell past the name column's content fit and the floor's 50, so the section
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
        // The three lanes between them cover what breaks a sample: a one-digit width with one
        // waiter, a lane of capacity 1 with nine stacked behind it, and a 32-wide lane whose bar
        // the floor's field has to cut — so both marks are documented.
        let cols = queue_cols(
            QUEUE_LANE_PREFIX_W + UnicodeWidthStr::width("ops::gpu") + queue_floor_cols(),
            UnicodeWidthStr::width("ops::gpu"),
        );
        assert_eq!(
            cols,
            QueueCols {
                name: 11,
                capacity: QUEUE_CAPACITY_MIN
            }
        );
        let line = |lane: &str, parallelism: Option<u32>, held: usize, waiting: usize| {
            queue_lane_line(cols, lane, parallelism, held, waiting).0
        };
        let header = queue_header_line(cols);
        let gpu = line("ops::gpu", Some(3), 2, 1);
        // The over-held lane: capacity 1, two runs holding it, five stacked behind — the
        // bar past its own width, so neither manual's mock can drift back to a clamped one.
        let cpu = line("ops::cpu", Some(1), 2, 5);
        let io = line("ops::io", Some(1), 1, 9);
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
    fn a_lane_row_reads_its_bar_its_width_and_who_holds_it() {
        let m = stamped_queue_board();
        let v = view(&m, m.started);
        assert_eq!(
            queue_header(&v),
            "Queue         Capacity           Parallelism   Held   Waiting"
        );
        let lines: Vec<String> = queue_cells(&v).into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            [
                "🧵 ops::gpu   ▮▮▯ ╎ ∙            3             2      1",
                "🧵 ops::io    ▯                  1             0      0",
                "🧵 wide       ▯▯▯▯▯ +7           12            0      0",
            ]
        );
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
                .map(|l| (l.lane.to_string(), l.parallelism, l.held, l.waiting))
                .collect();
            for (lane, parallelism, held, waiting) in &data {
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
                let width = match parallelism {
                    Some(n) => n.to_string(),
                    None => "?".to_string(),
                };
                for (col, want) in [
                    (QueueColumn::Parallelism, width),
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
    fn a_lane_line_starts_at_column_zero_in_both_views() {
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
    }

    #[test]
    fn the_sections_columns_cost_the_fifty_the_docs_quote() {
        // The section's own geometry, pinned where the docs and the width fold both read it: a
        // lane needs `name column + 50` cells for its row to paint whole. Folded from the
        // column order rather than typed, so a sixth column moves this number instead of
        // leaving it stale — and every column, at the name column's own floor, still holds its
        // header label.
        assert_eq!(QUEUE_COLUMN_ORDER.len(), 5);
        assert_eq!(queue_floor_cols(), 50);
        assert_eq!(
            QUEUE_COLUMN_ORDER.map(QueueColumn::label),
            ["Queue", "Capacity", "Parallelism", "Held", "Waiting"]
        );
        let floor = QueueCols {
            name: QUEUE_NAME_COL_MIN,
            capacity: QUEUE_CAPACITY_MIN,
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

    #[test]
    fn a_long_service_name_moves_no_queue_cell() {
        let mut m = stretched_queue_board();
        let before = view(&m, m.started);
        let before = (queue_header(&before), queue_cells(&before));
        for card in m.cards.iter_mut().filter(|c| c.name == "lonely") {
            card.name = "a-service-name-far-longer-than-every-lane-name-on-this-board".to_string();
        }
        let after = view(&m, m.started);
        assert_eq!(
            (queue_header(&after), queue_cells(&after)),
            before,
            "a service name reached the queue section"
        );
    }

    /// The widths the stretch is swept over, the first three folded from the section's own
    /// floor rather than picked: `QUEUE_NAME_COL_MIN + queue_floor_cols()` (**56**, the absolute
    /// floor, where the name column sits at its minimum and the two arms of the `max` swap),
    /// `QUEUE_LANE_PREFIX_W + width("ops::gpu") + queue_floor_cols()` (**61**, the fixture's own
    /// content floor) and one column above it (**62**); then a stock terminal, the shell
    /// fixtures' 110, and two wide ones — 200 and a 400-column ultrawide, where the slack is
    /// larger than the whole rest of the table. They stay literals so the sweep reads as a
    /// ladder; the folds above are the recipe the next floor move follows.
    const STRETCH_WIDTHS: [usize; 7] = [56, 61, 62, 80, 110, 200, 400];

    /// The queue fixture stamped at content width `w`, with its `ops::io` lane renamed to
    /// `lane` — how the adversarial lane names (long, wide-CJK, one cell) are put through the
    /// whole fold → view → row path rather than only through the composer.
    fn queue_board_named(w: usize, lane: &str) -> DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::io") {
            card.queue = lane.to_string();
        }
        m.set_list_content_width(w);
        m
    }

    /// The lane names the section has to lay whatever its width: the fixture's own `::`-bearing
    /// and short ones, a name far longer than any column, a **wide-CJK** one whose every char
    /// is two cells, and a single-cell one.
    const ADVERSARIAL_LANES: [&str; 4] = [
        "ops::io",
        "ops::an-extremely-long-lane-name-indeed-yes",
        "ops::監視サービス夜間",
        "q",
    ];

    #[test]
    fn the_section_fills_the_content_width_it_is_given() {
        // Past its floor the section spends the width it is given — the five columns and
        // their four gutters sum to `content_w` exactly, so the header line *is* that width and
        // the last column (`Waiting`) opens 7 cells from the right edge instead of the section
        // stopping wherever the longest lane name happened to end. Swept over every adversarial
        // lane name, because the sink is `Capacity` now: the name column moves with the board, and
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
        // squeezes to its own minimum and `Capacity` stops at its.
        let cols = queue_cols(55, UnicodeWidthStr::width("ops::gpu"));
        assert_eq!(
            cols,
            QueueCols {
                name: QUEUE_NAME_COL_MIN,
                capacity: QUEUE_CAPACITY_MIN
            }
        );
        let narrow = queue_header_line(cols);
        assert!(
            UnicodeWidthStr::width(narrow.as_str()) > 55,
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
        // A second member for the one-wide `ops::io` lane, so its slot has someone to hand to.
        let mut backfill = CardModel::seed("shipping::io-backfill", "Every 5m", false);
        backfill.group = "shipping".to_string();
        backfill.queue = "ops::io".to_string();
        backfill.queue_parallelism = Some(1);
        m.cards.push(backfill);
        let run = Duration::from_secs(42);
        let reel = [
            ServiceEvent::RunStarted {
                service: "shipping::io-sync".to_string(),
            },
            ServiceEvent::Queued {
                service: "shipping::io-backfill".to_string(),
                queue: "ops::io".to_string(),
            },
            // The handover gap: the slot is free and one member is still waiting at the door.
            ServiceEvent::RunOk {
                service: "shipping::io-sync".to_string(),
                elapsed: run,
            },
            ServiceEvent::RunStarted {
                service: "shipping::io-backfill".to_string(),
            },
            ServiceEvent::RunOk {
                service: "shipping::io-backfill".to_string(),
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
                .find(|l| l.lane == "ops::io")
                .map(|l| (l.held, l.waiting))
                .expect("the ops::io lane");
            let (_, line) = lanes
                .iter()
                .find(|(name, _)| name == "ops::io")
                .expect("an ops::io row");
            for (col, want) in [(QueueColumn::Held, io.0), (QueueColumn::Waiting, io.1)] {
                assert_eq!(
                    queue_number(line, cols, col),
                    want.to_string(),
                    "{step}: ops::io's {col:?} count: {line:?}"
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
    fn the_stretch_lands_only_on_the_capacity_column() {
        // `Capacity` is the sole sink. Every other column keeps its named width at every
        // width the section is given — `Queue` exactly the content fit over the board's own
        // lane names, and the three counted ones exactly their own labels — the gutters stay
        // `COLUMN_SPACING`, and on a real line every count opens at its column's first cell
        // whatever the slack.
        let spacing = crate::shell::COLUMN_SPACING as usize;
        let widest = UnicodeWidthStr::width("ops::gpu");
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
            assert_eq!(QueueColumn::Capacity.width(cols), cols.capacity);
            for (col, want) in [
                (QueueColumn::Parallelism, 11),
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
            let (line, _, _) = queue_lane_line(cols, "ops::gpu", Some(3), 2, 1);
            for (col, want) in [
                (QueueColumn::Parallelism, "3"),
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
        // The slack lands on `Capacity` **cell for cell**: a wider terminal buys that field
        // exactly what it added and nothing else — the name column, being a content fit, has
        // stopped growing by 59.
        for pair in STRETCH_WIDTHS.windows(2) {
            let (narrow, wide) = (pair[0], pair[1]);
            let (a, b) = (queue_cols(narrow, widest), queue_cols(wide, widest));
            assert_eq!(
                b.capacity + b.name - (a.capacity + a.name),
                wide - narrow,
                "{narrow} → {wide} cols: the slack went somewhere else"
            );
            if narrow >= QUEUE_LANE_PREFIX_W + widest + queue_floor_cols() {
                assert_eq!(
                    a.name, b.name,
                    "{narrow} → {wide} cols: the name column kept growing past its content"
                );
                assert_eq!(
                    b.capacity - a.capacity,
                    wide - narrow,
                    "{narrow} → {wide} cols: `Capacity` did not take the slack"
                );
            }
        }
    }

    #[test]
    fn a_lane_moves_only_the_bar_and_a_service_moves_nothing() {
        // A lane name reaches the section's **first** column and nothing else. At 200
        // columns, four boards that differ in every way the section could plausibly read — a
        // lane renamed far past every other lane name, a lane dropped, a lane added, and a
        // service renamed past every lane name — leave the three counts' **origins** and their
        // **cells** exactly where the base board put them; only the `Capacity` field's x may
        // slide, and the service-renamed board moves nothing at all.
        let w = 200;
        let lines = |m: &DashboardModel| -> (String, Vec<(String, String)>) {
            let v = view(m, m.started);
            (queue_header(&v), queue_cells(&v))
        };
        let counted = [
            QueueColumn::Parallelism,
            QueueColumn::Held,
            QueueColumn::Waiting,
        ];
        let base = stretched_at(w);
        let base_cols = cols_of(&base);
        let (header, want) = lines(&base);

        let renamed_lane = queue_board_named(w, "ops::a-lane-name-fully-forty-two-cells-wide");
        let mut dropped = stretched_at(w);
        dropped.cards.retain(|c| c.queue != "ops::io");
        let mut added = stretched_at(w);
        let mut extra = CardModel::seed("ops::new-hand", "Every 5m", false);
        extra.group = "ops".to_string();
        extra.queue = "ops::an-added-lane".to_string();
        extra.queue_parallelism = Some(4);
        added.cards.push(extra);
        let mut renamed_service = stretched_at(w);
        for card in renamed_service
            .cards
            .iter_mut()
            .filter(|c| c.name == "lonely")
        {
            card.name = "a-service-name-far-longer-than-every-lane-name-on-this-board".to_string();
        }

        // The two boards whose widest lane name really did change: their `Capacity` field **must**
        // have slid, or every assertion below would hold on a build where nothing was elastic.
        for (what, m) in [("a lane renamed", &renamed_lane), ("a lane added", &added)] {
            assert_ne!(
                queue_col_x(cols_of(m), QueueColumn::Capacity),
                queue_col_x(base_cols, QueueColumn::Capacity),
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
        // The stretch only ever *adds* cells, and it adds them to `Capacity` alone. The name
        // column **is** the 2026-09-06 content fit again — equal to it at every width, not
        // merely no smaller — while `Capacity` never drops below its own floor and sits exactly on
        // it at and below the board's own content floor. There the composed header and every
        // composed lane line are byte-identical to the pre-stretch ones, elisions included, so
        // the narrow end of the section is the same picture it always was — asserted as a
        // property rather than at one width.
        //
        // The rule, spelled out here rather than called, so the assertion is a re-derivation
        // and not a tautology: the widest lane name plus the lane prefix, clamped into
        // `[QUEUE_NAME_COL_MIN, content_w − 50]`.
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
                    cols.capacity >= QUEUE_CAPACITY_MIN,
                    "{lane} at {w} cols: `Capacity` fell through its floor ({})",
                    cols.capacity
                );
                if w > floor {
                    // Past the board's own floor every cell of the stretch is the sink's.
                    assert_eq!(
                        cols.capacity,
                        QUEUE_CAPACITY_MIN + (w - floor),
                        "{lane} at {w} cols: `Capacity` did not take the whole stretch"
                    );
                    continue;
                }
                assert_eq!(
                    cols.capacity, QUEUE_CAPACITY_MIN,
                    "{lane} at {w} cols: the narrow end grew a slack sink"
                );
                // …and the lines themselves, not just the numbers they are laid at.
                let pre = QueueCols {
                    name: before,
                    capacity: QUEUE_CAPACITY_MIN,
                };
                let m = queue_board_named(w, lane);
                let v = view(&m, m.started);
                assert_eq!(queue_header(&v), queue_header_line(pre));
                for (name, line) in queue_cells(&v) {
                    let want = m
                        .queue_lanes()
                        .iter()
                        .find(|l| l.lane == name)
                        .map(|l| queue_lane_line(pre, l.lane, l.parallelism, l.held, l.waiting))
                        .expect("the lane");
                    assert_eq!(line, want.0, "{lane} at {w} cols: {name}'s line moved");
                }
            }
        }
    }

    #[test]
    fn every_lane_cell_starts_at_the_same_column_whatever_the_widths_are() {
        // The card's fix at the pure layer, over the five widths that used to disagree: a
        // lane of capacity 1, a lane filling the cells this field's floor pays for, a 32-wide lane
        // whose bar the floor has to cut and mark, a lane of
        // width **zero**, and a lane of unknown width. Every one of them puts its `Capacity`,
        // `Parallelism`, `Held` and `Waiting` cells at the same column, so widening one lane
        // cannot move another lane's.
        //
        // Each width is swept across the **pip field's** every regime too — nobody waiting, one
        // waiter, its floor's own four, one past that, and far past it — because a run queuing or
        // being admitted must move no column beside it, and the pips now share the `Capacity`
        // field with the bar, so the sweep proves it over the merged field.
        let cols = QueueCols {
            name: 12,
            capacity: QUEUE_CAPACITY_MIN,
        };
        for (parallelism, held) in [
            (Some(1), 0),
            (Some(8), 8),
            (Some(32), 3),
            (Some(0), 0),
            (None, 0),
        ] {
            for waiting in [0, 1, QUEUE_WAIT_MAX, QUEUE_WAIT_MAX + 1, 9] {
                let (line, name, _) = queue_lane_line(cols, "ops::gpu", parallelism, held, waiting);
                assert_eq!(&line[name], "ops::gpu", "{line:?}");
                // Slicing at the column origins the order folds yields each cell's own value —
                // which *is* the claim that every cell stands at the same column on every lane,
                // whatever the widths and however many wait.
                assert_eq!(
                    queue_cell(&line, cols, QueueColumn::Queue).trim_end(),
                    format!("{QUEUE_LANE_GLYPH} ops::gpu")
                );
                let width = match parallelism {
                    Some(n) => n.to_string(),
                    None => "?".to_string(),
                };
                for (col, want) in [
                    (QueueColumn::Parallelism, width),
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
        let (long, _, _) = queue_lane_line(cols, "ops::gpu", Some(4), 1, 128);
        assert_eq!(
            cell_at(&long, "128"),
            queue_col_x(cols, QueueColumn::Waiting),
            "{long:?}"
        );
        // …and the column before it still starts on its own origin — read through the column
        // slice, not a `find`, because a run's own `+N` can spell that digit too.
        assert_eq!(
            queue_number(&long, cols, QueueColumn::Parallelism),
            "4",
            "the wide count moved the column before it: {long:?}"
        );
    }

    #[test]
    fn a_lane_draws_its_bar_and_its_pips_in_one_capacity_field() {
        // Over the bar's every regime crossed with the pip field's: nobody waiting draws neither
        // fence nor pip, one waiter one pip, nine waiters nine pips, and a run the field cannot
        // hold whole ends in a `+N` naming exactly what it did not draw.
        let cols = QueueCols {
            name: 12,
            capacity: QUEUE_CAPACITY_MIN,
        };
        let cells = |parallelism: Option<u32>, held: usize, waiting: usize, col: QueueColumn| {
            let (line, _, _) = queue_lane_line(cols, "ops::gpu", parallelism, held, waiting);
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
        // what it **holds**, so its bar cannot come back shorter than the `Held` cell. A width
        // of `0` and an unknown width are no carve-out — both resolve to a capacity of `0`, so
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
        assert!(drawn <= 40, "a skewed width drew {drawn} cells");
        assert_eq!(drawn + hidden.unwrap_or(0), u32::MAX as usize);
        for (parallelism, held, want) in [
            (Some(1), 0usize, "▯"),
            (Some(3), 2, "▮▮▯"),
            (Some(8), 8, "▮▮▮▮▮▮▮▮"),
            // A lane still **draining a narrow** holds more runs than its new capacity: the
            // bar grows past the width rather than clamping to it, so its solid run is the
            // `Held` count and the two can never disagree.
            (Some(2), 4, "▮▮▮▮"),
            // The same at a width of `0` and at an unknown one: a paused lane's still-running
            // run, and a lane the daemon has sent no width for, each draw what they hold.
            (Some(0), 1, "▮"),
            (None, 2, "▮▮"),
            // Past what this field holds the bar is cut, not dropped: four cells and the
            // twenty-eight it could not draw. At the section's floor that costs the bar half
            // its cells — accepted, the exact number stands two columns right.
            (Some(12), 0, "▯▯▯▯▯ +7"),
            (Some(32), 3, "▮▮▮▯ +28"),
            // The two widths with no capacity to picture, and nobody waiting either: the column is
            // still there, blank — no door standing on its own.
            (Some(0), 0, ""),
            (None, 0, ""),
        ] {
            assert_eq!(
                cells(parallelism, held, 0, QueueColumn::Capacity),
                want,
                "the bar for ({parallelism:?}, {held})"
            );
        }
        // The pips ride in the same cell, behind the bar's own door — so where they start is
        // where the row's own width put the bar's last cell, and they count for as far as the
        // field reaches. (The lane is full throughout, so nobody waiting is the bare
        // `▮`: no fence, no pips, and no trailing space either.)
        for (parallelism, held, waiting, want) in [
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
                cells(parallelism, held, waiting, QueueColumn::Capacity),
                want,
                "the wait for ({parallelism:?}, held {held}, {waiting})"
            );
        }
        // The bar's solid run **is** the `Held` cell,
        // over the bar's regimes crossed with the queue's, at the floor and one cell either
        // side of it. Read off the range the composer handed down and against the cell it
        // composed three columns right — never scanned for a glyph. The one case it does not
        // cover is a bar the field had to cut, whose run is what fit beside its own `+N`; the
        // guard is the bar's **budget**, the field less its door and the pips' floor.
        for capacity in [
            QUEUE_CAPACITY_MIN - 1,
            QUEUE_CAPACITY_MIN,
            QUEUE_CAPACITY_MIN + 1,
        ] {
            let cols = QueueCols { name: 12, capacity };
            let bar_budget = capacity - (QUEUE_FENCE_W + QUEUE_WAIT_CELLS);
            for parallelism in [None, Some(0), Some(1), Some(2), Some(8), Some(32)] {
                for held in [0usize, 1, 2, 5, 40] {
                    for waiting in [0, 1, 9, 1_000] {
                        let (line, _, r) =
                            queue_lane_line(cols, "ops::gpu", parallelism, held, waiting);
                        let solid = line[r.held.clone()].chars().count();
                        assert!(
                            solid <= held,
                            "({parallelism:?}, held {held}, waiting {waiting}) drew {solid} \
                             solid cells for {held} holders: {line:?}"
                        );
                        // What the bar fits is `max(capacity, held)` cells; a target past the
                        // budget is the cut case, pinned by its own arms above.
                        let target = parallelism
                            .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
                            .max(held);
                        if target <= bar_budget {
                            assert_eq!(
                                solid.to_string(),
                                queue_number(&line, cols, QueueColumn::Held),
                                "({parallelism:?}, held {held}, waiting {waiting}) at {capacity} \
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
        for capacity in [
            QUEUE_CAPACITY_MIN - 1,
            QUEUE_CAPACITY_MIN,
            QUEUE_CAPACITY_MIN + 1,
        ] {
            let cols = QueueCols { name: 12, capacity };
            for parallelism in [None, Some(0), Some(1), Some(8), Some(12), Some(32)] {
                for waiting in [0, 1, 4, 9, 40, 1_000] {
                    let (line, _, r) = queue_lane_line(cols, "ops::gpu", parallelism, 2, waiting);
                    let field = UnicodeWidthStr::width(&line[r.held.start..r.waiting.end]);
                    assert!(
                        field <= capacity,
                        "({parallelism:?}, waiting {waiting}) outgrew a {capacity}-cell field"
                    );
                }
            }
        }
        // …and the `Capacity` **cell** is still exactly its column wide at the section's floor,
        // whatever the field drew into it — so a bar-less lane that now draws a door and a run
        // of pips pads out like any other and moves no column right of it.
        let floor = QueueCols {
            name: 12,
            capacity: QUEUE_CAPACITY_MIN,
        };
        // The column the field pads out to is the one the next column starts after, so pin that
        // ladder once — it is a property of the widths alone, which no lane's shape can move.
        assert_eq!(
            queue_col_x(floor, QueueColumn::Parallelism),
            queue_col_x(floor, QueueColumn::Capacity)
                + floor.capacity
                + crate::shell::COLUMN_SPACING as usize,
            "the column after the field moved"
        );
        for parallelism in [None, Some(0), Some(1), Some(12), Some(32)] {
            for waiting in [0, 1, 5, 20, 1_000] {
                let (line, _, _) = queue_lane_line(floor, "ops::gpu", parallelism, 1, waiting);
                assert_eq!(
                    UnicodeWidthStr::width(queue_cell(&line, floor, QueueColumn::Capacity).as_str()),
                    floor.capacity,
                    "({parallelism:?}, waiting {waiting}) left a field that is not its column wide: {line:?}"
                );
            }
        }
        // The queue behind a lane
        // moves on every frame a run is queued or admitted, and none of that redraws the bar.
        let bar_of = |waiting: usize| {
            let (line, _, r) = queue_lane_line(cols, "ops::gpu", Some(12), 3, waiting);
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
        for (parallelism, waiting, want) in [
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
                cells(parallelism, 1, waiting, QueueColumn::Waiting),
                want,
                "the count for ({parallelism:?}, {waiting})"
            );
        }
        // A count wider than the `Waiting` label outgrows its own column and widens its **own**
        // row's tail — the section's one deliberate exception, so it is read off the line's
        // end, not its column. `Waiting` is the last column, so nothing stands right of it.
        let (long, _, _) = queue_lane_line(cols, "ops::gpu", Some(8), 8, 128);
        assert!(long.ends_with("128"), "{long:?}");
    }

    #[test]
    fn a_stretched_field_draws_a_whole_lane_of_capacity_thirty_two() {
        // Given the room, the widest lane afkd will take
        // (`MAX_QUEUE_PARALLELISM`) draws **one cell per unit of capacity** and no mark at all — the case
        // that painted an empty field before this change. Its five held cells lead, and the pips
        // behind the fence count a forty-deep queue out in full.
        let cols = QueueCols {
            name: 11,
            capacity: 32 + QUEUE_FENCE_W + 40,
        };
        let (line, _, capacity) = queue_lane_line(cols, "bulk", Some(32), 5, 40);
        assert_eq!(&line[capacity.held.clone()], "▮".repeat(5));
        assert_eq!(&line[capacity.free.clone()], "▯".repeat(27));
        assert_eq!(&line[capacity.fence.clone()], QUEUE_FENCE);
        assert_eq!(&line[capacity.waiting.clone()], "∙".repeat(40));
        assert!(
            !line.contains('+'),
            "nothing was hidden, so nothing is marked: {line:?}"
        );
    }

    #[test]
    fn a_draining_narrow_paints_its_holders_and_a_zero_and_an_unknown_width_say_so() {
        // The edges of a lane line, whole and pure: a lane draining a narrow grows its bar to
        // what it **holds**, so the picture cannot contradict the `Held` cell beside it, while
        // its waiters still get their pips right behind it; a lane paused at `0` with a run
        // still in flight draws that run's cell and opens on the **after-bar** door; a lane
        // whose daemon has sent no width at all and holds nothing paints no bar but keeps the
        // column, reading `?` under `Parallelism` — a blank column mid-row would read as a
        // paint fault, so it says it does not know instead, and one that *does* hold draws its
        // holders under that same `?`; a lane whose width really **is**
        // zero reads `0`, because `?` is the spelling for "unknown" and a zero-wide lane is
        // not unknown (ADR-0079 §2h); and both of those bar-less lanes still open the field
        // with the lead door and stack their waiters behind it. The lines are pinned whole, so
        // the two bar-less ones are told apart by a byte rather than by inference.
        let cols = QueueCols {
            name: 11,
            capacity: QUEUE_CAPACITY_MIN,
        };
        let (draining, _, _) = queue_lane_line(cols, "ops::gpu", Some(2), 4, 1);
        assert_eq!(
            draining,
            "🧵 ops::gpu   ▮▮▮▮ ╎ ∙           2             4      1"
        );
        // Paused at `0` and still holding one: the run is on the row where it used to be
        // invisible, and the three-cell door after it is what says the pips are not bar cells.
        let (held_paused, _, _) = queue_lane_line(cols, "ops::gpu", Some(0), 1, 5);
        assert_eq!(
            held_paused,
            "🧵 ops::gpu   ▮ ╎ ∙∙∙∙∙          0             1      5"
        );
        // An unknown width holding two: the cell still says it does not know, and the bar still
        // says what the lane holds — the `?` and the holders are independent facts.
        let (held_unknown, _, _) = queue_lane_line(cols, "ops::gpu", None, 2, 1);
        assert_eq!(
            held_unknown,
            "🧵 ops::gpu   ▮▮ ╎ ∙             ?             2      1"
        );
        let (unknown, _, _) = queue_lane_line(cols, "ops::gpu", None, 0, 5);
        assert_eq!(
            unknown,
            "🧵 ops::gpu   ╎ ∙∙∙∙∙            ?             0      5"
        );
        assert_eq!(queue_number(&unknown, cols, QueueColumn::Parallelism), "?");
        assert_eq!(
            queue_cell(&unknown, cols, QueueColumn::Capacity).trim_end(),
            "╎ ∙∙∙∙∙",
            "an unknown width holding nothing draws no bar, but it draws whoever waits"
        );
        // A width of zero, with five waiting on it: the number is the width, the `Capacity` field
        // is the door and five pips with nothing inside it, and `Waiting` still carries the
        // whole count.
        let (zero, _, _) = queue_lane_line(cols, "ops::gpu", Some(0), 0, 5);
        assert_eq!(
            zero,
            "🧵 ops::gpu   ╎ ∙∙∙∙∙            0             0      5"
        );
        assert_eq!(
            queue_number(&zero, cols, QueueColumn::Parallelism),
            "0",
            "a zero-wide lane reads its width, not `?`"
        );
        assert_eq!(
            queue_cell(&zero, cols, QueueColumn::Capacity).trim_end(),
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
        let (idle, _, _) = queue_lane_line(cols, "ops::gpu", Some(0), 0, 0);
        assert_eq!(
            idle,
            "🧵 ops::gpu                      0             0      0"
        );
        assert_eq!(
            queue_cell(&idle, cols, QueueColumn::Capacity).trim_end(),
            "",
            "a bar-less lane nobody waits on paints an exactly blank field"
        );
        // The distinction the card is about: the two bar-less lines differ in exactly the
        // `Parallelism` cell — same picture beside it — so neither is inferred from the other.
        assert_ne!(unknown, zero);
        assert_eq!(
            unknown.replace('?', "0"),
            zero,
            "the two bar-less lanes differ in more than their width cell"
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
            capacity: QUEUE_CAPACITY_MIN,
        };
        let run = |glyph: char, n: usize| -> String { std::iter::repeat_n(glyph, n).collect() };
        let fence = QUEUE_FENCE.to_string();
        let lead = QUEUE_FENCE_LEAD.to_string();
        let none = String::new();
        // A wide-CJK lane name rides every case, so the offsets are checked past a multi-byte,
        // double-width prefix — the exact input a byte-counted `find` gets wrong.
        for lane in ["ops::gpu", "監視サービス"] {
            for (parallelism, held, waiting, want_held, want_free, want_fence, want_pips) in [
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
                // An unknown width holding two: it resolves to a capacity of `0`, so the bar is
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
                // The two bar-less lanes **with** waiters — a paused width and an unknown one,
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
                let (line, _, capacity) = queue_lane_line(cols, lane, parallelism, held, waiting);
                let at = format!("{lane} ({parallelism:?}, held {held}, waiting {waiting})");
                // Every range lands on a char boundary and inside the line, pips or none — the
                // promise a `get` on an absent run makes.
                for (what, range) in [
                    ("held", &capacity.held),
                    ("free", &capacity.free),
                    ("fence", &capacity.fence),
                    ("waiting", &capacity.waiting),
                ] {
                    assert!(
                        line.get(range.clone()).is_some(),
                        "{at}: the {what} range {range:?} does not address {line:?}"
                    );
                }
                assert_eq!(
                    &line[capacity.held.clone()],
                    run(QUEUE_CELL_HELD, want_held),
                    "{at}: the held run: {line:?}"
                );
                assert_eq!(
                    &line[capacity.free.clone()],
                    want_free,
                    "{at}: the free run: {line:?}"
                );
                assert_eq!(
                    &line[capacity.fence.clone()],
                    want_fence,
                    "{at}: the fence: {line:?}"
                );
                assert_eq!(
                    &line[capacity.waiting.clone()],
                    want_pips,
                    "{at}: the waiting run: {line:?}"
                );
                // The runs are ascending and contiguous — the shell's partition builder requires
                // ascending and disjoint, and degrades the whole cell to one flat, colourless
                // span when it does not get it.
                assert!(
                    capacity.held.end == capacity.free.start
                        && capacity.free.end == capacity.fence.start
                        && capacity.fence.end == capacity.waiting.start,
                    "{at}: the runs are out of order: {capacity:?}"
                );
                // …and every one of them is inside the `Capacity` **field**, so hueing them can
                // never reach the lane name or a number beside it.
                let field = queue_cell(&line, cols, QueueColumn::Capacity);
                let start = line.len() - line.trim_start().len();
                assert!(
                    capacity.held.start >= start,
                    "{at}: a run reached left of the field"
                );
                assert!(
                    line[capacity.held.start..capacity.waiting.end]
                        .trim_end()
                        .len()
                        <= field.trim_end().len(),
                    "{at}: a run outgrew the field {field:?}"
                );
            }
        }
        // A bar-less lane **nobody waits on** collapses all four runs onto the field's own
        // offset, which is exactly where a lane that *does* draw a bar starts — the empty
        // ranges are in the right place, not at 0.
        let (drawn, _, bar) = queue_lane_line(cols, "ops::gpu", Some(3), 2, 1);
        for parallelism in [None, Some(0)] {
            let (line, _, capacity) = queue_lane_line(cols, "ops::gpu", parallelism, 0, 0);
            let at = bar.held.start;
            assert_eq!(
                (
                    capacity.held.clone(),
                    capacity.free.clone(),
                    capacity.fence.clone(),
                    capacity.waiting.clone()
                ),
                (at..at, at..at, at..at, at..at),
                "{parallelism:?}: a bar-less lane's runs left the field's offset: {line:?} vs {drawn:?}"
            );
        }
        // …and with waiters only its two **bar** runs do: the door opens the field at that
        // same offset and the pips stand behind it.
        for parallelism in [None, Some(0)] {
            let (line, _, capacity) = queue_lane_line(cols, "ops::gpu", parallelism, 0, 5);
            let at = bar.held.start;
            assert_eq!(
                (capacity.held.clone(), capacity.free.clone()),
                (at..at, at..at),
                "{parallelism:?}: a bar-less lane drew a bar run: {line:?}"
            );
            assert_eq!(
                capacity.fence.start, at,
                "{parallelism:?}: the door did not open the field: {line:?}"
            );
            assert!(
                !capacity.fence.is_empty() && !capacity.waiting.is_empty(),
                "{parallelism:?}: the door or the pips went missing: {line:?}"
            );
        }
    }

    #[test]
    fn a_lane_name_past_the_cap_elides_and_its_numbers_do_not() {
        // The `Queue` column is the only one the fold can squeeze, so a name too long for
        // it loses its tail to `…` through the shared width helper — and the four cells after
        // it are byte-identical to the same lane's at a width that holds the whole name. Driven
        // on a **wide-CJK** name too, where a char count would smear every column after it.
        //
        // Both pairs carry the **same** `Capacity` width: the comparison is about the name column,
        // and letting the sink differ between them would quietly make it one about the sink.
        for lane in [
            "ops::an-extremely-long-lane-name-indeed-yes",
            "ops::監視サービス夜間",
        ] {
            let roomy = QueueCols {
                name: 60,
                capacity: QUEUE_CAPACITY_MIN,
            };
            let squeezed = QueueCols {
                name: QUEUE_NAME_COL_MIN,
                capacity: QUEUE_CAPACITY_MIN,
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
                QueueColumn::Capacity,
                QueueColumn::Parallelism,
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
    }

    #[test]
    fn a_wide_lane_name_pads_by_display_width_not_char_count() {
        // The section pads by display width, so a CJK lane name — two cells per char — leaves
        // its neighbours' columns exactly where an ASCII name does. A `{:w$}` pad would count
        // chars and smear every column after the name.
        let cols = QueueCols {
            name: 3 + UnicodeWidthStr::width("監視サービス"),
            capacity: QUEUE_CAPACITY_MIN,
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
                capacity: QUEUE_CAPACITY_MIN
            }
        );
        let v = view(&m, m.started);
        assert_eq!(
            queue_header(&v),
            "Queue    Capacity           Parallelism   Held   Waiting"
        );
        let lines: Vec<String> = queue_cells(&v).into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            [
                "🧵 op…   ▮▮▯ ╎ ∙            3             2      1",
                "🧵 op…   ▯                  1             0      0",
                "🧵 wi…   ▯▯▯▯▯ +7           12            0      0",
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
                    && QUEUE_CAPACITY_MIN - QUEUE_FENCE_LEAD_W >= QUEUE_WAIT_CELLS,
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
    fn the_lane_lead_measures_the_same_cells_as_a_row_icon_lead() {
        // *Icon, one space, name* is the one shape every identity cell on this surface
        // spends, and the `Queues` section is the last block of the same list — so its lead and
        // the leads of the rows above it must measure the **same** number of cells, asserted
        // here rather than left to two constants agreeing by luck. Why each icon measures 2
        // (and `STOPPED_ICON`'s VS16) is `every_status_glyph_measures_two_cells`' business;
        // this test's own job is binding the lane lead to that family, and both of them to
        // `QUEUE_LANE_PREFIX_W`, which is what stops them drifting apart again.
        //
        // The lead is read off a **composed** lane line, not respelled from the same
        // `format!` production uses.
        let cols = QueueCols {
            name: 40,
            capacity: QUEUE_CAPACITY_MIN,
        };
        let (line, name_range, _) = queue_lane_line(cols, "ops::gpu", Some(3), 2, 1);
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
    fn a_lane_row_puts_exactly_one_space_between_its_lead_and_its_name() {
        // Over the lane names that actually break things — a bare word, a `::`-qualified name,
        // a CJK-wide one whose cells outrun its chars, and one long enough that
        // `truncate_width` elides it into the narrow column.
        for lane in [
            "bulk",
            "ops::gpu",
            "週次::レポート",
            "ops::gpu::render::preview::thumbnails",
        ] {
            for name in [12, 40] {
                let cols = QueueCols {
                    name,
                    capacity: QUEUE_CAPACITY_MIN,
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
    }

    #[test]
    fn the_lane_row_shows_the_width_the_daemon_holds_and_a_broadcast_moves_it() {
        // The number on the row is the daemon's live one, and a
        // `QueueParallelism` broadcast moves it — the row is derived from the member cards the
        // fold re-stamps, so nothing here is optimistic.
        let mut m = stamped_queue_board();
        let parallelism = |m: &DashboardModel| {
            view(m, m.started)
                .rows
                .iter()
                .find_map(|row| match (&row.kind, row.name.as_str()) {
                    (RowKind::Queue { parallelism, .. }, "ops::gpu") => Some(*parallelism),
                    _ => None,
                })
        };
        assert_eq!(parallelism(&m), Some(Some(3)));
        m.apply(
            ServiceEvent::QueueParallelism {
                queue: "ops::gpu".to_string(),
                parallelism: 7,
            },
            m.started,
        );
        assert_eq!(parallelism(&m), Some(Some(7)));
        assert_eq!(
            queue_cells(&view(&m, m.started))[0].1,
            "🧵 ops::gpu   ▮▮▯▯▯▯▯ ╎ ∙        7             2      1",
            "the bar grew with the width"
        );
    }

    #[test]
    fn widening_one_lane_moves_no_cell_on_another() {
        // The card's fix at the **section** level, over the adversarial fixture: a
        // `QueueParallelism` broadcast takes the widest lane from 3 to 8, and every cell of the
        // other two lanes is byte-identical afterwards. Under the old fold over the section's
        // widest bar, that broadcast moved every other lane's prose five columns right.
        let mut m = stamped_queue_board();
        let before = queue_cells(&view(&m, m.started));
        assert_eq!(before.len(), 3, "the fixture's three lanes");
        m.apply(
            ServiceEvent::QueueParallelism {
                queue: "ops::gpu".to_string(),
                parallelism: 8,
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
                service: "shipping::io-sync".to_string(),
                queue: "ops::io".to_string(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "ops::gpu-thumb".to_string(),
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
                QueueColumn::Parallelism,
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
    fn the_sections_separator_row_is_empty_in_every_field() {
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
    }

    #[test]
    fn the_queues_header_row_names_the_five_columns() {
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
    fn queue_footer_offers_the_two_lane_verbs_and_nothing_that_is_inert_there() {
        // A lane row's footer advertises exactly what works there — the two
        // lane verbs, then movement/view, then the globals. No operator key (`s`/`x`/`t`/`r`),
        // no inspect key (`o`/`i`/`Enter`), and no lane name: the selection bar says which row
        // it describes.
        let mut m = queue_board();
        // Onto `ops::gpu`, the lane whose name a footer naming its selection could not hide
        // inside a label (unlike `wide`, which lives inside the word `widen`).
        m.apply_intent(crate::model::UiIntent::SelectLast);
        m.apply_intent(crate::model::UiIntent::SelectUp);
        m.apply_intent(crate::model::UiIntent::SelectUp);
        assert_eq!(m.selected_queue().map(|(l, _)| l), Some("ops::gpu"));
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
            "start", "stop", "run now", "restart", "output", "info", "peek", "Queues", "ops::",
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
    }

    #[test]
    fn a_draining_daemon_still_advertises_both_lane_verbs_on_a_lane_row() {
        // A quit serves a lane
        // width — a lane whose services' band has not been reached still runs work — so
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

    #[test]
    fn no_queue_footer_glyph_survives_a_total_rebind() {
        // The keymap-sourcing guard, extended to the new arm: rendered against a keymap where
        // every action is rebound to a unique pool char, no default glyph may survive in the
        // lane footer — a hardcoded `h` or `l` would show up here.
        let keymap = total_rebind();
        let mut m = queue_board();
        m.apply_intent(crate::model::UiIntent::SelectLast);
        let v = list_view(&m, m.started, Keys::from(&keymap));
        assert!(
            v.rows[m.selected_index()].name == "wide",
            "the fixture selects a lane row"
        );
        assert_no_literal_key_survives(&v.footer);
    }

    #[test]
    fn a_rebound_lane_key_moves_the_footer_cell_and_an_unbound_one_drops_it() {
        // The `queues` scope is a real keymap scope, so a rebind moves the
        // glyph the footer teaches, and an unbound verb renders no cell at all (a footer never
        // advertises an unpressable key).
        let mut m = queue_board();
        m.apply_intent(crate::model::UiIntent::SelectLast);
        let moved = keymap_of("keys { queues { narrow [ \",\" ]; widen [ \".\" ] } }");
        let cells = list_view(&m, m.started, Keys::from(&moved)).footer_cells();
        assert!(
            cells.iter().any(|(c, _)| c == ", narrow") && cells.iter().any(|(c, _)| c == ". widen"),
            "the moved glyphs reach the footer: {cells:?}"
        );
        let unbound = keymap_of("keys { queues { narrow [ ] } }");
        let cells = list_view(&m, m.started, Keys::from(&unbound)).footer_cells();
        assert!(
            !cells.iter().any(|(c, _)| c.ends_with("narrow")),
            "an unbound verb has no cell: {cells:?}"
        );
        assert!(
            cells.iter().any(|(c, _)| c == "l widen"),
            "…and its twin is untouched: {cells:?}"
        );
    }
}
