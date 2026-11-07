//! The pure dashboard layout: a [`DashboardModel`] and the current instant in, a neutral
//! [`ListView`] out, which the shell maps to `ratatui` widgets.

use std::ops::Range;
use std::time::{Duration, Instant};

use crate::keys::{act, Keys};
use crate::legend::{Hint, HELP_LABEL};
use crate::model::{
    Badge, CardModel, DashboardModel, Filter, HostLoad, RunState, VisibleRow, PACKAGE_SEP,
    PEEK_EMPTY,
};
use crate::palette::Palette;
use crate::tracetree::NodeStatus;
use crate::treeview::{Connector, Guide};

/// One column of the list body: the one vocabulary the shell projects into a header label,
/// a width, a body cell and the flex arithmetic, so the table and the budget cannot lay out
/// different sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Column {
    /// The service name and its reconcile sigil: content-fit below the shell's stretch floor,
    /// and the flex sink that takes all leftover width above it.
    Service,
    State,
    Trigger,
    /// The age since the service last emitted output or a trace event (`1m 30s`), blank if
    /// never active. A running run's elapsed rides the `▶ Busy` badge instead. A group header
    /// rolls up to its most recent member.
    Liveness,
    /// A parked service's next-run countdown, blank otherwise: the complement of the
    /// `▶ Busy {elapsed}` badge, so a row shows one or the other.
    Next,
}

/// The list columns in render order.
pub(crate) const COLUMN_ORDER: [Column; 5] = [
    Column::Service,
    Column::State,
    Column::Trigger,
    Column::Liveness,
    Column::Next,
];

/// The connector prefixing a non-last visible group member's name.
pub(crate) const TREE_CONNECTOR_MID: &str = "├─ ";

/// The connector prefixing the last visible group member's name.
pub(crate) const TREE_CONNECTOR_LAST: &str = "└─ ";

/// The chevron marking a collapsed tree row, shared by the list and the run tree. A squared
/// plus rather than a triangle, which would collide with the `▶` running glyph.
pub(crate) const TREE_CHEVRON_COLLAPSED: &str = "⊞";

/// The chevron marking an expanded tree row.
pub(crate) const TREE_CHEVRON_EXPANDED: &str = "⊟";

/// The blank a top-level list row spends before its icon in the grouped tree: as wide as a
/// group header's chevron lead-in, so every top-of-hierarchy icon shares one column. The
/// flat overview draws no group headers, so it spends none ([`top_level_lead`]).
pub(crate) const TREE_TOP_LEVEL_INDENT: &str = "  ";

/// The lead a top-level row spends before its icon: nothing when flat, else
/// [`TREE_TOP_LEVEL_INDENT`]. The row and its peek both read it, and it keys on the view,
/// never the content, so they cannot disagree.
pub(crate) fn top_level_lead(model: &DashboardModel) -> &'static str {
    if model.is_flat() {
        ""
    } else {
        TREE_TOP_LEVEL_INDENT
    }
}

/// A guide column whose ancestor still has a sibling below it, for the tests.
#[cfg(test)]
pub(crate) const TREE_GUIDE_BAR: &str = "│  ";

/// The continuation glyph a guide column draws before padding to its width.
pub(crate) const TREE_GUIDE_BAR_GLYPH: char = '│';

/// A guide column whose ancestor was the last of its siblings, for the tests.
#[cfg(test)]
pub(crate) const TREE_GUIDE_BLANK: &str = "   ";

/// The display width of the run tree's fixed guide column.
pub(crate) const TREE_GUIDE_W: usize = 3;

/// The peek's per-level indent: two spaces and no box-drawing, since the peek's ancestor
/// chain is linear and its width is better spent on the label.
pub(crate) const PEEK_INDENT_W: usize = 2;

/// The bar prefixing a run-tree body row: `▏ `, distinct from the gutter's `│` guides.
pub(crate) const TREE_BODY_BAR: &str = "▏ ";

/// Which edge a column's header and body cells flush to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Right,
}

impl Column {
    /// The header label for this column, Title Case.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::State => "State",
            Self::Service => "Service",
            Self::Trigger => "Trigger",
            Self::Liveness => "Last Activity",
            Self::Next => "Next Run",
        }
    }

    /// The edge this column flushes to: a duration column flushes right so its magnitudes
    /// stack, text reads left. No `_` arm, so a new column has to choose.
    pub(crate) fn align(self) -> Align {
        match self {
            Self::Liveness | Self::Next => Align::Right,
            Self::Service | Self::State | Self::Trigger => Align::Left,
        }
    }
}

/// One rendered service row: the per-cell strings, plus the kind the shell styles from. The
/// default is a blank [`RowKind::Spacer`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    /// The service cell: connector, icon and name; under a group header the name is the leaf.
    pub service: String,
    /// The fully qualified name, or a group header's package: what selection, dispatch and
    /// every `name ==` match read, so none has to strip the composed cell back apart. Empty
    /// for a peek.
    pub name: String,
    /// The byte range of the displayed name inside [`service`](Self::service), computed from
    /// the composed prefix's length rather than by searching the cell, so it always lands on a
    /// char boundary and never mistakes text in a user icon for the name.
    pub name_range: Range<usize>,
    /// The trigger·cadence label.
    pub trigger: String,
    /// The `Last Activity` cell: the age since the last output, or empty.
    pub liveness: String,
    /// Whether the [`liveness`](Self::liveness) age is older than [`ACTIVITY_FRESH_WINDOW`], so
    /// the shell dims it; minted with the age in [`liveness_cell`], and never set on a blank.
    pub liveness_stale: bool,
    /// The `Next` cell: a parked service's countdown, or empty.
    pub next: String,
    /// Whether the [`next`](Self::next) countdown is further than [`NEXT_SOON_WINDOW`] out, so
    /// the shell dims it; minted with the text in [`next_cell`], and never set on a blank.
    pub next_far: bool,
    /// What kind of row this is, with its per-kind styling data.
    pub kind: RowKind,
}

/// Which kind of row a [`Row`] is, with the data the shell styles from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RowKind {
    /// A service row. Its orphan (🪦) or stale (🕸️) marker is already composed into the cell.
    Service {
        /// The badge this row carries.
        badge: Badge,
        /// Whether the service was removed from the config but is still running.
        orphan: bool,
        /// Whether the service's definition drifted across a reload but is still running on
        /// the old recipe.
        stale: bool,
        /// The state's elapsed, appended to the badge: a `Busy` run's age, or the dwell in
        /// `Starting`/`Stopping`; `None` for every other badge.
        elapsed: Option<String>,
        /// The state the default icon shows, or `None` for a custom icon, which takes no hue.
        mark: Option<Mark>,
        /// The icon's byte range in [`Row::service`], composed with the row, so the shell hues
        /// the mark without searching for a glyph a connector or a name could also spell.
        icon: Range<usize>,
    },
    /// A group header row. A crash is the one state a group surfaces, so it survives a
    /// collapse.
    Group {
        /// Whether the group is collapsed.
        collapsed: bool,
        /// Whether any member is crashed, the only aggregate a group's `State` cell shows.
        crashed: bool,
    },
    /// A non-selectable activity-peek row: one dim, indented line of recent activity beneath
    /// an expanded service.
    Peek {
        /// The peek node's status, or `None` for the `empty` placeholder, drawn italic with
        /// no rail.
        status: Option<NodeStatus>,
    },
    /// The non-selectable blank row separating the service tree from the `Queues` section.
    #[default]
    Spacer,
    /// The non-selectable `Queues` section header row, composed into the service cell.
    QueuesHeader,
    /// A queue lane row, its whole composed line in the service cell. A table cell would clip
    /// it, so the shell overpaints it across the list's full width, like the peek.
    Queue {
        /// The lane's live capacity, which `h`/`l` compute their target from.
        capacity: u32,
        /// How many runs hold the lane, the `Held` count.
        held: usize,
        /// How many runs wait outside the lane's door, the `Waiting` count.
        waiting: usize,
        /// Where the `Usage` field's runs sit in the line, so the shell hues them without
        /// scanning for glyphs a lane name could also spell.
        usage: UsageRanges,
    },
}

/// The byte ranges a lane's line hues: its lead, the four runs its `Usage` field paints, and
/// its two counts. Composed by construction, since a lane name could spell `▮` or `╎` itself.
/// The ranges are ascending and disjoint; the four runs are contiguous, and an absent run is
/// an empty range at the field's offset, so a `get` never panics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRanges {
    /// The lane's lead glyph, before its name.
    pub lead: Range<usize>,
    /// The `▮` run: the runs holding the lane.
    pub held: Range<usize>,
    /// The `▯` run, overflow mark included: the lane's free capacity.
    pub free: Range<usize>,
    /// The lane's door, drawn only when somebody waits outside it, so two marks in one row
    /// never read as one.
    pub fence: Range<usize>,
    /// The `∙` run, overflow mark included: the runs waiting outside the door.
    pub waiting: Range<usize>,
    /// The `Held` count.
    pub held_count: Range<usize>,
    /// The `Waiting` count.
    pub waiting_count: Range<usize>,
}

/// The data behind the `afkd top` title bar: identity and health on the left, telemetry on
/// the right. Data rather than a string, so [`plan_header`] can measure, shed whole
/// segments on a narrow pane, and land the right cluster on the edge.
#[derive(Debug, Clone, PartialEq)]
pub struct HeaderView {
    /// The daemon's version.
    pub version: String,
    /// The client's own version, only when it differs from [`version`](Self::version).
    pub top_version: Option<String>,
    /// The state dot: `●` running, or [`Badge::Stopping`]'s own glyph while quitting.
    pub dot: char,
    /// The state's own elapsed, glued to the word (`● Running 9h 7m`, `■ Quitting 3s`), each
    /// from its own anchor so the word and the number agree.
    pub elapsed: String,
    /// The run-state word (see [`dot`](Self::dot)).
    pub state_word: &'static str,
    /// The alive/total health, or the drain count while quitting.
    pub status: HeaderStatus,
    /// Session tokens, magnitude-formatted (`15.8M`).
    pub tokens: String,
    /// Session cost in dollars; [`plan_header`] formats it `"${:.2}"`.
    pub cost: f64,
    /// The endpoint to name (`Some(ip:port)`), or `None` for the hidden default socket.
    pub target: Option<String>,
    /// Whether the tally spells `· 0 down` at zero, as the 24-bit night look does, where the
    /// faint zero says nothing is down. Below 24-bit `M down` is drawn only when nonzero.
    pub zero_down: bool,
}

/// The left cluster's health slot: a tally while running, the drain count while quitting.
/// `M down` renders only when nonzero, unless [`HeaderView::zero_down`] asks for it, so a
/// healthy run reads a calm `13 up`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderStatus {
    /// Running: `<alive> up [· <M down>]`, collapsing to `<alive>/<total> up`.
    Counts {
        /// Live services: the `<N> up` count.
        alive: usize,
        /// All configured services.
        total: usize,
    },
    /// Quitting: an optional ` (<n> busy)` riding the `Quitting <elapsed>` label.
    Draining(usize),
}

/// The resolved title-bar layout the shell paints span for span. Every field is a drawn
/// string, so the widths [`plan_header`] measured are the widths drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderPlan {
    /// `afkd <version> · `, always present.
    pub prefix: String,
    /// The byte range of the prefix's `·`.
    pub prefix_sep: Range<usize>,
    /// `top <client> · ` on skew, painted dim.
    pub skew: Option<String>,
    /// The state dot glyph (accent-tinted).
    pub dot: char,
    /// ` <state> <elapsed> · <N up> [· <M down>]`, accent-tinted end to end while quitting.
    pub left_rest: String,
    /// The byte ranges of the `·` separators in [`left_rest`](Self::left_rest).
    pub left_seps: Vec<Range<usize>>,
    /// The byte range of the `<N> up` run, or the collapsed `<N>/<M> up`, in
    /// [`left_rest`](Self::left_rest); empty while quitting.
    pub up: Range<usize>,
    /// The byte range of the `<M> down` run in [`left_rest`](Self::left_rest), and whether M
    /// is above 0; `None` when it is not drawn.
    pub down: Option<(Range<usize>, bool)>,
    /// The spaces between the two clusters; below [`HEADER_MIN_GAP`] they collide and shed.
    pub pad: usize,
    /// `<tok> tok · $<cost> [· <target>]` after shedding.
    pub right: String,
    /// The byte ranges of the `·` separators in [`right`](Self::right).
    pub right_seps: Vec<Range<usize>>,
    /// The byte range of the `$<cost>` run in [`right`](Self::right), `None` once shed.
    pub cost: Option<Range<usize>>,
}

/// The separator between header segments, its `·` one byte range a night header hues.
const HEADER_SEP: &str = " · ";

/// A header cluster as it is built: the drawn text and the byte ranges of its `·`
/// separators, recorded as each one is pushed rather than searched for, since a version or
/// an endpoint could spell one.
#[derive(Debug, Default)]
struct HeaderRun {
    /// The drawn text.
    text: String,
    /// The byte ranges of the `·` separators in [`text`](Self::text).
    seps: Vec<Range<usize>>,
}

impl HeaderRun {
    /// Appends ` · `, recording its `·`.
    fn sep(&mut self) {
        let dot = self.text.len() + 1;
        self.text.push_str(HEADER_SEP);
        self.seps.push(dot..dot + '·'.len_utf8());
    }

    /// Appends `part` and returns its byte range.
    fn push(&mut self, part: &str) -> Range<usize> {
        let at = self.text.len();
        self.text.push_str(part);
        at..self.text.len()
    }
}

/// The left cluster after the accent dot, with the runs a night header hues.
#[derive(Debug, Default)]
struct HeaderLeft {
    /// The text and its separators.
    run: HeaderRun,
    /// The `up` run, empty while quitting.
    up: Range<usize>,
    /// The `down` run and whether its count is above 0.
    down: Option<(Range<usize>, bool)>,
}

/// The right telemetry cluster, with the cost run a night header hues.
#[derive(Debug, Default)]
struct HeaderRight {
    /// The text and its separators.
    run: HeaderRun,
    /// The cost run, `None` once shed.
    cost: Option<Range<usize>>,
}

/// The minimum gap between the two header clusters.
pub(crate) const HEADER_MIN_GAP: usize = 1;

/// Plans the title bar at `width`, shedding whole telemetry segments (tok, target, cost, then
/// the `· M down` collapse) until both clusters fit; past the ladder the irreducible
/// identity core clips at the edge. The pad lands the right cluster on the pane edge.
pub(crate) fn plan_header(h: &HeaderView, width: usize) -> HeaderPlan {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    let mut prefix = HeaderRun::default();
    prefix.push(&format!("afkd {}", h.version));
    prefix.sep();
    let skew = h.top_version.as_ref().map(|c| format!("top {c} · "));
    // Only the status tail collapses, so the left is re-measured inside the loop.
    let fixed_left = UnicodeWidthStr::width(prefix.text.as_str())
        + skew.as_deref().map_or(0, UnicodeWidthStr::width)
        + UnicodeWidthChar::width(h.dot).unwrap_or(0);

    for level in 0..=4 {
        let left = header_left_rest(h, level >= 4);
        let right = header_right(h, level);
        let left_w = fixed_left + UnicodeWidthStr::width(left.run.text.as_str());
        let right_w = UnicodeWidthStr::width(right.run.text.as_str());
        if level == 4 || left_w + HEADER_MIN_GAP + right_w <= width {
            let pad = width.saturating_sub(left_w + right_w);
            let prefix_sep = prefix.seps[0].clone();
            return HeaderPlan {
                prefix: prefix.text,
                prefix_sep,
                skew,
                dot: h.dot,
                left_rest: left.run.text,
                left_seps: left.run.seps,
                up: left.up,
                down: left.down,
                pad,
                right: right.run.text,
                right_seps: right.run.seps,
                cost: right.cost,
            };
        }
    }
    unreachable!("the shed loop returns at level 4")
}

/// The left cluster after the accent dot: ` <state> <elapsed> · <health>`. `collapsed`
/// folds a tally into `<alive>/<total> up`, the last shed step.
fn header_left_rest(h: &HeaderView, collapsed: bool) -> HeaderLeft {
    let mut left = HeaderLeft::default();
    let run = &mut left.run;
    match h.status {
        // The drain count rides the `Quitting <elapsed>` label, suppressed at zero.
        HeaderStatus::Draining(n) => {
            run.push(&format!(" {} {}", h.state_word, h.elapsed));
            if n > 0 {
                run.push(&format!(" ({n} busy)"));
            }
            // An empty `up` at the end, so a range read never panics.
            left.up = run.text.len()..run.text.len();
        }
        HeaderStatus::Counts { alive, total } => {
            run.push(&format!(" {} {}", h.state_word, h.elapsed));
            run.sep();
            if collapsed {
                left.up = run.push(&format!("{alive}/{total} up"));
            } else {
                left.up = run.push(&format!("{alive} up"));
                let down = total - alive;
                if down > 0 || h.zero_down {
                    run.sep();
                    left.down = Some((run.push(&format!("{down} down")), down > 0));
                }
            }
        }
    }
    left
}

/// The right telemetry cluster at shed `level`: `<tok> tok · $<cost> · <target>`, dropping
/// `tok` at 1, the target at 2 and the cost at 3; level 4 collapses the left instead.
fn header_right(h: &HeaderView, level: usize) -> HeaderRight {
    let mut right = HeaderRight::default();
    let mut segs: Vec<(String, bool)> = Vec::new();
    if level < 1 {
        segs.push((format!("{} tok", h.tokens), false));
    }
    if level < 3 {
        segs.push((format!("${:.2}", h.cost), true));
    }
    if level < 2 {
        if let Some(addr) = &h.target {
            segs.push((addr.clone(), false));
        }
    }
    for (i, (seg, cost)) in segs.iter().enumerate() {
        if i > 0 {
            right.run.sep();
        }
        let range = right.run.push(seg);
        if *cost {
            right.cost = Some(range);
        }
    }
    right
}

/// One drawn run of the host-load strip: `lit` paints at normal weight, the rest dim. Below
/// 24-bit that weight is all the strip draws, so it reads identically under `NO_COLOR`; at
/// 24-bit the shell hues each run by its `part`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSpan {
    /// The drawn text, the string the width was measured over.
    pub text: String,
    /// Whether this run is lit: each lane's newest cell and its value, nothing else.
    pub lit: bool,
    /// What the run is on the strip.
    pub part: LoadPart,
}

/// What a run of the host-load strip is, which the night look hues it by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadPart {
    /// A segment label, `CPU `, `Mem ` or `Net ↓`, or the ` ↑` that leads the up lane.
    Label,
    /// The house ` · ` between two segments.
    Sep,
    /// A reading's number.
    Value,
    /// A trend lane's cells, its blank head included.
    Bars(LoadLane),
    /// A rounded chip end: [`CHIP_LEFT_CAP`] or [`CHIP_RIGHT_CAP`].
    RoundCap,
    /// A square chip end: one blank cell on the chip.
    SquareCap,
}

/// The reading a trend lane draws, which picks its hue at 24-bit. Both net lanes are `Net`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadLane {
    /// The cpu share.
    Cpu,
    /// The memory share.
    Mem,
    /// A network rate, down or up.
    Net,
}

/// The chip each trend lane sits on: none below 24-bit, where weight alone carries the strip;
/// round caps on a terminal that draws them ([`crate::palette::draws_round_caps`]); square
/// ends of the same width everywhere else, so the planned widths depend on the depth alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadChips {
    /// No chip: the bars alone.
    Bare,
    /// [`CHIP_LEFT_CAP`] and [`CHIP_RIGHT_CAP`] around each lane.
    Round,
    /// A blank cell on the chip at each end of each lane.
    Square,
}

impl LoadChips {
    /// The two runs that open and close a lane's chip, or `None` for [`LoadChips::Bare`].
    fn caps(self) -> Option<[LoadSpan; 2]> {
        let cap = |part: LoadPart, text: &str| LoadSpan {
            text: text.to_owned(),
            lit: false,
            part,
        };
        match self {
            Self::Bare => None,
            Self::Round => Some([
                cap(LoadPart::RoundCap, CHIP_LEFT_CAP),
                cap(LoadPart::RoundCap, CHIP_RIGHT_CAP),
            ]),
            Self::Square => Some([
                cap(LoadPart::SquareCap, CHIP_SQUARE_CAP),
                cap(LoadPart::SquareCap, CHIP_SQUARE_CAP),
            ]),
        }
    }

    /// The cells one lane's caps take, measured over the runs [`caps`](Self::caps) draws.
    fn cap_cells(self) -> usize {
        use unicode_width::UnicodeWidthStr;
        self.caps().map_or(0, |caps| {
            caps.iter()
                .map(|cap| UnicodeWidthStr::width(cap.text.as_str()))
                .sum()
        })
    }
}

/// The host-load strip under the title bar, already sized and shed to fit by
/// [`plan_load_strip`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadStrip {
    /// The drawn runs in paint order; their text concatenated is the whole line.
    pub spans: Vec<LoadSpan>,
}

/// How old a host-load reading may be before the strip blanks: three heartbeats, so two lost
/// frames still render but a daemon that stopped sending leaves no frozen number looking live.
pub(crate) const STRIP_MAX_AGE: Duration = Duration::from_secs(3);

/// The strip's segment labels, Title Case like every field label. Each is the whole drawn
/// run, trailing space and `Net`'s `↓` included, so every width measure agrees on one string.
pub(crate) const LOAD_CPU_LABEL: &str = "CPU ";
pub(crate) const LOAD_MEM_LABEL: &str = "Mem ";
pub(crate) const LOAD_NET_LABEL: &str = "Net ↓";

/// The rounded ends of a lane's chip, the Powerline extra glyphs: a left half-circle and a
/// right one, each drawn in the chip colour on the ground. Both are Private Use, so East
/// Asian Ambiguous, and one cell wide.
pub(crate) const CHIP_LEFT_CAP: &str = "\u{E0B6}";
pub(crate) const CHIP_RIGHT_CAP: &str = "\u{E0B4}";

/// A square chip end: one blank cell the shell paints in the chip colour.
const CHIP_SQUARE_CAP: &str = " ";

/// The eighths ladder all four lanes draw on. A zero reading draws `▁`, never a blank, so a
/// blank cell means only one thing: no history yet.
const TREND_LADDER: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The narrowest a trend lane may be. Below four of these the whole trend group sheds at
/// once: a row where cpu has history and net does not is worse than none.
const TREND_MIN_CELLS: usize = 6;

/// The deepest history any lane draws, and the depth of the model's ring: a deeper lane is
/// one no reading could fill.
pub(crate) const TREND_MAX_CELLS: usize = 256;

/// The floor of the net lanes' autoscale: a noise floor, not a guess at the link speed, so
/// keepalives cannot paint a saturated lane.
const NET_SCALE_MIN: u64 = 16 * 1024;

/// The ladder index of a `0..=100` reading, on the absolute scale cpu and mem share: a box
/// at 28% memory all day must look flat. Clamped, since the reading is a peer's `u8`.
fn pct_level(pct: u8) -> usize {
    ((pct as usize * 7 + 50) / 100).min(TREND_LADDER.len() - 1)
}

/// The scale both net lanes index against: the next power of two at or above the largest
/// rate in the drawn window, floored at [`NET_SCALE_MIN`]. One scale for both directions, so
/// their asymmetry shows; rounding to a doubling holds the lane still as peaks scroll off.
fn net_scale(window: &[HostLoad], cells: usize) -> u64 {
    let peak = trend_tail(window, cells)
        .iter()
        .map(|load| load.rx_bps.max(load.tx_bps))
        .max()
        .unwrap_or(0);
    // A peak past `2^63` has no next power of two; saturate.
    peak.checked_next_power_of_two()
        .unwrap_or(u64::MAX)
        .max(NET_SCALE_MIN)
}

/// The ladder index of a rate against [`net_scale`]. Through `u128`: the rate is a peer's,
/// and `v * 14` overflows a `u64`.
fn rate_level(v: u64, scale: u64) -> usize {
    let scale = u128::from(scale.max(1));
    // Half up.
    ((u128::from(v) * 14) / scale)
        .div_ceil(2)
        .min((TREND_LADDER.len() - 1) as u128) as usize
}

/// The newest `cells` readings of `window`, oldest first.
fn trend_tail(window: &[HostLoad], cells: usize) -> &[HostLoad] {
    &window[window.len().saturating_sub(cells)..]
}

/// One lane, `cells` wide, between its `chips` caps: the newest `cells` levels, newest cell
/// lit and hard against its number, left-padded with blanks when the history is shorter.
/// The one renderer behind all four lanes. Never an empty span, since the spans are what the
/// width measures.
fn trend_spans(levels: &[usize], cells: usize, lane: LoadLane, chips: LoadChips) -> Vec<LoadSpan> {
    let glyph = |level: &usize| TREND_LADDER[(*level).min(TREND_LADDER.len() - 1)];
    let bars = LoadPart::Bars(lane);
    let drawn = &levels[levels.len().saturating_sub(cells)..];
    let [left, right] = chips.caps().map_or([None, None], |caps| caps.map(Some));
    let mut spans: Vec<LoadSpan> = left.into_iter().collect();
    if drawn.len() < cells {
        spans.push(dim_span(bars, " ".repeat(cells - drawn.len())));
    }
    if let Some((newest, older)) = drawn.split_last() {
        if !older.is_empty() {
            spans.push(dim_span(bars, older.iter().map(glyph).collect::<String>()));
        }
        spans.push(lit_span(bars, glyph(newest).to_string()));
    }
    spans.extend(right);
    spans
}

/// A dim run of `part`.
fn dim_span(part: LoadPart, text: impl Into<String>) -> LoadSpan {
    LoadSpan {
        text: text.into(),
        lit: false,
        part,
    }
}

/// A run of `part` painted at normal weight — a lane's newest cell, or a value.
fn lit_span(part: LoadPart, text: impl Into<String>) -> LoadSpan {
    LoadSpan {
        text: text.into(),
        lit: true,
        part,
    }
}

/// The memory share, `0..=100`, for the trend lane; a zero total reads the floor rather than
/// dividing by zero.
fn mem_pct(load: &HostLoad) -> u8 {
    if load.mem_total == 0 {
        return 0;
    }
    let share = (200 * u128::from(load.mem_used) / u128::from(load.mem_total)).div_ceil(2);
    share.min(100) as u8
}

/// Plans the load strip at `width` over `window`, oldest first; the last reading's numbers
/// print. The four lanes, each on its `chips`, take whatever width the text and the caps
/// leave; below four of [`TREND_MIN_CELLS`] the trends shed as one group, then net, then mem,
/// or `None` when even `CPU  38%` does not fit. Each rung is chosen by measuring the spans
/// the shell draws.
pub(crate) fn plan_load_strip(
    window: &[HostLoad],
    width: usize,
    chips: LoadChips,
) -> Option<LoadStrip> {
    use unicode_width::UnicodeWidthStr;

    let load = window.last()?;
    for rung in 0..=3 {
        let spans = match rung {
            0 => match trend_row(window, load, width, chips) {
                Some(spans) => spans,
                // No room for four lanes at their floor.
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

/// The readings the lanes may draw, oldest first: the retained history as of `now`, cut at
/// the first gap wider than [`STRIP_MAX_AGE`]. Filtering on `now` makes the lane advance on
/// the render clock rather than on every repaint. Gaps are cut, never bridged: a lane that
/// drew a slope across a suspend would invent seconds nobody sampled. With nothing at or
/// before `now`, the newest reading alone.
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

/// The chips the strip's lanes sit on, from the depth and the caps the shell stamped: only
/// the night look draws them, so the 16-colour and `NO_COLOR` strips keep the bars alone.
fn load_chips(model: &DashboardModel) -> LoadChips {
    match (model.depth().night(), model.round_caps()) {
        (false, _) => LoadChips::Bare,
        (true, true) => LoadChips::Round,
        (true, false) => LoadChips::Square,
    }
}

/// The trend rung: four lanes on their `chips` beside their numbers, or `None` when `width`
/// cannot hold four of [`TREND_MIN_CELLS`]. The budget is `width` minus the measured text and
/// caps, split so the net lanes are equal and no lane narrows as the terminal widens; an odd
/// cell falls off the right, undrawn.
fn trend_row(
    window: &[HostLoad],
    load: &HostLoad,
    width: usize,
    chips: LoadChips,
) -> Option<Vec<LoadSpan>> {
    use unicode_width::UnicodeWidthStr;

    // Each value is padded to four cells so a rate crossing an octave does not shift the row
    // and re-slice every lane. A minimum, never a truncation: an absurd value overruns it and
    // the planner sheds a rung. Memory shows used over total; the lane carries the ratio.
    let cpu_value = format!(" {:>3}%", load.cpu_pct);
    let mem_value = format!(
        " {:>4}/{}",
        format_bytes(load.mem_used),
        format_bytes(load.mem_total)
    );
    let rx_value = format!(" {:>4}/s", format_bytes(load.rx_bps));
    let tx_value = format!(" {:>4}/s", format_bytes(load.tx_bps));
    // The two net lanes are one segment under one [`LOAD_NET_LABEL`].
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
    .sum::<usize>()
        + 4 * chips.cap_cells();

    let budget = width.checked_sub(text)?;
    if budget < 4 * TREND_MIN_CELLS {
        return None;
    }
    let (share, odd) = (budget / 4, budget % 4);
    let net = share.min(TREND_MAX_CELLS);
    let cpu = (share + usize::from(odd >= 1)).min(TREND_MAX_CELLS);
    let mem = (share + usize::from(odd >= 2)).min(TREND_MAX_CELLS);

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
    spans.push(dim_span(LoadPart::Label, LOAD_CPU_LABEL));
    spans.extend(trend_spans(
        &level(cpu, |load| pct_level(load.cpu_pct)),
        cpu,
        LoadLane::Cpu,
        chips,
    ));
    spans.push(lit_span(LoadPart::Value, cpu_value));
    spans.push(dim_span(LoadPart::Sep, " · "));
    spans.push(dim_span(LoadPart::Label, LOAD_MEM_LABEL));
    spans.extend(trend_spans(
        &level(mem, |load| pct_level(mem_pct(load))),
        mem,
        LoadLane::Mem,
        chips,
    ));
    spans.push(lit_span(LoadPart::Value, mem_value));
    spans.push(dim_span(LoadPart::Sep, " · "));
    spans.push(dim_span(LoadPart::Label, LOAD_NET_LABEL));
    spans.extend(trend_spans(
        &rates(net, |load| load.rx_bps),
        net,
        LoadLane::Net,
        chips,
    ));
    spans.push(lit_span(LoadPart::Value, rx_value));
    spans.push(dim_span(LoadPart::Label, " ↑"));
    spans.extend(trend_spans(
        &rates(net, |load| load.tx_bps),
        net,
        LoadLane::Net,
        chips,
    ));
    spans.push(lit_span(LoadPart::Value, tx_value));
    Some(spans)
}

/// A shed rung (`1..=3`): no trend lanes; rung 2 drops `net` and rung 3 `mem` too. With no
/// lane to light, the values are lit and the labels dim.
fn shed_row(load: &HostLoad, rung: usize) -> Vec<LoadSpan> {
    // `cpu`'s value keeps its four-cell pad but loses the lanes' leading space.
    let mut segments: Vec<Vec<LoadSpan>> = vec![vec![
        dim_span(LoadPart::Label, LOAD_CPU_LABEL),
        lit_span(LoadPart::Value, format!("{:>3}%", load.cpu_pct)),
    ]];
    if rung < 3 {
        segments.push(vec![
            dim_span(LoadPart::Label, LOAD_MEM_LABEL),
            lit_span(
                LoadPart::Value,
                format!(
                    "{}/{}",
                    format_bytes(load.mem_used),
                    format_bytes(load.mem_total)
                ),
            ),
        ]);
    }
    if rung < 2 {
        segments.push(vec![
            dim_span(LoadPart::Label, LOAD_NET_LABEL),
            lit_span(LoadPart::Value, format!("{}/s", format_bytes(load.rx_bps))),
            dim_span(LoadPart::Label, " ↑"),
            lit_span(LoadPart::Value, format!("{}/s", format_bytes(load.tx_bps))),
        ]);
    }
    let mut spans: Vec<LoadSpan> = Vec::new();
    for segment in segments {
        if !spans.is_empty() {
            spans.push(dim_span(LoadPart::Sep, " · "));
        }
        spans.extend(segment);
    }
    spans
}

/// The whole neutral list view: the header, the rows and the footer.
#[derive(Debug, Clone, PartialEq)]
pub struct ListView {
    /// The typed header, which [`plan_header`] turns into the title row.
    pub header: HeaderView,
    /// The daemon host's load strip, or `None` when there is nothing honest to draw: no
    /// sample, a stale one, a disconnected board or too narrow a pane. The band reserves the
    /// row either way, so the board never jumps when the first sample lands.
    pub load: Option<LoadStrip>,
    /// One row per visible service and the group headers they nest under, in config order.
    pub rows: Vec<Row>,
    /// The widest `Service` cell over the fully expanded tree, filter applied but not the
    /// busy lens, so neither a collapse nor a `b` can reflow the column.
    pub service_content_width: u16,
    /// The selected index over `rows`, clamped; `None` only when `rows` is empty.
    pub selected: Option<usize>,
    /// The selection-aware footer, or the filter prompt while filtering.
    pub footer: Vec<Hint>,
}

/// Lays the dashboard out into a neutral [`ListView`] at `now`.
pub fn list_view(model: &DashboardModel, now: Instant, keys: Keys<'_>) -> ListView {
    // Derived from the model rather than trusted from the caller: a footer built against a
    // quitting model must never advertise a key the drain would refuse.
    let keys = keys.quitting(model.is_quitting());
    // Counted over every row, not the filtered ones, to match `total`. A multi-copy family
    // is one service here.
    let total = model.row_cards().count();
    let alive = model.row_cards().filter(|c| c.badge.is_alive()).count();
    // One match decides the dot, the word and the elapsed, each from the state's own anchor,
    // so they cannot disagree: a precomputed uptime once read `Quitting 12h 7m` for a drain
    // seconds old. The quit dot is `Badge::Stopping`'s own glyph, so a drain looks alike in
    // the header and the list.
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
        // Only when the client's build differs from the daemon's.
        top_version: (model.version != model.client_version).then(|| model.client_version.clone()),
        dot,
        state_word,
        elapsed,
        status,
        // Always present, so a session with no agent runs reads `0 tok · $0.00`.
        tokens: format_tokens(model.total_tokens()),
        cost: model.total_cost(),
        target: model.target.clone(),
        zero_down: model.depth().night(),
    };

    // One `VisibleRow → Row` mapping, used for both the displayed rows and the `Service`
    // column measurement, so what is measured is exactly what renders. The `Queues`
    // section's column widths are derived once here, for the header and every lane row.
    let queue_cols = queue_cols(
        model.list_content_width(),
        model
            .queue_lanes()
            .iter()
            .map(|lane| unicode_width::UnicodeWidthStr::width(lane.lane))
            .max()
            .unwrap_or(0),
        if model.depth().night() {
            QUEUE_LANE_GLYPH_NIGHT
        } else {
            QUEUE_LANE_GLYPH
        },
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
                // Re-derived from the model by path: `VisibleRow::Group` carries only the
                // member count.
                let rollup = model.group_rollup(name);
                // Through the run tree's shared `connector_prefix`: one box-drawing
                // implementation.
                let prefix = crate::treeview::connector_prefix(guides, tree_connector(depth, last));
                let liveness = liveness_cell(
                    rollup.oldest_in_flight_since,
                    rollup.latest_activity,
                    rollup.any_leaf_open,
                    now,
                );
                // `⊟ 📦 selfdev`, the header spelling the package its members drop.
                let (label, name_range) = group_row_label(collapsed, name);
                Row {
                    name_range: prefix.len() + name_range.start..prefix.len() + name_range.end,
                    service: format!("{prefix}{label}"),
                    // The package: the row's identity, what every operator key dispatches off.
                    name: name.to_owned(),
                    // The most recent member's last-output age. A header carries no badge, so
                    // the in-flight instant only gates the blank.
                    liveness: liveness.text,
                    liveness_stale: liveness.stale,
                    kind: RowKind::Group {
                        collapsed,
                        crashed: rollup.any_crashed,
                    },
                    // No trigger, and no `Next`: a min-of-members countdown belongs to no
                    // member.
                    ..Row::default()
                }
            }
            VisibleRow::Service { card, depth, last } => {
                // A root row has no connector, only [`top_level_lead`], which in the grouped
                // tree puts its icon in the group-icon column.
                let connector = if depth == 0 {
                    top_level_lead(model).to_owned()
                } else {
                    crate::treeview::connector_prefix(guides, tree_connector(depth, last))
                };
                // A member's header spells its package out, so the row shows only the leaf.
                let style = if depth == 0 {
                    NameStyle::Qualified
                } else {
                    NameStyle::Leaf
                };
                service_row(model, card, &connector, style, now)
            }
            // `tree_guides` already folded `depth`/`last` into `guides`.
            VisibleRow::Peek {
                line, icon_width, ..
            } => {
                // A real peek line spans the full list content width like the run tree, rail
                // right-flushed; a table cell would clip it, so the shell overpaints it. The
                // `None` placeholder is a plain dim-italic `empty` within the `Service` column.
                use unicode_width::UnicodeWidthStr;
                // The base gutter, then the per-level indent through the shared
                // `connector_prefix`.
                let base = peek_gutter(top_level_lead(model), guides, icon_width);
                let gutter = match line {
                    Some(pl) => format!(
                        "{base}{}",
                        crate::treeview::connector_prefix(&pl.guides, pl.connector)
                    ),
                    None => base,
                };
                let status = line.map(|pl| pl.rail.status);
                let service = if let Some(pl) = line {
                    // With no frame clock yet, `peek_row_line` anchors on the node's own `at`.
                    crate::treeview::peek_row_line(
                        pl,
                        model.civil_now(),
                        model.list_content_width(),
                        &gutter,
                    )
                } else {
                    let avail = model
                        .list_content_width()
                        .saturating_sub(UnicodeWidthStr::width(gutter.as_str()));
                    format!(
                        "{gutter}{}",
                        crate::treeview::truncate_width(PEEK_EMPTY, avail)
                    )
                };
                Row {
                    service,
                    kind: RowKind::Peek { status },
                    // A peek names no service and carries no liveness or countdown.
                    ..Row::default()
                }
            }
            // One blank row above the `Queues` header, so it does not butt the last service.
            VisibleRow::Spacer => Row::default(),
            // The section's own column labels, from column 0; not selectable.
            VisibleRow::QueuesHeader => Row {
                service: queue_header_line(queue_cols),
                kind: RowKind::QueuesHeader,
                ..Row::default()
            },
            // One composed line over the section's own columns, overpainted full width.
            VisibleRow::Queue {
                lane,
                capacity,
                held,
                waiting,
            } => {
                // No `top_level_lead`: laid from column 0, so the section is byte-identical
                // in flat and grouped view.
                let (service, name_range, usage) =
                    queue_lane_line(queue_cols, lane, capacity, held, waiting);
                Row {
                    name_range,
                    service,
                    // The lane's canonical name, never the elided spelling.
                    name: lane.to_owned(),
                    kind: RowKind::Queue {
                        capacity,
                        held,
                        waiting,
                        usage,
                    },
                    ..Row::default()
                }
            }
        }
    };

    // Both the displayed and the measured set go through this, so a row is measured with the
    // indent it renders with.
    let render = |rows: Vec<VisibleRow<'_>>| -> Vec<Row> {
        let guides = tree_guides(&rows);
        rows.into_iter()
            .zip(&guides)
            .map(|(row, g)| to_row(g, row))
            .collect()
    };

    let rows: Vec<Row> = render(model.visible_rows());

    // Measured over the fully expanded tree, so a collapse never reflows the column.
    let service_content_width = render(model.expanded_rows())
        .iter()
        .map(crate::shell::service_cell_content_width)
        .max()
        .unwrap_or(0);
    // The bar tracks the cursor in every state, quitting included: a drain still navigates
    // and can run as long as a wedged service holds it, so losing the cursor loses the
    // operator's place.
    let selected = (!rows.is_empty()).then(|| model.selected_index());
    let footer = footer(model, &rows, selected, now, keys);

    // Resolved here, where `now` and the pane width both are. `now` is the held render
    // clock, so a mid-second repaint redraws the same strip. Freshness reads the newest
    // visible reading, so the numbers and the lane agree; it blanks, never freezes, once that
    // reading is three heartbeats old, and behind the disconnected overlay, where the render
    // clock is pinned and age alone would stop growing.
    let window = load_window(model, now);
    let load = window
        .last()
        .copied()
        .filter(|_| !model.is_disconnected())
        .filter(|(_, at)| now.saturating_duration_since(*at) <= STRIP_MAX_AGE)
        .and_then(|_| {
            let readings: Vec<HostLoad> = window.iter().map(|(load, _)| *load).collect();
            plan_load_strip(&readings, model.list_content_width(), load_chips(model))
        });

    ListView {
        header,
        load,
        rows,
        service_content_width,
        selected,
        footer,
    }
}

/// How [`service_row`] spells the name in the composed cell; [`Row::name`] is qualified
/// either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameStyle {
    /// Just the leaf, under a group header that already spells the package.
    Leaf,
    /// The whole `package.leaf`, for a row with no header above it.
    Qualified,
}

/// The name [`service_row`] renders for `card` under `style`: the leaf strips exactly the
/// group and [`PACKAGE_SEP`], so a pool copy's `.N` stays (`develop.0`). Anything else falls
/// back to the full name rather than guessing at a segment.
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

/// Renders one service's [`Row`], shared by the list and the run view's pinned header, so the
/// header cannot drift from the row it mirrors (see `crate::parity`). The two differ only by
/// `connector` and `name_style`; everything else derives from the card and `now`.
pub(crate) fn service_row(
    model: &DashboardModel,
    card: &CardModel,
    connector: &str,
    name_style: NameStyle,
    now: Instant,
) -> Row {
    // The real badge, during a drain too: the model already holds the truthful drain state.
    let badge = card.badge;
    let next = next_cell(card, now);
    // The elapsed rides five badges, each off its own clock: a `Busy` run's age from
    // `in_flight_since`, and the dwell in `Starting`/`Stopping`/`Queued`/`Checking` from
    // `state_entered_at`. So a lane wait's minutes belong to `Queued`, and
    // `Busy <elapsed>` keeps meaning "has been running for".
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
    // Suppressed while quitting, when the rows show drain progress instead.
    let orphan = !model.is_quitting() && card.orphan;
    let stale = !model.is_quitting() && card.stale;
    // The marker sits between the icon's space and the name, so the icon keeps its column;
    // an unmarked row emits nothing there.
    let icon = card_icon(card, model.depth());
    let prefix = format!("{connector}{icon} {}", reconcile_marker(orphan, stale));
    // A family follows its name with its live copy count (`develop ×3`).
    let name = displayed_name(card, name_style);
    let copies = card
        .family
        .as_ref()
        .map(|f| format!("{}{}", crate::family::COPIES_MARK, f.copies))
        .unwrap_or_default();
    let service = format!("{prefix}{name}{copies}");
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
            elapsed,
            mark: card_mark(card),
            icon: connector.len()..connector.len() + icon.len(),
        },
    }
}

/// The `Last Activity` cell: the bare age since the last output, against `now`. The run's
/// own elapsed rides the `▶ Busy` badge. In flight with an open command leaf it reads `now`
/// and stays fresh: a long buffered `run_cmd` emits nothing for minutes, yet it is not dead
/// air. A first run before any output, or a never-active row, is blank. Shared by service
/// rows and group headers, so they cannot drift.
pub(crate) fn liveness_cell(
    in_flight_since: Option<Instant>,
    last_activity_at: Option<Instant>,
    leaf_open: bool,
    now: Instant,
) -> LivenessCell {
    // Computed once, so the text and the freshness bit read the same instant.
    let elapsed = last_activity_at.map(|a| now.saturating_duration_since(a));
    // A sub-second age reads `now`; thresholded on the raw duration, not the string.
    let age_text = |e: Duration| {
        if e < Duration::from_secs(1) {
            "now".to_owned()
        } else {
            format_elapsed(e)
        }
    };
    // A command is executing right now.
    let leaf_now = in_flight_since.is_some() && leaf_open && last_activity_at.is_some();
    let text = match (in_flight_since, elapsed) {
        (Some(_), Some(e)) if !leaf_open => age_text(e),
        // A command is executing: not dead air, and not nothing.
        (Some(_), Some(_)) => "now".to_owned(),
        (None, Some(e)) => age_text(e),
        // A first run before its first in-run output, or no activity at all: nothing to age
        // from.
        (_, None) => String::new(),
    };
    // Stale only when the cell shows an age past the window; `now` is always fresh.
    let stale = !leaf_now && !text.is_empty() && elapsed.is_some_and(|e| e > ACTIVITY_FRESH_WINDOW);
    LivenessCell { text, stale }
}

/// The `Last Activity` cell: its text and the stale bit, minted together so they cannot
/// diverge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LivenessCell {
    /// The bare age, or empty.
    pub text: String,
    /// Whether the age is stale (see [`Row::liveness_stale`]).
    pub stale: bool,
}

/// How recent a last output must be for its `Last Activity` cell to keep full weight; older
/// ones dim.
pub(crate) const ACTIVITY_FRESH_WINDOW: Duration = Duration::from_mins(5);

/// How soon a parked service's next run must be for its `Next` cell to keep full weight;
/// farther ones dim, through the same recede style.
pub(crate) const NEXT_SOON_WINDOW: Duration = Duration::from_mins(10);

/// The `Next` cell: the two-unit countdown to an `Idle` card's `next_run_at`, blank in every
/// other case, plus whether it is further than [`NEXT_SOON_WINDOW`] out.
fn next_cell(card: &CardModel, now: Instant) -> NextCell {
    match card.next_run_at {
        Some(deadline) if card.badge == Badge::Idle => {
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

/// The `Next` cell: its text and the far bit, minted together so they cannot diverge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NextCell {
    /// The two-unit countdown, or empty.
    pub text: String,
    /// Whether the run is far off (see [`Row::next_far`]); always `false` for a blank cell.
    pub far: bool,
}

/// The default service icon when a card carries none. An older daemon's blank wire value
/// and a bare seed both funnel through here.
pub(crate) const DEFAULT_ICON: &str = "🔹";

/// The default icon's warning twin, while a card has failed a run since it armed or is
/// crashed. Redundant with the badge on purpose: the icon strip is the glanceable echo. A
/// custom icon is left alone.
pub(crate) const WARN_ICON: &str = "🔸";

/// The default icon's executing twin, while a clean service runs code: the diamond grows,
/// so the strip answers "is anything running?" at a glance.
pub(crate) const EXEC_ICON: &str = "🔷";

/// The executing and failed twin: size carries activity and hue carries health, so the four
/// diamonds form a 2×2.
pub(crate) const EXEC_WARN_ICON: &str = "🔶";

/// The default icon's switched-off twin, while a card is stopped: a square among diamonds
/// says off by shape, so it survives `NO_COLOR`, and with less ink so the row recedes. The
/// small square measures 2 cells, like the diamonds, only through its VS16 emoji
/// presentation; a terminal ignoring VS16 paints one cell of the two reserved. Spelled as
/// escapes, since a lone VS16 in source is invisible.
pub(crate) const STOPPED_ICON: &str = "\u{25AA}\u{FE0F}";

/// The orphan marker, the tombstone: the service was removed from config but still runs. An
/// unmarked row reserves no column for it, so a marked row stands out. It must share
/// [`STALE_MARKER`]'s width class.
pub(crate) const ORPHAN_MARKER: &str = "🪦";

/// The stale marker, the cobweb: the definition drifted across a reload and the old recipe
/// still runs, waiting for an `r`. Placed like [`ORPHAN_MARKER`], beside the diamond.
pub(crate) const STALE_MARKER: &str = "🕸️";

/// The reconcile marker for a service row, or nothing; orphan wins the tie.
pub(crate) fn reconcile_marker(orphan: bool, stale: bool) -> &'static str {
    if orphan {
        ORPHAN_MARKER
    } else if stale {
        STALE_MARKER
    } else {
        ""
    }
}

/// The state a default icon shows: two cues, trouble (a failed run since the arm, or a crash)
/// and executing, plus a switched-off card. Below 24-bit each is an emoji whose own colour
/// carries the trouble; the 24-bit night look draws a one-cell text mark the shell hues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Parked, clean and armed.
    Parked,
    /// Executing and clean.
    Executing,
    /// Parked and troubled: failed since the arm, or crashed.
    Troubled,
    /// Executing and failed since the arm.
    ExecutingTroubled,
    /// Switched off, and clean.
    Stopped,
}

impl Mark {
    /// The mark's emoji, drawn below 24-bit: size carries activity and hue carries health.
    pub(crate) fn emoji(self) -> &'static str {
        match self {
            Self::Parked => DEFAULT_ICON,
            Self::Executing => EXEC_ICON,
            Self::Troubled => WARN_ICON,
            Self::ExecutingTroubled => EXEC_WARN_ICON,
            Self::Stopped => STOPPED_ICON,
        }
    }

    /// The mark's one-cell text glyph, drawn at 24-bit: a filled diamond while executing, an
    /// outline one while parked, a small outline square while stopped. The trouble is the
    /// hue the shell gives it, so the shape alone carries activity.
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Parked | Self::Troubled => "◇",
            Self::Executing | Self::ExecutingTroubled => "◆",
            Self::Stopped => "▫",
        }
    }
}

/// The state a card's default icon shows, or `None` for a custom icon, which is drawn
/// verbatim. Trouble outranks stopped and executing outranks both, so a receding glyph never
/// swallows an alarm or a live drain. An empty icon from an older daemon counts as the
/// default.
pub(crate) fn card_mark(card: &CardModel) -> Option<Mark> {
    if !card.icon.is_empty() && card.icon != DEFAULT_ICON {
        return None;
    }
    // A crash leaves `faulted_since_arm` untouched but is as much a fault; both clear on the
    // next arm.
    let trouble = card.faulted_since_arm || card.badge == Badge::Crashed;
    Some(match (trouble, card.is_executing()) {
        // A guard on the clean and parked cell, so neither precedence rule depends on arm
        // order.
        (false, false) if card.badge == Badge::Stopped => Mark::Stopped,
        (false, false) => Mark::Parked,
        (true, false) => Mark::Troubled,
        (false, true) => Mark::Executing,
        (true, true) => Mark::ExecutingTroubled,
    })
}

/// A card's icon at `depth`: a custom icon verbatim, else its [`Mark`], as text at 24-bit and
/// as an emoji below.
pub(crate) fn card_icon(card: &CardModel, depth: Palette) -> &str {
    match card_mark(card) {
        Some(mark) if depth.night() => mark.text(),
        Some(mark) => mark.emoji(),
        None => &card.icon,
    }
}

/// The icon for a group header: 📜 for a name ending in `.conf`, else 📦.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a group named for its config file carries the name as written, `.conf` and all"
)]
pub(crate) fn group_icon(name: &str) -> &'static str {
    if name.ends_with(".conf") {
        "📜"
    } else {
        "📦"
    }
}

/// A group row's label, `⊟ 📦 selfdev`, and the byte range of the name inside it. No count
/// rides the name: the rows beneath already show it. The chevron is a squared plus or minus,
/// since a collapsed `▸` would share a silhouette with the `▶` running glyph.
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

/// The glyph leading a queue lane row below 24-bit: a spool of thread, unlike the 📦 and 🔹
/// above it. Two cells and no VS16, then one space. Nothing red-bearing like 🚦: red means
/// broken, and a standing red on every healthy lane would be an alarm that never clears.
pub(crate) const QUEUE_LANE_GLYPH: char = '\u{1F9F5}';

/// The glyph leading a queue lane row at 24-bit: a one-cell `≡`, a lane among the text marks
/// above it. East Asian Ambiguous, like the marks, so a CJK-wide terminal draws it two cells
/// wide.
pub(crate) const QUEUE_LANE_GLYPH_NIGHT: char = '≡';

/// A held cell in a lane's bar: one run holding the lane.
pub(crate) const QUEUE_CELL_HELD: char = '\u{25AE}';

/// A free cell in a lane's bar, one cell like its filled twin so a bar never reflows.
pub(crate) const QUEUE_CELL_FREE: char = '\u{25AF}';

/// A waiting run's pip behind the bar: a round dot a size class smaller, so a waiter never
/// reads as one more bar cell. `•` and `●` are East Asian Ambiguous, which a CJK-wide
/// terminal draws two cells wide.
pub(crate) const QUEUE_PIP_WAITING: char = '\u{2219}';

/// The pips the field's floor pays for; past these a floor-width lane's dots overflow into
/// [`queue_overflow_mark`], and the `Waiting` count stays exact.
const QUEUE_WAIT_MAX: usize = 4;

/// The pip field's floor, the bar may never take it: `waiting` moves every frame, and a bar
/// fitted to what the pips leave would redraw under the operator's eyes.
const QUEUE_WAIT_CELLS: usize = QUEUE_WAIT_MAX + 1;

/// The door between a lane's bar and the runs outside it, drawn only when there are pips,
/// so two overflow marks in one row never read as one run.
pub(crate) const QUEUE_FENCE: &str = " ╎ ";

/// [`QUEUE_FENCE`]'s display width.
const QUEUE_FENCE_W: usize = 3;

/// The door for a bar-less lane, which opens its field with it: no leading space, so the
/// field stays flush left.
pub(crate) const QUEUE_FENCE_LEAD: &str = "╎ ";

/// [`QUEUE_FENCE_LEAD`]'s display width.
const QUEUE_FENCE_LEAD_W: usize = 2;

/// The bar cells the field's floor pays for, not a bound on what is drawn.
const QUEUE_BAR_MAX: usize = 8;

/// The "and `N` more" mark ending a run that did not fit, its leading space included. ASCII,
/// so its `len()` is its cell width.
fn queue_overflow_mark(hidden: usize) -> String {
    format!(" +{hidden}")
}

/// Draws `n` things into `budget` cells: all when they fit, else as many as fit beside a
/// [`queue_overflow_mark`]. Scans down rather than solving, since the mark's digit count
/// moves with the split. A budget too small for one glyph beside its mark draws nothing.
fn queue_run(n: usize, budget: usize) -> (usize, Option<usize>) {
    if n <= budget {
        return (n, None);
    }
    (1..=budget)
        .rev()
        .find(|&k| k + queue_overflow_mark(n - k).len() <= budget)
        .map_or((0, None), |k| (k, Some(n - k)))
}

/// How many bar cells a lane of `capacity` holding `held` draws into `budget`, and how many
/// were left over: one per holder or unit of capacity, the wider. A narrowing never evicts a
/// live guard, so a draining lane can hold more than it is wide. No bar only when there is
/// neither capacity nor a holder.
pub(crate) fn queue_bar_cells(capacity: u32, held: usize, budget: usize) -> (usize, Option<usize>) {
    let places = usize::try_from(capacity).unwrap_or(usize::MAX);
    queue_run(places.max(held), budget)
}

/// One column of the `Queues` section's own table. The section does not ride the list's
/// grid: a lane is not a service, and a long lane name must not widen every service row.
/// Laid from column 0, every column flushes left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueColumn {
    /// The lane's identity, fit to the section's own lane names.
    Queue,
    /// The usage picture, the section's slack sink, floored at [`QUEUE_USAGE_MIN`].
    Usage,
    /// The lane's capacity.
    Capacity,
    /// How many runs hold the lane right now.
    Held,
    /// How many runs wait outside the lane's door.
    Waiting,
}

/// The section's columns, left to right.
pub(crate) const QUEUE_COLUMN_ORDER: [QueueColumn; 5] = [
    QueueColumn::Queue,
    QueueColumn::Usage,
    QueueColumn::Capacity,
    QueueColumn::Held,
    QueueColumn::Waiting,
];

/// Where `col` sits in [`QUEUE_COLUMN_ORDER`], folded out of the order so a new column cannot
/// shift a hue onto a number.
const fn queue_col_index(col: QueueColumn) -> usize {
    let mut i = 0;
    while i < QUEUE_COLUMN_ORDER.len() && QUEUE_COLUMN_ORDER[i] as usize != col as usize {
        i += 1;
    }
    assert!(
        i < QUEUE_COLUMN_ORDER.len(),
        "the section's order holds every column"
    );
    i
}

/// Where the `Usage` field sits in [`QUEUE_COLUMN_ORDER`].
const QUEUE_USAGE_COL: usize = queue_col_index(QueueColumn::Usage);

/// Where the `Held` count sits in [`QUEUE_COLUMN_ORDER`].
const QUEUE_HELD_COL: usize = queue_col_index(QueueColumn::Held);

/// Where the `Waiting` count sits in [`QUEUE_COLUMN_ORDER`].
const QUEUE_WAITING_COL: usize = queue_col_index(QueueColumn::Waiting);

impl QueueColumn {
    /// The column's Title Case header label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Queue => "Queue",
            Self::Usage => "Usage",
            Self::Capacity => "Capacity",
            Self::Held => "Held",
            Self::Waiting => "Waiting",
        }
    }

    /// The column's width at the section's elastic widths. No `_` arm, so a new column must
    /// choose one.
    fn width(self, cols: QueueCols) -> usize {
        use unicode_width::UnicodeWidthStr;
        match self {
            Self::Queue => cols.name,
            Self::Usage => cols.usage,
            // Their labels are wider than the counts beneath them, so the label is the width.
            Self::Capacity | Self::Held | Self::Waiting => UnicodeWidthStr::width(self.label()),
        }
    }
}

/// The floor for the `Queue` column: the label plus one cell. Below the section's floor it
/// overruns its pane rather than giving up a number cell.
pub(crate) const QUEUE_NAME_COL_MIN: usize = 6;

/// The display width of a lane's prefix, `lead` and one space; its byte length is not this,
/// so the range is composed.
pub(crate) fn queue_prefix_w(lead: char) -> usize {
    unicode_width::UnicodeWidthChar::width(lead).unwrap_or(0) + 1
}

/// The `Usage` floor: eight bar cells, the door and the pip floor, so nothing right of it
/// moves as runs queue and are admitted.
const QUEUE_USAGE_MIN: usize = QUEUE_BAR_MAX + QUEUE_FENCE_W + QUEUE_WAIT_CELLS;

/// The section's two elastic column widths as one pair, with the glyph the name column leads
/// each lane with, so the header and its lanes cannot be resolved against two different
/// ladders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueCols {
    /// The content fit over the section's own lane names.
    pub(crate) name: usize,
    /// Every cell the other four columns and their gutters leave.
    pub(crate) usage: usize,
    /// The glyph before each lane's name: [`QUEUE_LANE_GLYPH`], or [`QUEUE_LANE_GLYPH_NIGHT`]
    /// at 24-bit.
    pub(crate) lead: char,
}

/// What the section costs past its name column with `Usage` at its floor. Folded from a
/// literal pair, never [`queue_cols`]'s, which derives from this.
pub(crate) fn queue_floor_cols() -> usize {
    let floor = QueueCols {
        name: 0,
        usage: QUEUE_USAGE_MIN,
        lead: QUEUE_LANE_GLYPH,
    };
    let cells: usize = QUEUE_COLUMN_ORDER.iter().map(|c| c.width(floor)).sum();
    cells + crate::shell::COLUMN_SPACING as usize * (QUEUE_COLUMN_ORDER.len() - 1)
}

/// The section's elastic widths at `content_w`, over a widest lane name of `widest_lane`
/// behind `lead`: `Queue` fits the names, capped by the floor, and `Usage` sinks the rest, so
/// the section reaches the right edge. It reads only its own lanes and no view state, so no
/// service name moves it and it is identical across `v`.
pub(crate) fn queue_cols(content_w: usize, widest_lane: usize, lead: char) -> QueueCols {
    let cap = content_w.saturating_sub(queue_floor_cols());
    let name =
        (queue_prefix_w(lead) + widest_lane).clamp(QUEUE_NAME_COL_MIN, cap.max(QUEUE_NAME_COL_MIN));
    let rest = queue_floor_cols() - QUEUE_USAGE_MIN;
    let usage = content_w.saturating_sub(name + rest).max(QUEUE_USAGE_MIN);
    QueueCols { name, usage, lead }
}

/// Lays `cells` over the section's columns, padded by display width and right-trimmed, with
/// each column's byte start. The header and every lane go through here, so they share their
/// origins. Starts are taken before the trim, which is sound because `Waiting` always paints.
fn queue_compose(
    cols: QueueCols,
    cells: &[String; QUEUE_COLUMN_ORDER.len()],
) -> (String, [usize; QUEUE_COLUMN_ORDER.len()]) {
    use unicode_width::UnicodeWidthStr;
    let mut line = String::new();
    let mut starts = [0usize; QUEUE_COLUMN_ORDER.len()];
    for (i, (col, cell)) in QUEUE_COLUMN_ORDER.iter().zip(cells).enumerate() {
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
    (line.trim_end().to_owned(), starts)
}

/// The section's header line: the five column labels in their columns.
pub(crate) fn queue_header_line(cols: QueueCols) -> String {
    queue_compose(cols, &QUEUE_COLUMN_ORDER.map(|c| c.label().to_owned())).0
}

/// One lane line, the byte range of its name, and its [`UsageRanges`], all composed from the
/// lengths this builds. The name elides to its column, so the numbers never do. The bar draws
/// one held cell per holder, so a lane draining a narrow grows past its capacity rather than
/// contradict `Held`; the pips behind the door picture the runs waiting outside, which is
/// what tells two full lanes apart. Each run is fitted to the field through [`queue_run`],
/// and the bar's budget is reserved without reading `waiting`, so a run queueing never
/// redraws it. A lane with no bar still draws its waiters behind a leading door.
pub(crate) fn queue_lane_line(
    cols: QueueCols,
    lane: &str,
    capacity: u32,
    held: usize,
    waiting: usize,
) -> (String, Range<usize>, UsageRanges) {
    let prefix = format!("{} ", cols.lead);
    let name =
        crate::treeview::truncate_width(lane, cols.name.saturating_sub(queue_prefix_w(cols.lead)));
    let name_range = prefix.len()..prefix.len() + name.len();
    // Reserved, not fitted to what the pips leave, so a run queueing cannot move a bar cell.
    let bar_budget = cols.usage.saturating_sub(QUEUE_FENCE_W + QUEUE_WAIT_CELLS);
    let (cells, bar_hidden) = queue_bar_cells(capacity, held, bar_budget);
    let filled = held.min(cells);
    // Every bar glyph and the mark is one cell, so `cells == 0` makes the field all pad.
    let mut bar: String = std::iter::repeat_n(QUEUE_CELL_HELD, filled)
        .chain(std::iter::repeat_n(QUEUE_CELL_FREE, cells - filled))
        .collect();
    let mut bar_w = cells;
    if let Some(n) = bar_hidden {
        let mark = queue_overflow_mark(n);
        bar_w += mark.len();
        bar.push_str(&mark);
    }
    // A bar-less lane's pips take the field less its door; otherwise what the bar and the
    // fence left.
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
    let number = capacity.to_string();
    let (held_text, waiting_text) = (held.to_string(), waiting.to_string());
    let (held_count_len, waiting_count_len) = (held_text.len(), waiting_text.len());
    // The ranges below are arithmetic on these lengths, never a search for a glyph.
    let (bar_len, pips_len) = (bar.len(), pips.len());
    // No pips, no door: a bar-less lane nobody waits on is exactly blank, and a barred one
    // carries no trailing space into the right-trim.
    let usage = if pips.is_empty() {
        bar
    } else {
        format!("{bar}{door}{pips}")
    };
    let usage_len = usage.len();
    let (text, starts) = queue_compose(
        cols,
        &[
            format!("{prefix}{name}"),
            usage,
            number,
            held_text,
            waiting_text,
        ],
    );
    // `waiting` is written from the field's end, so it lands right whatever the bar did.
    let start = starts[QUEUE_USAGE_COL];
    let held_end = start + filled * QUEUE_CELL_HELD.len_utf8();
    let fence_start = start + bar_len;
    let fence_len = if pips_len == 0 { 0 } else { door.len() };
    let (held_at, waiting_at) = (starts[QUEUE_HELD_COL], starts[QUEUE_WAITING_COL]);
    let ranges = UsageRanges {
        lead: 0..cols.lead.len_utf8(),
        held: start..held_end,
        free: held_end..fence_start,
        fence: fence_start..fence_start + fence_len,
        waiting: start + usage_len - pips_len..start + usage_len,
        held_count: held_at..held_at + held_count_len,
        waiting_count: waiting_at..waiting_at + waiting_count_len,
    };
    (text, name_range, ranges)
}

/// The connector a row at `depth` draws: none at the root, else `└─` or `├─`. Shared by
/// headers and members, so both hang off the same elbow.
fn tree_connector(depth: usize, last: bool) -> Connector {
    match (depth, last) {
        (0, _) => Connector::None,
        (_, true) => Connector::Last,
        (_, false) => Connector::Mid,
    }
}

/// The ancestor guide columns of every row, index-aligned: one per strict ancestor below the
/// root, as in the run tree, and a peek also gets its parent service's. Reconstructed from
/// each row's `(depth, last)` because `VisibleRow` is `Copy`; exact for a pre-order sequence.
fn tree_guides(rows: &[VisibleRow<'_>]) -> Vec<Vec<Guide>> {
    // The `last` flag of the open ancestor at each depth; one that was not last draws `│`.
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
            // A peek reads the stack but never pushes to it.
            VisibleRow::Peek { .. } => columns(&last_at),
            // The `Queues` section sits below the whole tree and hangs off no node.
            VisibleRow::Spacer | VisibleRow::QueuesHeader | VisibleRow::Queue { .. } => Vec::new(),
        })
        .collect()
}

/// The gutter prefixing a peek row, so its `▏` bar descends from the parent's icon: the
/// guide columns (or the top-level `lead`), then `icon_width − 1` spaces, then the bar. The
/// peek content then lands exactly under the parent's name. Measured, so a one-cell custom
/// icon reserves nothing.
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

/// The one composite (≥ 60s) duration shape: two units, a space, no zero-padding, and a
/// dropped trailing zero (`1m 1s`, `1h`). [`format_elapsed`] and
/// [`format_took`](crate::treeview::format_took) both route through it, each picking its own
/// tiers.
pub(crate) fn format_two_units(hi: u64, hi_unit: char, lo: u64, lo_unit: char) -> String {
    if lo == 0 {
        format!("{hi}{hi_unit}")
    } else {
        format!("{hi}{hi_unit} {lo}{lo_unit}")
    }
}

/// An elapsed duration in its two largest units: `45s`, `1m 2s`, `4h 3m`, `3d 4h`, a whole
/// unit dropping the zero. Shared by every board duration but the log view's clock form.
pub(crate) fn format_elapsed(d: Duration) -> String {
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

/// The selection-aware footer, highest precedence first: the filter prompt while typing,
/// then a live flash, then the contextual keys for the selected row, which name neither the
/// selection nor its state, since the row carries both. The operator keys are state-gated:
/// always printed, dimmed rather than omitted, so the block under the operator's eyes does
/// not reflow as the card moves. Every glyph comes from `keys`, so a rebind moves it and an
/// unbound action drops it. Quitting owns no branch: the header reports the drain, and the
/// refused keys drop out through `keys`. [`Hint::Break`] seams cut the contextual footer
/// into the column grid's categories.
fn footer(
    model: &DashboardModel,
    rows: &[Row],
    selected: Option<usize>,
    now: Instant,
    keys: Keys<'_>,
) -> Vec<Hint> {
    // While typing, the prompt owns the footer; its glyph is the `filter` key itself.
    if let Filter::Typing(needle) = model.ui.filter() {
        let slash = keys.primary(act::LIST_FILTER).unwrap_or_default();
        return vec![Hint::bare(format!("{slash} filter: {needle}_"))];
    }
    // Before the contextual build, so expiry reverts to the very same footer.
    if let Some(msg) = model.flash_message(now) {
        return crate::legend::flash_footer(&msg);
    }
    // An active filter adds a glued ` · /needle (esc)` affordance, both glyphs from the
    // keymap; the clear key is lowercased, the affordance being prose.
    let affordance = match model.ui.filter() {
        Filter::Active(needle) => {
            let slash = keys.primary(act::LIST_FILTER).unwrap_or_default();
            // An unbound clear key drops its whole parenthetical.
            let clear = match keys.primary(act::LIST_FILTER_CLEAR) {
                Some(key) => format!(" ({})", key.to_lowercase()),
                None => String::new(),
            };
            Some(Hint::bare(format!(" · {slash}{needle}{clear}")))
        }
        _ => None,
    };
    // The busy lens's state rides its own key cell, the glyph in the label. On a board
    // lensed to zero rows it is the only thing naming the key that undoes it.
    let busy = keys.hint(
        act::LIST_FILTER_BUSY,
        if model.is_busy_only() {
            "busy ●"
        } else {
            "busy ○"
        },
    );
    match selected.and_then(|i| rows.get(i)) {
        // A group header: the operator keys that fan out, the collapse toggle and the
        // globals. It names nothing; the selection bar carries that.
        Some(Row {
            kind: RowKind::Group { collapsed, .. },
            ..
        }) => {
            // The verb flips with state, as `s`/`x` do.
            let collapse = if *collapsed {
                keys.hint_pair(act::LIST_PEEK, act::LIST_GROUP_EXPAND, "expand")
            } else {
                keys.hint_pair(act::LIST_PEEK, act::LIST_GROUP_COLLAPSE, "collapse")
            };
            // Each operator key is live when any member can take it. The lane keys act on a
            // card, and a header is not one, so they are always dim here.
            let mut hints = control_hints(&model.selected_targets(), false, false, keys);
            // The same seams as the service arm, minus inspect.
            hints.push(Hint::Break);
            hints.extend(collapse);
            hints.extend(
                [
                    keys.hint_pair(act::LIST_COLLAPSE_ALL, act::LIST_EXPAND_ALL, "fold all"),
                    // A header only exists in grouped view, so the hint always says `flat`.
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
            // The copies the row's keys reach: one card, or every live copy of a family, each
            // cell live when any of them can take its key. A poisoned crash refuses `s`, read
            // off the same flag the dispatch gate reads; the lane keys need a lane.
            let poisoned = model.selected_card().is_some_and(|c| c.poisoned);
            let on_a_lane = model.selected_card().is_some_and(|c| !c.queue.is_empty());
            let mut hints = control_hints(&model.selected_targets(), poisoned, on_a_lane, keys);
            // Seams: act on this service, inspect it, move around, the daemon.
            hints.push(Hint::Break);
            hints.extend(
                [
                    keys.hint(act::LIST_OUTPUT, "output"),
                    keys.hint(act::LIST_INFO, "info"),
                    // `Enter`/`Space` opens the activity peek; directional keys stay group nav.
                    keys.hint(act::LIST_PEEK, "peek"),
                ]
                .into_iter()
                .flatten(),
            );
            hints.push(Hint::Break);
            hints.extend(
                [
                    keys.hint_pair(act::LIST_FIRST, act::LIST_LAST, "first/last"),
                    // The hint names the view the key switches to, a destination rather than a
                    // state.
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
        // A queue lane row is not a card: only the lane verbs work there, so they lead.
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
                    // A lane row exists in both views, so the label is state-keyed.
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
        // No selection: only the global keys. The cursor skips peek, spacer and `Queues`
        // header rows, so they fall back here too.
        None
        | Some(Row {
            kind: RowKind::Peek { .. } | RowKind::Spacer | RowKind::QueuesHeader,
            ..
        }) => {
            // As on the service arm, minus the actions category.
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

/// The globals closing every contextual footer arm, then the filter `affordance`.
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

/// The operator cells for the selected `targets`, in `s x t r` order, then the lane pair.
/// Every cell is always emitted and dimmed when no target can take it, folding the same
/// gates the dispatch reads, poison included, so the advertised key and the fan-out cannot
/// drift. `x` reads `force-stop` when a target is `Stopping`, since the press then can only
/// force. A poisoned card adds a note saying why `s` and `r` are dim and what lifts the
/// gate. The lane keys are live whenever the card is on a lane.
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

/// A token count by magnitude: `942`, `12.3k`, `2.3M`.
pub(crate) fn format_tokens(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// A byte count by magnitude for the host-load strip, in powers of 1024: one decimal below
/// ten (`9.7G`), none above (`16G`). One formatter for memory and rates. Rounded before the
/// ten test, so `10 * 1024 - 1` reads `10k` rather than `10.0k`.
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
    /// The footer as plain text, for the tests.
    fn footer_text(&self) -> String {
        crate::legend::render_text(&self.footer)
    }

    /// The footer's key cells as `("keys label", live)`, in order.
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

    /// Whether the footer carries `cell`, and whether it is live; `None` when absent.
    fn footer_cell(&self, cell: &str) -> Option<bool> {
        self.footer_cells()
            .into_iter()
            .find(|(text, _)| text == cell)
            .map(|(_, live)| live)
    }
}

#[cfg(test)]
mod tests {
    use afkd_lang::Scope;

    use super::*;
    use crate::event::ServiceEvent;
    use crate::keys::testkit::{stock, total_rebind};
    use crate::model::testkit::queue_board;
    use crate::model::CardModel;
    use crate::notice::Notice;
    use std::time::Duration;
    use unicode_width::UnicodeWidthStr;

    /// The list laid out against the **stock** keymap — what every test that is not about a
    /// rebind wants, so the stock glyphs are what they assert.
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
            card.group = "afkd.conf".to_owned();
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

    /// Parks every card to `Badge::Idle` — a normal armed, waiting service. A bare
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

    /// Folds an `Opened{Cmd}` for node `id` onto `service`'s run tree — a `run_cmd` leaf that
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

    /// Folds a `Closed{Ok}` for node `id` onto `service`'s run tree — the leaf finishes, so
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
    /// for a live `Busy` run, `None` otherwise (panics on a group header). The datum is
    /// rendered on the badge, not folded into the `Last Activity` cell.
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
        // alive), and the session's summed tokens and cost, `$0.00` on an empty board.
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
                "no services",
                DashboardModel::seed("afkd.conf", Instant::now(), vec![]),
                0,
                format!("afkd {CLIENT} · ● Running 0s · 0 up | {calm}"),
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
        assert_eq!(v.rows, [] as [Row; 0]);
        assert!(plan_header(&v.header, 200).left_rest.ends_with("· 0 up"));

        // A drain measures itself, not the daemon's uptime: a daemon up 12h 7m reads that
        // while running, and the seconds-old drain once it quits — the number moves with the
        // state, and the uptime anchor is left alone.
        let mut m = model();
        let t0 = m.started;
        let up_since = t0.checked_sub(Duration::from_mins(727)).unwrap();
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
            zero_down: false,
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

    #[test]
    fn plan_header_records_the_runs_a_night_header_hues() {
        // The ranges the night header hues are composed as the strings are built, so each one
        // slices exactly its run at every shed rung: the prefix's `·`, the left rest's `·`s,
        // the `up` and `down` runs and the cost. A version and an endpoint that spell `·`
        // themselves prove nothing is searched for. `zero_down` spells `· 0 down` on an
        // all-alive board, and without it the tally stays a calm `N up`.
        let slice = |text: &str, r: &Range<usize>| text[r.clone()].to_owned();
        let slices = |text: &str, rs: &[Range<usize>]| -> Vec<String> {
            rs.iter().map(|r| slice(text, r)).collect()
        };
        let tricky = HeaderView {
            version: "0.2·543".into(),
            target: Some("host·a:7777".into()),
            zero_down: true,
            ..header_fixture()
        };
        let all_alive = HeaderView {
            status: HeaderStatus::Counts { alive: 5, total: 5 },
            cost: 3.41,
            ..tricky.clone()
        };
        let p = plan_header(&tricky, 200);
        assert_eq!(p.prefix, "afkd 0.2·543 · ");
        assert_eq!(slice(&p.prefix, &p.prefix_sep), "·");
        assert_eq!(
            p.prefix_sep.start,
            "afkd 0.2·543 ".len(),
            "the separator, not the version's dot"
        );
        assert_eq!(p.left_rest, " Running 9h 7m · 11 up · 2 down");
        assert_eq!(slices(&p.left_rest, &p.left_seps), ["·", "·"]);
        assert_eq!(slice(&p.left_rest, &p.up), "11 up");
        let (down, above_zero) = p.down.clone().expect("a down run");
        assert_eq!(
            (slice(&p.left_rest, &down).as_str(), above_zero),
            ("2 down", true)
        );
        assert_eq!(p.right, "15.8M tok · $25.33 · host·a:7777");
        assert_eq!(slices(&p.right, &p.right_seps), ["·", "·"]);
        assert_eq!(
            p.right_seps.iter().map(|r| r.start).collect::<Vec<_>>(),
            ["15.8M tok ".len(), "15.8M tok · $25.33 ".len()],
            "the separators, not the endpoint's dot"
        );
        assert_eq!(
            p.cost.as_ref().map(|r| slice(&p.right, r)).as_deref(),
            Some("$25.33")
        );

        let p = plan_header(&all_alive, 200);
        assert_eq!(p.left_rest, " Running 9h 7m · 5 up · 0 down");
        assert_eq!(slice(&p.left_rest, &p.up), "5 up");
        let (down, above_zero) = p.down.clone().expect("the zero down run");
        assert_eq!(
            (slice(&p.left_rest, &down).as_str(), above_zero),
            ("0 down", false)
        );
        assert_eq!(
            p.cost.as_ref().map(|r| slice(&p.right, r)).as_deref(),
            Some("$3.41")
        );
        let calm = plan_header(
            &HeaderView {
                zero_down: false,
                ..all_alive.clone()
            },
            200,
        );
        assert_eq!(
            (calm.left_rest.as_str(), calm.down),
            (" Running 9h 7m · 5 up", None)
        );

        // The shed rungs: the cost goes, then the tally collapses into one `up` run.
        let shed = plan_header(&tricky, 50);
        assert_eq!((shed.right.as_str(), shed.cost), ("", None));
        assert!(
            shed.right_seps.is_empty(),
            "no separator in an empty cluster"
        );
        let collapsed = plan_header(&tricky, 45);
        assert_eq!(collapsed.left_rest, " Running 9h 7m · 11/13 up");
        assert_eq!(slice(&collapsed.left_rest, &collapsed.up), "11/13 up");
        assert_eq!(collapsed.down, None);

        // A drain draws no tally: `up` is empty and nothing is down.
        let draining = plan_header(
            &HeaderView {
                dot: Badge::Stopping.glyph(),
                state_word: "Quitting",
                status: HeaderStatus::Draining(3),
                ..tricky
            },
            200,
        );
        assert_eq!(draining.left_rest, " Quitting 9h 7m (3 busy)");
        assert!(draining.up.is_empty() && draining.left_seps.is_empty());
        assert_eq!(draining.down, None);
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
        m.cards[0].group = "web.conf".to_owned();
        m.cards[1].group = "workers.conf".to_owned();
        m.cards[2].group = "web.conf".to_owned();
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
            card.group = "afkd".to_owned();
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
            card.group = "root.conf".to_owned();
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
            card.group = "lunchbox".to_owned();
        }
        m.cards[0].badge = Badge::Busy;
        m
    }

    /// Moves `m` onto the **grouped** board with every group open — the second shape every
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
        // measures two cells, so `s1` lands on display column 6 whichever it wears. At 24-bit
        // the same states draw one-cell text marks, ◇ parked (blue or, troubled, red), ◆
        // executing and ▫ off, so `s1` lands on column 5.
        // (case, s1's (badge, running, faulted) set by hand, or `None`; the events folded onto
        // it → the one mark its cell wears).
        type Case<'a> = (&'a str, Option<(Badge, bool, bool)>, &'a [Event], Mark);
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
        let cases: [Case<'_>; 13] = [
            (
                "parked, clean",
                Some((Badge::Idle, false, false)),
                &[],
                Mark::Parked,
            ),
            (
                "parked, faulted",
                Some((Badge::Idle, false, true)),
                &[],
                Mark::Troubled,
            ),
            (
                "running, clean",
                Some((Badge::Busy, true, false)),
                &[],
                Mark::Executing,
            ),
            (
                "running, faulted",
                Some((Badge::Busy, true, true)),
                &[],
                Mark::ExecutingTroubled,
            ),
            (
                "a settling drain",
                Some((Badge::Stopping, false, false)),
                &[],
                Mark::Executing,
            ),
            (
                "a troubled drain",
                Some((Badge::Stopping, false, true)),
                &[],
                Mark::ExecutingTroubled,
            ),
            (
                "a crash is not a run failure",
                None,
                &[crashed],
                Mark::Troubled,
            ),
            ("a crash, re-armed", None, &[crashed, armed], Mark::Parked),
            ("a failed run", None, &[armed, ran, failed], Mark::Troubled),
            (
                "a failed run, re-armed",
                None,
                &[armed, ran, failed, armed],
                Mark::Parked,
            ),
            (
                "a drain with a live run",
                None,
                &[armed, ran, stopping],
                Mark::Executing,
            ),
            (
                "switched off",
                None,
                &[armed, stopping, stopped],
                Mark::Stopped,
            ),
            (
                "off, but faulted",
                None,
                &[armed, ran, failed, stopping, stopped],
                Mark::Troubled,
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
            m.cards[0].icon = DEFAULT_ICON.to_owned();
            if let Some((badge, running, faulted)) = state {
                m.cards[0].badge = badge;
                m.cards[0].in_flight_since = running.then_some(m.started);
                m.cards[0].faulted_since_arm = faulted;
            }
            for event in events {
                m.apply(event("s1".into()), m.started);
            }
            assert_eq!(card_mark(&m.cards[0]), Some(want), "{case}: the mark");
            let v = view(&m, m.started);
            let cell = &service_rows(&v)
                .into_iter()
                .find(|r| r.name == "s1")
                .expect("s1")
                .service;
            let worn: Vec<&str> = glyphs.into_iter().filter(|g| cell.contains(g)).collect();
            assert_eq!(worn, [want.emoji()], "{case}: {cell:?}");
            let prefix = cell
                .strip_suffix("s1")
                .expect("the cell ends with the name");
            assert_eq!(
                UnicodeWidthStr::width(prefix),
                6,
                "{case}: a two-cell glyph"
            );
            // The night board: the text mark, at the composed icon range, one cell wide, and
            // no emoji anywhere on the row.
            m.set_depth(Palette::Rgb);
            let v = view(&m, m.started);
            let row = service_rows(&v)
                .into_iter()
                .find(|r| r.name == "s1")
                .expect("s1");
            let RowKind::Service { mark, icon, .. } = &row.kind else {
                unreachable!("a service row")
            };
            assert_eq!(*mark, Some(want), "{case}: the night row's mark");
            assert_eq!(
                &row.service[icon.clone()],
                want.text(),
                "{case}: the icon range"
            );
            assert!(
                !glyphs.iter().any(|g| row.service.contains(g)),
                "{case}: an emoji at night: {:?}",
                row.service
            );
            let prefix = row
                .service
                .strip_suffix("s1")
                .expect("the cell ends with the name");
            assert_eq!(
                UnicodeWidthStr::width(prefix),
                5,
                "{case}: a one-cell mark moves the name one cell left"
            );
            assert_eq!(
                row.name_range.start,
                icon.end + 1,
                "{case}: the name follows the mark and its space"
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
            m.cards[1].icon = "🤖".to_owned();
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
            // At 24-bit too: a custom icon has no mark to draw.
            assert_eq!(
                card_mark(&m.cards[1]),
                None,
                "{badge:?}: a custom icon's mark"
            );
            assert_eq!(
                card_icon(&m.cards[1], Palette::Rgb),
                "🤖",
                "{badge:?} at night"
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
        // All three surfaces route through `service_row`, so a stopped card
        // wears ▪️ in the grouped list, in flat view (qualified names, no header), and in the run
        // view's pinned header — the seam `the_run_header_row_equals_its_list_row`
        // pins. Both default-icon spellings are covered: the literal 🔹 a current daemon sends,
        // and the older daemon's blank wire value.
        let mut m = namespaced();
        m.cards[0].icon = DEFAULT_ICON.to_owned(); // a current daemon resolves the default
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
            card.group = "afkd".to_owned();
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
                    card_icon(card, Palette::Ansi),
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
        // Spelled out on the control: a marker-free composition, byte for byte.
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

        // For the split view's pinned header: the same shared seam with an empty connector
        // and the *qualified* name, for both markers. (That the header equals the list row is
        // pinned by `the_run_header_row_equals_its_list_row`.)
        for card in &m.cards[..2] {
            let header = service_row(&m, card, "", NameStyle::Qualified, now);
            assert_eq!(
                header.service,
                format!(
                    "{} {}{}",
                    card_icon(card, Palette::Ansi),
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
        let (entered, started) = (
            now.checked_sub(dwell).unwrap(),
            now.checked_sub(run).unwrap(),
        );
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
            [(Some("2m 14s".to_owned()), ""), (None, "")]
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
                is_large(card_icon(&m.cards[0], Palette::Ansi)),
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

    /// Selects the row whose `Row::name` identity is `name` (a service's qualified name, or a
    /// group header's package) by **driving the real cursor keys**, and
    /// returns the fresh view.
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
                        // Nothing trails a header's name, so its range ends at the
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
                        assert_eq!(row.name_range, 0..0);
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
        let mut m = queue_board();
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

    /// Seats the cursor on the row named `name` with the real cursor keys, or `false` when the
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
        let rebound = afkd_lang::Keymap::rebound(&[
            (Scope::Overview, "view", &["F"]),
            (Scope::Overview, "filter_busy", &["Y"]),
            (Scope::Overview, "queue_widen", &["W"]),
            (Scope::Overview, "queue_narrow", &["N"]),
        ]);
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
                                assert_eq!(view(&m, m.started).rows, [] as [Row; 0]);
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
                .map(|(cell, live)| (cell.to_owned(), live))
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
        // (case, badge, poller, deadline in seconds from now → text, far).
        type Case = (&'static str, Badge, bool, Option<i64>, &'static str, bool);
        let window = NEXT_SOON_WINDOW.as_secs();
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
                    now.checked_sub(offset).unwrap()
                } else {
                    now + offset
                }
            });
            if badge == Badge::Busy {
                m.cards[0].in_flight_since = Some(now.checked_sub(Duration::from_secs(5)).unwrap());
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
        // coarse one (`1m`), so a surface that fell back to the coarse shape fails here — a whole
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
        // Driven through the **real** folds rather than hand-set fields: a service
        // armed with a live countdown is blocked at its lane's door, waits ten minutes,
        // and then takes the lane.
        //
        // While it waits it is `▷ Queued <dwell>`, not `▶ Busy`: its `Next` countdown is
        // gone (the run is due, so there is nothing to count down to), its icon stays the
        // *small* 🔹 (nothing is executing) and the header's busy tally never counts it.
        // At the instant it acquires, the run clock **re-anchors** — `▶ Busy 0s`, not
        // `Busy 10m 12s` — so `Busy <elapsed>` keeps meaning "has been running for".
        let mut m = next_model(Badge::Idle);
        let t0 = Instant::now();
        m.cards[0].next_run_at = Some(t0 + Duration::from_mins(30));
        // A namespaced lane, which is what the resolver stamps on a cross-namespace
        // reference — the shape the info view has to render.
        m.cards[0].queue = "ops.heavy".to_owned();

        m.apply(
            ServiceEvent::Queued {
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
        assert_eq!(elapsed_of(&row), Some("10m 12s".to_owned()));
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
            ServiceEvent::RunStarted {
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
            Some("0s".to_owned()),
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
                Some(w.checked_sub(s(1)).unwrap()),
                format_elapsed(w.checked_sub(s(1)).unwrap()),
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
                m.cards[0].in_flight_since = Some(now.checked_sub(s(900)).unwrap());
            }
            if leaf {
                open_cmd(&mut m, "svc", 1);
            }
            m.cards[0].last_activity_at = age.map(|age| now.checked_sub(age).unwrap());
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
                Some(w.checked_sub(s(60)).unwrap()),
                Some(s(3_600)),
                format_elapsed(w.checked_sub(s(60)).unwrap()),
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
            m.cards[0].last_activity_at = s1.map(|age| now.checked_sub(age).unwrap());
            m.cards[2].last_activity_at = s2.map(|age| now.checked_sub(age).unwrap());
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
        // `◌`(U+25CC) are unambiguously Narrow. The `►`(U+25BA) / `◓`(U+25D3) /
        // `◒`(U+25D2) / `✗`(U+2717) look-alikes are not in the set.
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
                    card.group = "lunchbox".to_owned();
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
                // row's 🪦/🕸️ marker, so the words the footer must not spell are live here.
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
                    want_icon.to_owned(),
                    "lunchbox.stäubchen-north".to_owned(),
                    "stäubchen".to_owned(),
                    "(orphan)".to_owned(),
                    "(stale)".to_owned(),
                    badge.glyph().to_string(),
                    badge.label().to_owned(),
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
        // The group arm's half of the rule above: selecting a header opens the footer at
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
            .map(|(cell, live)| (cell.to_owned(), live))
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
        assert_eq!(v.rows, [] as [Row; 0]);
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
                    (t0 + crate::model::FLASH_TIMEOUT)
                        .checked_sub(Duration::from_secs(1))
                        .unwrap()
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
        let dwell = || Some("2m 14s".to_owned());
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
        // that then loses the socket redraws the frozen board with the bar still there: it does
        // not flip on connectedness at all.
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
            m.cards[i].group = group.to_owned();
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
        // surface.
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

    /// Opens the activity peek on a single top-level (bare, un-namespaced) service carrying one
    /// trace node labelled `label`, returning the model ready to lay out.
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

    /// Opens the peek on a single top-level service carrying one **closed** node of `kind`/
    /// `status` with the given rail facts (elapsed/out/cost), so a layout test can assert the
    /// peek line's metadata rail (result/duration/output/cost) matches the run tree.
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
                TREE_BODY_BAR.to_owned(),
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
        // right while the peek stays put. At 24-bit the mark is one cell, so the bar hangs
        // straight under it.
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
            let icon = card_icon(&m.cards[0], m.depth());
            let col = |s: &str, at: usize| UnicodeWidthStr::width(&s[..at]);
            let icon_col = col(&svc.service, svc.service.find(icon).expect("the icon"));
            let bar_col = col(&peek.service, peek.service.find('▏').expect("the bar"));
            let gutter_end = bar_col + UnicodeWidthStr::width(TREE_BODY_BAR);
            let name_col = col(&svc.service, svc.name_range.start);
            (icon_col, bar_col - icon_col, name_col - gutter_end)
        };
        assert_eq!(columns(&m), (0, 1, 0), "flat: the icon at column 0");
        m.set_depth(Palette::Rgb);
        assert_eq!(
            columns(&m),
            (0, 0, 0),
            "flat at night: the bar under the mark"
        );
        m.set_depth(Palette::Ansi);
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
        m.set_depth(Palette::Rgb);
        assert_eq!(
            columns(&m),
            (UnicodeWidthStr::width(TREE_TOP_LEVEL_INDENT), 0, 0),
            "grouped at night: the bar under the mark"
        );
    }

    #[test]
    fn the_run_header_row_equals_its_list_row() {
        // ADR-0071 header↔list **parity**: the run view's pinned header is built by the shared
        // `service_row` seam, so it equals — cell for cell — the `Row` `list_view` emits for
        // the same service. Over a rich busy top-level row (a wide-unicode name, a live `▶ Busy`
        // elapsed, a recent activity age), where the flat board's row carries no prefix at all,
        // and over both families of the family board, whose header pins the family's row card
        // with the very count and longest elapsed the list row shows.
        let now = Instant::now();
        let mut m = DashboardModel::seed(
            "afkd.conf",
            now,
            vec![CardModel::seed("宽字符服务_afkd_selfdev", "Kanban", false)],
        );
        let card = &mut m.cards[0];
        card.badge = Badge::Busy;
        card.in_flight_since = Some(now.checked_sub(Duration::from_secs(712)).unwrap());
        card.last_activity_at = Some(now.checked_sub(Duration::from_secs(1)).unwrap());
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
                    elapsed: Some(_),
                    ..
                }
            ));
            m.apply_intent(crate::model::UiIntent::TreeExit);
        }
    }

    #[test]
    fn a_family_states_cell_is_a_single_services_with_its_oldest_copy() {
        // Family row ↔ single row **parity**, for every badge: a family whose two copies wear
        // the badge, one since the seed and one since `+70s` (beside an idle copy when the
        // badge outranks idle), folds to the very `State` a lone service in that badge since
        // the seed renders — the same badge and the older copy's elapsed, or none — with no
        // count of its own.
        let started = Instant::now();
        let now = started + Duration::from_secs(250);
        let card = |name: &str, badge: Badge, since: Option<u64>| {
            let mut c = CardModel::seed(name, "Every 1h", false);
            c.badge = badge;
            let at = since.map(|s| started + Duration::from_secs(s));
            c.in_flight_since = at;
            c.state_entered_at = at;
            c
        };
        for badge in [
            Badge::Crashed,
            Badge::Busy,
            Badge::Queued,
            Badge::Checking,
            Badge::Starting,
            Badge::Stopping,
            Badge::Idle,
            Badge::Stopped,
        ] {
            let mut cards = vec![card("w.0", badge, Some(0)), card("w.1", badge, Some(70))];
            if badge.urgency() < Badge::Idle.urgency() {
                cards.push(card("w.2", Badge::Idle, None));
            }
            cards.push(card("solo", badge, Some(0)));
            let m = DashboardModel::seed("daemon.afkd", started, cards);
            let kind = |name: &str| {
                let row_card = m.row_card(name).expect("the row card");
                service_row(&m, row_card, "", NameStyle::Qualified, now).kind
            };
            assert_eq!(kind("w"), kind("solo"), "{badge:?}");
            let timed = !matches!(badge, Badge::Crashed | Badge::Idle | Badge::Stopped);
            assert!(
                matches!(kind("w"), RowKind::Service { elapsed, .. } if elapsed.is_some() == timed),
                "{badge:?}"
            );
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
        UnicodeWidthStr::width(strip_text(strip).as_str())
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
    /// allocator: the bar runs between a label and the value it feeds, in lane order (cpu,
    /// mem, net down, net up), a chip's caps left out. A shed rung yields none.
    fn lanes(strip: &LoadStrip) -> Vec<String> {
        let mut lanes = Vec::new();
        let mut cells = String::new();
        for span in &strip.spans {
            match span.part {
                LoadPart::Label => cells.clear(),
                LoadPart::Bars(_) => cells.push_str(&span.text),
                // The value the label feeds closes its lane — and a shed rung, whose label is
                // followed straight by its value, contributes none.
                LoadPart::Value if !cells.is_empty() => lanes.push(std::mem::take(&mut cells)),
                LoadPart::Value | LoadPart::Sep | LoadPart::RoundCap | LoadPart::SquareCap => {}
            }
        }
        lanes
    }

    /// The strip's spans with a chip's caps taken out.
    fn uncapped(strip: &LoadStrip) -> Vec<LoadSpan> {
        strip
            .spans
            .iter()
            .filter(|s| !matches!(s.part, LoadPart::RoundCap | LoadPart::SquareCap))
            .cloned()
            .collect()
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
        let strip = plan_load_strip(&window(), 100, LoadChips::Bare)
            .expect("a wide pane draws the full strip");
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
        let strip = plan_load_strip(&vec![idle; TREND_MAX_CELLS], 80, LoadChips::Bare).unwrap();
        assert_eq!(
            strip_text(&strip),
            "CPU ▁▁▁▁▁▁▁▁▁   0% · Mem ▁▁▁▁▁▁▁▁    0/0 · Net ↓▁▁▁▁▁▁▁▁    0/s ↑▁▁▁▁▁▁▁▁    0/s"
        );
        // 1% reads the floor too: the ladder's bottom rung is already a visible mark, which
        // makes a never-round-a-live-reading-down-to-empty rule unnecessary.
        assert_eq!(pct_level(0), pct_level(1));
        // …and a pegged box tops the ladder out rather than overshooting it. `█` now means
        // "top rung", never "the bar is full".
        let pegged = HostLoad {
            cpu_pct: 100,
            mem_used: 16 * 1024 * 1024 * 1024,
            ..load()
        };
        let strip = plan_load_strip(&vec![pegged; TREND_MAX_CELLS], 100, LoadChips::Bare).unwrap();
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
        let strip = plan_load_strip(&vec![flat; TREND_MAX_CELLS], 100, LoadChips::Bare).unwrap();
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
        // Swept bare, as the 16-colour and `NO_COLOR` strips draw, and on both chips the night
        // look draws: the caps take two cells a lane, so the trend rung needs eight more and
        // every shed rung, which draws no lane and so no chip, sheds where it always has.
        const SWEEP: usize = 1100;
        let window = deep_window();
        for (chips, extra) in [
            (LoadChips::Bare, 0),
            (LoadChips::Round, 8),
            (LoadChips::Square, 8),
        ] {
            // The widest row the lanes can draw: this fixture's text plus four capped lanes.
            let full = 49 + extra + 4 * TREND_MAX_CELLS;
            let planned: Vec<Option<LoadStrip>> = (0..=SWEEP)
                .map(|w| plan_load_strip(&window, w, chips))
                .collect();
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
                    "the strip overran a {w}-column pane ({chips:?}): {text:?}"
                );
                assert!(
                    !text.contains('░'),
                    "a fill-bar cell survived at {w} ({chips:?}): {text:?}"
                );
                let lanes = lane_widths(strip);
                let (trends, net, mem) = (
                    !lanes.is_empty(),
                    text.contains(LOAD_NET_LABEL),
                    text.contains(LOAD_MEM_LABEL),
                );
                if w < SWEEP {
                    assert!(
                        !trends || had_trends,
                        "a trend came back at {w} ({chips:?}): {text:?}"
                    );
                    assert!(
                        !net || had_net,
                        "`net` came back at {w} ({chips:?}): {text:?}"
                    );
                    assert!(
                        !mem || had_mem,
                        "`mem` came back at {w} ({chips:?}): {text:?}"
                    );
                }
                (had_trends, had_net, had_mem) = (trends, net, mem);
                if trends {
                    // At the trend rung the row starts at column 0 and fills the pane to within
                    // the one cell four equal lanes cannot divide — and above the cap it is the
                    // capped row, still anchored left and simply ending short. The two net lanes
                    // are equal, cpu and mem one cell apart at most, every share inside the clamp.
                    assert!(
                        !text.starts_with(' '),
                        "the trend rung opens on a pad at {w} ({chips:?}): {text:?}"
                    );
                    assert!(
                        strip_width(strip) >= (w - 1).min(full),
                        "the trend rung floats at {w} ({chips:?}): {text:?}"
                    );
                    assert_eq!(
                        lanes.len(),
                        4,
                        "four lanes or none at {w} ({chips:?}): {lanes:?}"
                    );
                    // On a chip each lane sits between one left and one right cap, hard against
                    // its bars on both sides: its label, a cap, the bars, a cap, its value.
                    let caps: Vec<usize> = (0..strip.spans.len())
                        .filter(|&i| {
                            matches!(
                                strip.spans[i].part,
                                LoadPart::RoundCap | LoadPart::SquareCap
                            )
                        })
                        .collect();
                    // Every cap is one cell, so the eight the chips add are eight caps.
                    assert_eq!(caps.len(), extra, "caps at {w} ({chips:?}): {text:?}");
                    for (n, &i) in caps.iter().enumerate() {
                        let (before, after) = (strip.spans[i - 1].part, strip.spans[i + 1].part);
                        let hugs = if n % 2 == 0 {
                            before == LoadPart::Label && matches!(after, LoadPart::Bars(_))
                        } else {
                            matches!(before, LoadPart::Bars(_)) && after == LoadPart::Value
                        };
                        assert!(
                            hugs,
                            "cap #{n} strays from its lane at {w} ({chips:?}): {text:?}"
                        );
                    }
                    assert_eq!(
                        lanes[2], lanes[3],
                        "the net lanes differ at {w} ({chips:?}): {lanes:?}"
                    );
                    assert!(
                        lanes[0].abs_diff(lanes[1]) <= 1,
                        "cpu vs mem at {w} ({chips:?}): {lanes:?}"
                    );
                    assert!(
                        lanes
                            .iter()
                            .all(|n| (TREND_MIN_CELLS..=TREND_MAX_CELLS).contains(n)),
                        "a share left the clamp at {w} ({chips:?}): {lanes:?}"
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
                                "a lane shrank between {} and {w} ({chips:?}): {previous:?} → {lanes:?}",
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
            // because the values are now their widest selves always (49 + 24, never 48 + 24), and
            // on a chip the caps add their eight.
            let at = |w: usize| planned[w].as_ref().map(strip_text);
            assert_ne!(
                lane_widths(planned[73 + extra].as_ref().unwrap()),
                [] as [usize; 0]
            );
            assert_eq!(
                lane_widths(planned[72 + extra].as_ref().unwrap()),
                [] as [usize; 0]
            );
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
    }

    #[test]
    fn the_chips_add_two_cells_a_lane_and_nothing_else() {
        // At 24-bit each lane sits between two caps, rounded where the terminal draws them and
        // square elsewhere, and the planner counts them. A chipped plan is the bare plan at a
        // pane eight cells narrower with the caps put in, span for span, so a chip moves no
        // number, no lane and no shed rung, and round and square plan the same widths.
        let window = deep_window();
        // The plan's outline: one token a run, a lane's bar runs folded into one.
        let outline = |strip: &LoadStrip| -> Vec<String> {
            let mut outline: Vec<String> = Vec::new();
            for span in &strip.spans {
                let token = match span.part {
                    LoadPart::RoundCap | LoadPart::SquareCap => {
                        format!("{:?} {:?}", span.part, span.text)
                    }
                    part => format!("{part:?}"),
                };
                if !matches!(span.part, LoadPart::Bars(_)) || outline.last() != Some(&token) {
                    outline.push(token);
                }
            }
            outline
        };
        // Lane by lane: its label, the left cap, its bars, the right cap, then its value.
        let chipped = |cap: LoadPart, left: &str, right: &str| -> Vec<String> {
            let mut want = Vec::new();
            let lanes = [LoadLane::Cpu, LoadLane::Mem, LoadLane::Net, LoadLane::Net];
            for (i, lane) in lanes.into_iter().enumerate() {
                if i == 1 || i == 2 {
                    want.push("Sep".to_owned());
                }
                want.extend([
                    "Label".to_owned(),
                    format!("{cap:?} {left:?}"),
                    format!("{:?}", LoadPart::Bars(lane)),
                    format!("{cap:?} {right:?}"),
                    "Value".to_owned(),
                ]);
            }
            want
        };
        let round = plan_load_strip(&window, 100, LoadChips::Round).expect("the trend rung");
        let square = plan_load_strip(&window, 100, LoadChips::Square).expect("the trend rung");
        let bare = plan_load_strip(&window, 92, LoadChips::Bare).expect("the trend rung");
        assert_eq!(
            outline(&round),
            chipped(LoadPart::RoundCap, CHIP_LEFT_CAP, CHIP_RIGHT_CAP)
        );
        assert_eq!(outline(&square), chipped(LoadPart::SquareCap, " ", " "));
        assert_eq!(
            uncapped(&round),
            bare.spans,
            "the round chips add only their caps"
        );
        assert_eq!(
            uncapped(&square),
            bare.spans,
            "the square chips add only their caps"
        );
        assert_eq!(strip_width(&round), strip_width(&bare) + 8);
        assert_eq!(strip_width(&square), strip_width(&round));

        // At every width: round and square plan alike, and a chipped trend rung is the bare
        // one eight cells narrower, while a shed rung draws no chip and is the bare one as is.
        for w in 1..=1100 {
            let round = plan_load_strip(&window, w, LoadChips::Round);
            let square = plan_load_strip(&window, w, LoadChips::Square);
            assert_eq!(
                round.as_ref().map(strip_width),
                square.as_ref().map(strip_width),
                "round and square widths differ at {w}"
            );
            assert_eq!(
                round.as_ref().map(lane_widths),
                square.as_ref().map(lane_widths),
                "round and square lanes differ at {w}"
            );
            let Some(round) = round else {
                assert_eq!(plan_load_strip(&window, w, LoadChips::Bare), None, "at {w}");
                continue;
            };
            if lane_widths(&round).is_empty() {
                assert_eq!(Some(&round), square.as_ref(), "a shed rung at {w}");
                assert_eq!(
                    uncapped(&round),
                    round.spans,
                    "a shed rung draws no chip at {w}"
                );
                continue;
            }
            assert_eq!(
                Some(uncapped(&round)),
                plan_load_strip(&window, w - 8, LoadChips::Bare).map(|s| s.spans),
                "the chipped plan at {w} is not the bare one at {}",
                w - 8
            );
        }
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
        let strip =
            plan_load_strip(&vec![asymmetric; TREND_MAX_CELLS], 100, LoadChips::Bare).unwrap();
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
        let text = strip_text(&plan_load_strip(&trickle, 100, LoadChips::Bare).unwrap());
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
            lanes(&plan_load_strip(&before, 100, LoadChips::Bare).unwrap()).remove(2),
            lanes(&plan_load_strip(&after, 100, LoadChips::Bare).unwrap()).remove(2),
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
            let strip = plan_load_strip(&window, w, LoadChips::Bare).unwrap();
            let cells = lane_widths(&strip);
            let scale = net_scale(&window, cells[2]);
            // Recomputed rather than hand-written: each newest cell agrees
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
                "            ▄".to_owned(),
                "            ▅".to_owned(),
                "           ▅".to_owned(),
                "           ▁".to_owned()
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
                now.checked_sub(Duration::from_secs(age)).unwrap(),
            );
        }
        for age in (0..=2).rev() {
            m.set_host_load(load(), now.checked_sub(Duration::from_secs(age)).unwrap());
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
                now.checked_sub(Duration::from_secs(age)).unwrap(),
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
                now.checked_sub(Duration::from_secs(age)).unwrap(),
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
        // The strip's guard, in three parts.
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
                let Some(strip) = plan_load_strip(&window, w, LoadChips::Bare) else {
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
            lane_widths(&plan_load_strip(&window, 177, LoadChips::Bare).unwrap()),
            vec![32, 32, 32, 32]
        );
        assert_eq!(
            lane_widths(&plan_load_strip(&window, 200, LoadChips::Bare).unwrap()),
            vec![38, 38, 37, 37],
            "the lanes stopped growing below the cap"
        );
        let deepest = 49 + 4 * TREND_MAX_CELLS;
        let capped = plan_load_strip(&window, deepest, LoadChips::Bare).unwrap();
        assert_eq!(lane_widths(&capped), vec![TREND_MAX_CELLS; 4]);
        assert_eq!(strip_width(&capped), deepest);

        // **3. Past the cap the row is the capped row, ending short.** No lane grows further,
        // and the surplus is not spent on a pad of any kind: the drawn text at a wider pane is
        // *identical*, character for character, to the capped row's — which is the no-pad claim
        // stated as an equality — and it still opens on `C`.
        let wide = plan_load_strip(&window, 1100, LoadChips::Bare).unwrap();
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
            let strip = plan_load_strip(&window, 100, LoadChips::Bare)
                .expect("a wide pane draws the full strip");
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
        let strip =
            plan_load_strip(&absurd, 100, LoadChips::Bare).expect("an absurd reading still draws");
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
            m.set_host_load(load(), now.checked_sub(Duration::from_secs(age)).unwrap());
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
        let strip =
            plan_load_strip(&documented_window(), 100, LoadChips::Bare).expect("the fences' pane");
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
            // Matched as a **whole line**, not a substring: the indent a fence must not carry is a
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
    /// a leading space and fails every equality below.
    fn queue_number(line: &str, cols: QueueCols, col: QueueColumn) -> String {
        queue_cell(line, cols, col).trim_end().to_owned()
    }

    /// The section's two elastic widths for `m`'s **own** board — the fold `list_view` does at
    /// its one call site, re-derived here so an assertion reads the very ladder the view was
    /// laid on rather than a hand-picked pair.
    fn cols_of(m: &DashboardModel) -> QueueCols {
        queue_cols(m.list_content_width(), widest_lane(m), QUEUE_LANE_GLYPH)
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
        let mut m = queue_board();
        m.set_list_content_width(
            queue_prefix_w(QUEUE_LANE_GLYPH)
                + UnicodeWidthStr::width("ops.gpu")
                + queue_floor_cols(),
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
        let mut m = queue_board();
        m.set_list_content_width(w);
        m
    }

    #[test]
    fn the_documented_lane_lines_are_ones_the_layout_can_draw() {
        // The machine half, the queue twin of
        // `the_documented_strip_line_is_one_the_layout_can_draw`: the samples in
        // `docs/configuration.md` and `llms.txt` are the **composer's** own output, drawn at
        // the section's own floor (name 10 for `ops.gpu`, `Usage` at its 16), not a sketch
        // that can drift from it. The three lanes between them cover what breaks a sample: a
        // one-digit capacity with one waiter, a lane of capacity 1 with nine stacked behind it, and
        // a 32-wide lane whose bar the floor's field has to cut — so both marks are documented.
        let cols = queue_cols(
            queue_prefix_w(QUEUE_LANE_GLYPH)
                + UnicodeWidthStr::width("ops.gpu")
                + queue_floor_cols(),
            UnicodeWidthStr::width("ops.gpu"),
            QUEUE_LANE_GLYPH,
        );
        assert_eq!(
            cols,
            QueueCols {
                name: 10,
                usage: QUEUE_USAGE_MIN,
                lead: QUEUE_LANE_GLYPH
            }
        );
        let line = |lane: &str, capacity: u32, held: usize, waiting: usize| {
            queue_lane_line(cols, lane, capacity, held, waiting).0
        };
        let header = queue_header_line(cols);
        let gpu = line("ops.gpu", 3, 2, 1);
        // The over-held lane: capacity 1, two runs holding it, five stacked behind — the
        // bar past its own capacity, so neither manual's mock can drift back to a clamped one.
        let cpu = line("ops.cpu", 1, 2, 5);
        let io = line("ops.io", 1, 1, 9);
        let bulk = line("bulk", 32, 0, 0);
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
        // Over the shared adversarial fixture and the whole fold → view → row path: the
        // section's header row names the five columns once, then `ops.gpu` paints two held
        // cells (the `Busy` member and the `Checking` one, which holds its lane while it asks
        // its board), one free and — one space behind them, in the same `Usage` field — **one
        // pip** for its `Queued` member, with the fence between; `ops.io` paints its single
        // free cell and no fence at all; and `wide` (12, past the cells this floor-width
        // field seats) paints five and the seven it could not — every column after it standing
        // where the other two lanes' stand.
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

        // The section's title is its **column header** — five Title-case labels at
        // column 0, no `🧵`, no chevron, and no bare word `Queues` anywhere on the screen.
        // It names no row: no identity, no name region, no other cell.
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

        // No lead: the section is its own table, so nothing about it is keyed to the
        // list's view-dependent top-level indent. Both kinds start at column 0 in either view,
        // and a lane's name sits exactly `queue_prefix_w(QUEUE_LANE_GLYPH)` cells in — no
        // connector, no chevron, no icon. This is what stops a view-keyed lead from creeping
        // in.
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
                            queue_prefix_w(QUEUE_LANE_GLYPH),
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

        // At the pure layer, over four capacities that could disagree: a
        // lane of capacity 1, a lane filling the cells this field's floor pays for, a 32-wide lane
        // whose bar the floor has to cut and mark, and a lane of
        // capacity **zero**. Every one of them puts its `Usage`,
        // `Capacity`, `Held` and `Waiting` cells at the same column, so widening one lane
        // cannot move another lane's.
        //
        // Each capacity is swept across the **pip field's** every regime too — nobody waiting, one
        // waiter, its floor's own four, one past that, and far past it — because a run queuing or
        // being admitted must move no column beside it, and the pips share the `Usage`
        // field with the bar, so the sweep proves it over the merged field.
        let cols = QueueCols {
            name: 12,
            usage: QUEUE_USAGE_MIN,
            lead: QUEUE_LANE_GLYPH,
        };
        for (capacity, held) in [(1, 0), (8, 8), (32, 3), (0, 0)] {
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
                for (col, want) in [
                    (QueueColumn::Capacity, capacity.to_string()),
                    (QueueColumn::Held, held.to_string()),
                    (QueueColumn::Waiting, waiting.to_string()),
                ] {
                    assert_eq!(
                        queue_number(&line, cols, col),
                        want,
                        "{col:?} moved on {line:?}"
                    );
                    // Spelled out: the column's **first** cell carries the value, so a
                    // one-digit count and the two-digit `32` case start alike, and no
                    // one-digit count is indented by one.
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
        let (long, _, _) = queue_lane_line(cols, "ops.gpu", 4, 1, 128);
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

    /// The body, run at the section's floor **and** at a width with slack to stretch: the
    /// header line and every lane line come out of the one `queue_compose` call, so a column
    /// origin the header paints is the one the lanes paint however wide the `Queue` column got.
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
            let data: Vec<(String, u32, usize, usize)> = m
                .queue_lanes()
                .iter()
                .map(|l| (l.lane.to_owned(), l.capacity, l.held, l.waiting))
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
                for (col, want) in [
                    (QueueColumn::Capacity, capacity.to_string()),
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
            lead: QUEUE_LANE_GLYPH,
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
    /// `queue_prefix_w(QUEUE_LANE_GLYPH) + width("ops.gpu") + queue_floor_cols()` (**57**, the
    /// fixture's own content floor) and one column above it (**58**); then a stock terminal,
    /// the shell fixtures' 110, and two wide ones — 200 and a 400-column ultrawide, where the
    /// slack is larger than the whole rest of the table. They stay literals so the sweep reads
    /// as a ladder; the folds above are the recipe the next floor move follows.
    const STRETCH_WIDTHS: [usize; 7] = [53, 57, 58, 80, 110, 200, 400];

    /// The queue fixture stamped at content width `w`, with its `ops.io` lane renamed to
    /// `lane` — how the adversarial lane names (long, wide-CJK, one cell) are put through the
    /// whole fold → view → row path rather than only through the composer.
    fn queue_board_named(w: usize, lane: &str) -> DashboardModel {
        let mut m = queue_board();
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.io") {
            card.queue = lane.to_owned();
        }
        crate::model::testkit::drop_lane(&mut m, "ops.io");
        crate::model::testkit::set_lane(&mut m, lane, 1, 0, 0);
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
        // lane name, because the sink is `Usage`: the name column moves with the board, and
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
        let cols = queue_cols(52, UnicodeWidthStr::width("ops.gpu"), QUEUE_LANE_GLYPH);
        assert_eq!(
            cols,
            QueueCols {
                name: QUEUE_NAME_COL_MIN,
                usage: QUEUE_USAGE_MIN,
                lead: QUEUE_LANE_GLYPH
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
        // whose slot is taken, waited on, released and granted again. The section reads what
        // the daemon says the lanes hold into every frame, so each frame has to come out at
        // the screen's width whatever the counts read — a section that fitted its own content
        // would draw a short line into a full-width band and nothing else on the screen would
        // notice.
        // 97 is a fixed screen width off `STRETCH_WIDTHS`' ladder.
        const FIXED_SCREEN: usize = 97;
        let mut m = stretched_at(FIXED_SCREEN);
        // A second member for the one-wide `ops.io` lane, so its slot has someone to hand to.
        let mut backfill = CardModel::seed("shipping.io-backfill", "Every 5m", false);
        backfill.group = "shipping".to_owned();
        backfill.queue = "ops.io".to_owned();
        backfill.queue_capacity = Some(1);
        m.cards.push(backfill);
        let run = Duration::from_secs(42);
        // Each event beside the lane's held and waiting counts as the daemon's slot reads them
        // once it lands.
        let reel = [
            (
                ServiceEvent::RunStarted {
                    service: "shipping.io-sync".to_owned(),
                },
                (1, 0),
            ),
            (
                ServiceEvent::Queued {
                    service: "shipping.io-backfill".to_owned(),
                    queue: "ops.io".to_owned(),
                },
                (1, 1),
            ),
            // The handover gap: the slot is free and one member is still waiting at the door.
            (
                ServiceEvent::RunOk {
                    service: "shipping.io-sync".to_owned(),
                    elapsed: run,
                },
                (0, 1),
            ),
            (
                ServiceEvent::RunStarted {
                    service: "shipping.io-backfill".to_owned(),
                },
                (1, 0),
            ),
            (
                ServiceEvent::RunOk {
                    service: "shipping.io-backfill".to_owned(),
                    elapsed: run,
                },
                (0, 0),
            ),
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
        for (event, (held, waiting)) in reel {
            let step = format!("after {event:?}");
            m.apply(event, m.started);
            crate::model::testkit::set_lane(&mut m, "ops.io", 1, held, waiting);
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
                (queue_prefix_w(QUEUE_LANE_GLYPH) + widest).min(w - queue_floor_cols()),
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
            // …and on a real line every count begins at its own column's first cell — a
            // two-cell field would leave a one-digit one a column right of it.
            let (line, _, _) = queue_lane_line(cols, "ops.gpu", 3, 2, 1);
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
            let (a, b) = (
                queue_cols(narrow, widest, QUEUE_LANE_GLYPH),
                queue_cols(wide, widest, QUEUE_LANE_GLYPH),
            );
            assert_eq!(
                b.usage + b.name - (a.usage + a.name),
                wide - narrow,
                "{narrow} → {wide} cols: the slack went somewhere else"
            );
            if narrow >= queue_prefix_w(QUEUE_LANE_GLYPH) + widest + queue_floor_cols() {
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

        // The number column is headed `Capacity`, eight cells wide: at the section's floor
        // `Held` and `Waiting` open right after it; past the floor the `Usage` sink takes the
        // slack, so the bar widens and `Held` stays put. Pinned as absolute origins over the
        // fixture's widest lane, so a wider label fails each one.
        let lane = UnicodeWidthStr::width("ops.gpu");
        let floor = queue_cols(
            queue_prefix_w(QUEUE_LANE_GLYPH) + lane + queue_floor_cols(),
            lane,
            QUEUE_LANE_GLYPH,
        );
        assert_eq!(
            floor,
            QueueCols {
                name: 10,
                usage: 16,
                lead: QUEUE_LANE_GLYPH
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

        let wide = queue_cols(100, lane, QUEUE_LANE_GLYPH);
        assert_eq!(
            wide,
            QueueCols {
                name: 10,
                usage: 59,
                lead: QUEUE_LANE_GLYPH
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
        crate::model::testkit::drop_lane(&mut dropped, "ops.io");
        let mut added = stretched_at(w);
        let mut extra = CardModel::seed("ops.new-hand", "Every 5m", false);
        extra.group = "ops".to_owned();
        extra.queue = "ops.an-added-lane".to_owned();
        extra.queue_capacity = Some(4);
        added.cards.push(extra);
        crate::model::testkit::set_lane(&mut added, "ops.an-added-lane", 4, 0, 0);
        let mut renamed_service = stretched_at(w);
        for card in renamed_service
            .cards
            .iter_mut()
            .filter(|c| c.name == "lonely")
        {
            card.name = "a-service-name-far-longer-than-every-lane-name-on-this-board".to_owned();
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
        // column **is** the content fit — equal to it at every width, not
        // merely no smaller — while `Usage` never drops below its own floor and sits exactly on
        // it at and below the board's own content floor. There the composed header and every
        // composed lane line are byte-identical to the unstretched ones, elisions included, so
        // the narrow end of the section is the content fit's own picture — asserted as a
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
            (queue_prefix_w(QUEUE_LANE_GLYPH) + widest)
                .clamp(QUEUE_NAME_COL_MIN, cap.max(QUEUE_NAME_COL_MIN))
        };
        for lane in ADVERSARIAL_LANES {
            let m = queue_board_named(0, lane);
            let widest = m
                .queue_lanes()
                .iter()
                .map(|l| UnicodeWidthStr::width(l.lane))
                .max()
                .expect("the fixture's lanes");
            let floor = queue_prefix_w(QUEUE_LANE_GLYPH) + widest + queue_floor_cols();
            for w in 0..=400 {
                let before = content_fit_name_col(&m, w);
                let cols = queue_cols(w, widest, QUEUE_LANE_GLYPH);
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
                    lead: QUEUE_LANE_GLYPH,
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
        // Both runs are **fitted to the field** and share one `Usage` cell — the bar,
        // the fence, the pips, with the bare count under `Waiting`. Over the bar's every regime
        // crossed with the pip field's: nobody waiting draws neither fence nor pip, one waiter
        // one pip, nine waiters nine pips, and a run the field cannot hold whole ends in a `+N`
        // naming exactly what it did not draw.
        let cols = QueueCols {
            name: 12,
            usage: QUEUE_USAGE_MIN,
            lead: QUEUE_LANE_GLYPH,
        };
        let cells = |capacity: u32, held: usize, waiting: usize, col: QueueColumn| {
            let (line, _, _) = queue_lane_line(cols, "ops.gpu", capacity, held, waiting);
            queue_cell(&line, cols, col).trim_end().to_owned()
        };
        // The fold itself: all of them when they fit, as many as fit beside their own count
        // when they do not — and nothing at all where there is neither capacity nor a holder
        // to picture.
        assert_eq!(queue_bar_cells(32, 0, 40), (32, None));
        assert_eq!(queue_bar_cells(32, 0, 32), (32, None));
        assert_eq!(queue_bar_cells(32, 0, 8), (4, Some(28)));
        assert_eq!(queue_bar_cells(0, 0, 8), (0, None));
        // …and the holders are the other half of the target: a lane draining a narrow targets
        // what it **holds**, so its bar cannot come back shorter than the `Held` cell. A capacity
        // of `0` is no carve-out: a holder is all it takes to draw a bar there too.
        assert_eq!(queue_bar_cells(1, 2, 8), (2, None));
        assert_eq!(queue_bar_cells(0, 1, 8), (1, None));
        // An over-hold past the field is cut like any other run, never dropped: five cells and
        // the seven it could not draw.
        assert_eq!(queue_bar_cells(1, 12, 8), (5, Some(7)));
        // The mark's own width is part of the fit, so the scan is down from the budget and not
        // a subtraction: at 4 cells one glyph and ` +8` fit exactly, at 3 nothing does — and a
        // budget too small for a glyph beside its mark draws **nothing**, never a bare mark.
        assert_eq!(queue_bar_cells(9, 0, 4), (1, Some(8)));
        assert_eq!(queue_bar_cells(9, 0, 3), (0, None));
        assert_eq!(queue_bar_cells(9, 0, 0), (0, None));
        // A skewed wire number is bounded by the budget instead of becoming a cell count.
        let (drawn, hidden) = queue_bar_cells(u32::MAX, 0, 40);
        assert!(drawn <= 40, "a skewed capacity drew {drawn} cells");
        assert_eq!(drawn + hidden.unwrap_or(0), u32::MAX as usize);
        for (capacity, held, want) in [
            (1, 0usize, "▯"),
            (3, 2, "▮▮▯"),
            (8, 8, "▮▮▮▮▮▮▮▮"),
            // A lane still **draining a narrow** holds more runs than its new capacity: the
            // bar grows past the capacity rather than clamping to it, so its solid run is the
            // `Held` count and the two can never disagree.
            (2, 4, "▮▮▮▮"),
            // The same at a capacity of `0`: a paused lane's still-running run draws what it
            // holds.
            (0, 1, "▮"),
            // Past what this field holds the bar is cut, not dropped: four cells and the
            // twenty-eight it could not draw. At the section's floor that costs the bar half
            // its cells — accepted, the exact number stands two columns right.
            (12, 0, "▯▯▯▯▯ +7"),
            (32, 3, "▮▮▮▯ +28"),
            // A paused lane holding nothing, with nobody waiting either: the column is still
            // there, blank — no door standing on its own.
            (0, 0, ""),
        ] {
            assert_eq!(
                cells(capacity, held, 0, QueueColumn::Usage),
                want,
                "the bar for ({capacity}, {held})"
            );
        }
        // The pips ride in the same cell, behind the bar's own door — so where they start is
        // where the row's own capacity put the bar's last cell, and they count for as far as the
        // field reaches. (The lane is full throughout, so nobody waiting is the bare
        // `▮`: no fence, no pips, and no trailing space either.)
        for (capacity, held, waiting, want) in [
            (1, 1usize, 0usize, "▮"),
            (1, 1, 1, "▮ ╎ ∙"),
            (1, 1, QUEUE_WAIT_MAX, "▮ ╎ ∙∙∙∙"),
            // Past four pips the dots simply keep counting, as far as the field goes.
            (1, 1, QUEUE_WAIT_MAX + 1, "▮ ╎ ∙∙∙∙∙"),
            (1, 1, 9, "▮ ╎ ∙∙∙∙∙∙∙∙∙"),
            (1, 1, 12, "▮ ╎ ∙∙∙∙∙∙∙∙∙∙∙∙"),
            // …and past the field, the run ends in the count it could not draw.
            (1, 1, 13, "▮ ╎ ∙∙∙∙∙∙∙∙∙ +4"),
            (1, 1, 40, "▮ ╎ ∙∙∙∙∙∙∙∙ +32"),
            // Both runs cut in the **same** row: the fence is what keeps the two counts from
            // reading as one run.
            (12, 1, 40, "▮▯▯▯▯ +7 ╎ ∙ +39"),
            // A lane with neither capacity nor a holder has no bar for the door to stand after,
            // so it **opens** the field with it — `╎ `, no leading space — and stacks its
            // waiters behind it. The door is what says those dots are not bar cells.
            (0, 0, 5, "╎ ∙∙∙∙∙"),
            // …and the run is fitted like any other: the two-cell door leaves 14 of the
            // floor's 16, so a queue past that ends in the count it could not draw. This one is
            // the budget's own guard — under a three-cell door it would read
            // `╎ ∙∙∙∙∙∙∙∙ +992`.
            (0, 0, 1_000, "╎ ∙∙∙∙∙∙∙∙∙ +991"),
            // One holder is all it takes to put a bar back under it, and the door moves to its
            // after-bar spelling — three cells, so the pips lose one to it.
            (0, 1, 5, "▮ ╎ ∙∙∙∙∙"),
            (0, 1, 1_000, "▮ ╎ ∙∙∙∙∙∙∙ +993"),
        ] {
            assert_eq!(
                cells(capacity, held, waiting, QueueColumn::Usage),
                want,
                "the wait for ({capacity}, held {held}, {waiting})"
            );
        }
        // Stated once rather than sampled: the bar's solid run **is** the `Held` cell,
        // over the bar's regimes crossed with the queue's, at the floor and one cell either
        // side of it. Read off the range the composer handed down and against the cell it
        // composed three columns right — never scanned for a glyph. The one case it does not
        // cover is a bar the field had to cut, whose run is what fit beside its own `+N`; the
        // guard is the bar's **budget**, the field less its door and the pips' floor.
        for usage in [QUEUE_USAGE_MIN - 1, QUEUE_USAGE_MIN, QUEUE_USAGE_MIN + 1] {
            let cols = QueueCols {
                name: 12,
                usage,
                lead: QUEUE_LANE_GLYPH,
            };
            let bar_budget = usage - (QUEUE_FENCE_W + QUEUE_WAIT_CELLS);
            for capacity in [0, 1, 2, 8, 32] {
                for held in [0usize, 1, 2, 5, 40] {
                    for waiting in [0, 1, 9, 1_000] {
                        let (line, _, r) =
                            queue_lane_line(cols, "ops.gpu", capacity, held, waiting);
                        let solid = line[r.held.clone()].chars().count();
                        assert!(
                            solid <= held,
                            "({capacity}, held {held}, waiting {waiting}) drew {solid} \
                             solid cells for {held} holders: {line:?}"
                        );
                        // What the bar fits is `max(capacity, held)` cells; a target past the
                        // budget is the cut case, pinned by its own arms above.
                        let target = usize::try_from(capacity).unwrap_or(usize::MAX).max(held);
                        if target <= bar_budget {
                            assert_eq!(
                                solid.to_string(),
                                queue_number(&line, cols, QueueColumn::Held),
                                "({capacity}, held {held}, waiting {waiting}) at {usage} \
                                 cells: the bar and the count disagree: {line:?}"
                            );
                        }
                    }
                }
            }
        }
        // The invariant no single golden samples: the field never outgrows its column,
        // however both runs were cut. Swept over the bar's regimes crossed with the queue's,
        // at the floor and one cell either side of it.
        for usage in [QUEUE_USAGE_MIN - 1, QUEUE_USAGE_MIN, QUEUE_USAGE_MIN + 1] {
            let cols = QueueCols {
                name: 12,
                usage,
                lead: QUEUE_LANE_GLYPH,
            };
            for capacity in [0, 1, 8, 12, 32] {
                for waiting in [0, 1, 4, 9, 40, 1_000] {
                    let (line, _, r) = queue_lane_line(cols, "ops.gpu", capacity, 2, waiting);
                    let field = UnicodeWidthStr::width(&line[r.held.start..r.waiting.end]);
                    assert!(
                        field <= usage,
                        "({capacity}, waiting {waiting}) outgrew a {usage}-cell field"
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
            lead: QUEUE_LANE_GLYPH,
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
        for capacity in [0, 1, 12, 32] {
            for waiting in [0, 1, 5, 20, 1_000] {
                let (line, _, _) = queue_lane_line(floor, "ops.gpu", capacity, 1, waiting);
                assert_eq!(
                    UnicodeWidthStr::width(queue_cell(&line, floor, QueueColumn::Usage).as_str()),
                    floor.usage,
                    "({capacity}, waiting {waiting}) left a field that is not its column wide: {line:?}"
                );
            }
        }
        // The other half, the stability the reserved bar budget buys: the queue behind a lane
        // moves on every frame a run is queued or admitted, and none of that redraws the bar.
        let bar_of = |waiting: usize| {
            let (line, _, r) = queue_lane_line(cols, "ops.gpu", 12, 3, waiting);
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
            (1, 0usize, "0"),
            (1, 1, "1"),
            (1, QUEUE_WAIT_MAX + 1, "5"),
            (1, 9, "9"),
            (12, 3, "3"),
            (32, 17, "17"),
            (0, 5, "5"),
        ] {
            assert_eq!(
                cells(capacity, 1, waiting, QueueColumn::Waiting),
                want,
                "the count for ({capacity}, {waiting})"
            );
        }
        // A count wider than the `Waiting` label outgrows its own column and widens its **own**
        // row's tail — the section's one deliberate exception, so it is read off the line's
        // end, not its column. `Waiting` is the last column, so nothing stands right of it.
        let (long, _, _) = queue_lane_line(cols, "ops.gpu", 8, 8, 128);
        assert!(long.ends_with("128"), "{long:?}");

        // At the other end of the sink: given the room, the widest lane afkd will take
        // (`MAX_QUEUE_CAPACITY`) draws **one cell per unit of capacity** and no mark at all, never
        // an empty field. Its five held cells lead, and the pips behind the fence count a
        // forty-deep queue out in full.
        let cols = QueueCols {
            name: 11,
            usage: 32 + QUEUE_FENCE_W + 40,
            lead: QUEUE_LANE_GLYPH,
        };
        let (line, _, usage) = queue_lane_line(cols, "bulk", 32, 5, 40);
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
        // paused at `0` holding nothing paints no bar but keeps the column, reads `0` under
        // `Capacity`, and still opens the field with the lead door and stacks its waiters behind
        // it; and one nobody waits on leaves the field exactly blank. The lines are pinned whole.
        let cols = QueueCols {
            name: 10,
            usage: QUEUE_USAGE_MIN,
            lead: QUEUE_LANE_GLYPH,
        };
        let (draining, _, _) = queue_lane_line(cols, "ops.gpu", 2, 4, 1);
        assert_eq!(
            draining,
            "🧵 ops.gpu   ▮▮▮▮ ╎ ∙           2          4      1"
        );
        // Paused at `0` and still holding one: the run is visible on the row, and the
        // three-cell door after it is what says the pips are not bar cells.
        let (held_paused, _, _) = queue_lane_line(cols, "ops.gpu", 0, 1, 5);
        assert_eq!(
            held_paused,
            "🧵 ops.gpu   ▮ ╎ ∙∙∙∙∙          0          1      5"
        );
        // A capacity of zero, with five waiting on it: the number is the capacity, the `Usage`
        // field is the door and five pips with nothing inside it, and `Waiting` still carries the
        // whole count.
        let (zero, _, _) = queue_lane_line(cols, "ops.gpu", 0, 0, 5);
        assert_eq!(zero, "🧵 ops.gpu   ╎ ∙∙∙∙∙            0          0      5");
        assert_eq!(
            queue_number(&zero, cols, QueueColumn::Capacity),
            "0",
            "a paused lane reads its capacity `0`"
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
        let (idle, _, _) = queue_lane_line(cols, "ops.gpu", 0, 0, 0);
        assert_eq!(idle, "🧵 ops.gpu                      0          0      0");
        assert_eq!(
            queue_cell(&idle, cols, QueueColumn::Usage).trim_end(),
            "",
            "a bar-less lane nobody waits on paints an exactly blank field"
        );
    }

    #[test]
    fn a_lane_lines_capacity_ranges_address_its_glyph_runs() {
        // The data half, pure: the four ranges `queue_lane_line` composes slice exactly the held
        // cells, the free cells (its own `+N` included), the fence and the pips (ditto) out of the
        // line it composed them against — never a `find('▮')` on the rendered text, which a lane
        // name spelling a bar glyph would fool. The expectations are **built** from the constants
        // and the case's own numbers, so a re-typed literal cannot agree with a wrong composition.
        // The lead and the two counts are sliced the same way, behind either lead glyph.
        for lane_lead in [QUEUE_LANE_GLYPH, QUEUE_LANE_GLYPH_NIGHT] {
            let cols = QueueCols {
                name: queue_prefix_w(lane_lead) + UnicodeWidthStr::width("監視サービス"),
                usage: QUEUE_USAGE_MIN,
                lead: lane_lead,
            };
            lane_line_ranges_slice_their_runs(cols);
        }
    }

    /// One leg of [`a_lane_lines_capacity_ranges_address_its_glyph_runs`], over `cols`.
    fn lane_line_ranges_slice_their_runs(cols: QueueCols) {
        let run = |glyph: char, n: usize| -> String { std::iter::repeat_n(glyph, n).collect() };
        let fence = QUEUE_FENCE.to_owned();
        let lead = QUEUE_FENCE_LEAD.to_owned();
        let none = String::new();
        // A wide-CJK lane name rides every case, so the offsets are checked past a multi-byte,
        // double-width prefix — the exact input a byte-counted `find` gets wrong.
        for lane in ["ops.gpu", "監視サービス"] {
            for (capacity, held, waiting, want_held, want_free, want_fence, want_pips) in [
                // The stock lane: two held, one free, one waiting.
                (
                    3,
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
                    2,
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
                    1,
                    12,
                    1,
                    5,
                    queue_overflow_mark(7),
                    fence.clone(),
                    run(QUEUE_PIP_WAITING, 1),
                ),
                // …and a lane paused at `0` with one run still in flight: one held cell, and
                // the **after-bar** door rather than the field-leading one.
                (
                    0,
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
                    QUEUE_BAR_MAX as u32 + 4,
                    1,
                    0,
                    1,
                    format!("{}{}", run(QUEUE_CELL_FREE, 4), queue_overflow_mark(7)),
                    none.clone(),
                    none.clone(),
                ),
                // Pips past the field: that `+N` rides the **waiting** run instead.
                (
                    4,
                    1,
                    20,
                    1,
                    run(QUEUE_CELL_FREE, 3),
                    fence.clone(),
                    format!("{}{}", run(QUEUE_PIP_WAITING, 5), queue_overflow_mark(15)),
                ),
                // Both cut in the same row: two marks, one to a run, with the door between them.
                (
                    QUEUE_BAR_MAX as u32 + 4,
                    1,
                    40,
                    1,
                    format!("{}{}", run(QUEUE_CELL_FREE, 4), queue_overflow_mark(7)),
                    fence.clone(),
                    format!("{}{}", run(QUEUE_PIP_WAITING, 1), queue_overflow_mark(39)),
                ),
                // Nobody waiting: no fence, and the pips run is empty at the bar's own end.
                (
                    3,
                    0,
                    0,
                    0,
                    run(QUEUE_CELL_FREE, 3),
                    none.clone(),
                    none.clone(),
                ),
                // A paused lane holding nothing, **with** waiters: `held` and `free` stay empty,
                // the door opens the field with its field-leading spelling, and the pips follow
                // it.
                (
                    0,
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
                    0,
                    0,
                    20,
                    0,
                    none.clone(),
                    lead.clone(),
                    format!("{}{}", run(QUEUE_PIP_WAITING, 11), queue_overflow_mark(9)),
                ),
            ] {
                let (line, _, usage) = queue_lane_line(cols, lane, capacity, held, waiting);
                let at = format!(
                    "{lane} behind {:?} ({capacity}, held {held}, waiting {waiting})",
                    cols.lead
                );
                assert_eq!(
                    &line[usage.lead.clone()],
                    cols.lead.to_string(),
                    "{at}: the lead: {line:?}"
                );
                assert_eq!(
                    (
                        &line[usage.held_count.clone()],
                        &line[usage.waiting_count.clone()]
                    ),
                    (held.to_string().as_str(), waiting.to_string().as_str()),
                    "{at}: the counts: {line:?}"
                );
                // The counts stand right of the field, in order, so the shell's partition can
                // hue them after the runs.
                assert!(
                    usage.lead.end <= usage.held.start
                        && usage.waiting.end <= usage.held_count.start
                        && usage.held_count.end <= usage.waiting_count.start,
                    "{at}: the lead or the counts are out of order: {usage:?}"
                );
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
        let (drawn, _, bar) = queue_lane_line(cols, "ops.gpu", 3, 2, 1);
        let (line, _, usage) = queue_lane_line(cols, "ops.gpu", 0, 0, 0);
        let at = bar.held.start;
        assert_eq!(
            (
                usage.held.clone(),
                usage.free.clone(),
                usage.fence.clone(),
                usage.waiting.clone()
            ),
            (at..at, at..at, at..at, at..at),
            "a bar-less lane's runs left the field's offset: {line:?} vs {drawn:?}"
        );
        // …and with waiters only its two **bar** runs do: the door opens the field at that
        // same offset and the pips stand behind it.
        let (line, _, usage) = queue_lane_line(cols, "ops.gpu", 0, 0, 5);
        assert_eq!(
            (usage.held.clone(), usage.free.clone()),
            (at..at, at..at),
            "a bar-less lane drew a bar run: {line:?}"
        );
        assert_eq!(
            usage.fence.start, at,
            "the door did not open the field: {line:?}"
        );
        assert!(
            !usage.fence.is_empty() && !usage.waiting.is_empty(),
            "the door or the pips went missing: {line:?}"
        );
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
                lead: QUEUE_LANE_GLYPH,
            };
            let squeezed = QueueCols {
                name: QUEUE_NAME_COL_MIN,
                usage: QUEUE_USAGE_MIN,
                lead: QUEUE_LANE_GLYPH,
            };
            let (wide, _, _) = queue_lane_line(roomy, lane, 3, 2, 1);
            let (tight, name, _) = queue_lane_line(squeezed, lane, 3, 2, 1);
            let cell = queue_cell(&tight, squeezed, QueueColumn::Queue)
                .trim_end()
                .to_owned();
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
            lead: QUEUE_LANE_GLYPH,
        };
        let (wide, _, _) = queue_lane_line(cols, "監視サービス", 3, 2, 1);
        let (ascii, _, _) = queue_lane_line(cols, "abcdefghijkl", 3, 2, 1);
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
        let m = queue_board();
        assert_eq!(m.list_content_width(), 0);
        assert_eq!(
            cols_of(&m),
            QueueCols {
                name: QUEUE_NAME_COL_MIN,
                usage: QUEUE_USAGE_MIN,
                lead: QUEUE_LANE_GLYPH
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
        // The pip and the **stopped-service icon** are different glyphs: the icon keeps its
        // small square and its VS16, so a search-and-replace aimed at the pip that also hit
        // the icon would be caught here rather than on an operator's board.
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
            queue_prefix_w(QUEUE_LANE_GLYPH),
            UnicodeWidthStr::width(format!("{QUEUE_LANE_GLYPH} ").as_str())
        );
    }

    #[test]
    fn the_night_glyphs_measure_one_cell() {
        // The night twin of the icons' width class: at 24-bit the row marks and the lane lead
        // are one-cell text, a single `char` with no VS16, so the name column moves exactly
        // one cell left and no wide-glyph pin is needed. `◇`, `◆` and `≡` are East Asian
        // Ambiguous, which `unicode-width` and the layout both measure one, as they do `●`.
        let marks = [
            Mark::Parked,
            Mark::Executing,
            Mark::Troubled,
            Mark::ExecutingTroubled,
            Mark::Stopped,
        ];
        for mark in marks {
            let text = mark.text();
            assert_eq!(UnicodeWidthStr::width(text), 1, "{mark:?}: {text:?}");
            assert_eq!(text.chars().count(), 1, "{mark:?}: one char, no VS16");
            assert_eq!(
                UnicodeWidthStr::width(mark.emoji()),
                2,
                "{mark:?}: its emoji twin is two cells"
            );
        }
        assert_eq!(
            UnicodeWidthStr::width(QUEUE_LANE_GLYPH_NIGHT.to_string().as_str()),
            1,
            "{QUEUE_LANE_GLYPH_NIGHT:?} is one cell"
        );
        assert_eq!(
            queue_prefix_w(QUEUE_LANE_GLYPH_NIGHT),
            UnicodeWidthStr::width(format!("{QUEUE_LANE_GLYPH_NIGHT} ").as_str())
        );
        assert_eq!(
            queue_prefix_w(QUEUE_LANE_GLYPH) - queue_prefix_w(QUEUE_LANE_GLYPH_NIGHT),
            1,
            "the night lead is one cell narrower than the spool"
        );
        // The chip's round caps are Private Use, so Ambiguous too: one cell each, the width of
        // the square end that stands in for them.
        for cap in [CHIP_LEFT_CAP, CHIP_RIGHT_CAP, CHIP_SQUARE_CAP] {
            assert_eq!(UnicodeWidthStr::width(cap), 1, "{cap:?} is one cell");
            assert_eq!(cap.chars().count(), 1, "{cap:?} is one char");
        }
    }

    #[test]
    fn a_night_lane_leads_with_its_one_cell_glyph() {
        // At 24-bit a lane line leads with `≡ `, and the section's name column fits that
        // narrower prefix plus the widest lane, so each lane's name sits two cells in and its
        // `Usage` field starts one cell left of the 🧵 board's. The header is laid on the same
        // columns. Below 24-bit nothing moves.
        for mut m in [stamped_queue_board(), stretched_queue_board()] {
            let width = m.list_content_width();
            let lanes = |m: &DashboardModel| -> Vec<Row> {
                view(m, m.started)
                    .rows
                    .into_iter()
                    .filter(|r| matches!(r.kind, RowKind::QueuesHeader | RowKind::Queue { .. }))
                    .collect()
            };
            let day = lanes(&m);
            m.set_depth(Palette::Rgb);
            let night = lanes(&m);
            assert_eq!(day.len(), night.len(), "at {width}: the same rows");
            assert!(night.len() > 1, "at {width}: the section draws its lanes");
            let cols = queue_cols(width, widest_lane(&m), QUEUE_LANE_GLYPH_NIGHT);
            assert_eq!(
                cols.name,
                queue_prefix_w(QUEUE_LANE_GLYPH_NIGHT) + widest_lane(&m),
                "at {width}: the name column fits the night prefix"
            );
            assert_eq!(
                night[0].service,
                queue_header_line(cols),
                "at {width}: the header"
            );
            let field_col = |row: &Row| match &row.kind {
                RowKind::Queue { usage, .. } => {
                    UnicodeWidthStr::width(&row.service[..usage.held.start])
                }
                other => panic!("not a lane: {other:?}"),
            };
            for (day, night) in day.iter().zip(&night).skip(1) {
                let at = format!("{} at {width}", night.name);
                assert!(
                    day.service.starts_with(&format!("{QUEUE_LANE_GLYPH} ")),
                    "{at}: below 24-bit the spool leads"
                );
                assert!(
                    night
                        .service
                        .starts_with(&format!("{QUEUE_LANE_GLYPH_NIGHT} ")),
                    "{at}: at 24-bit `≡` leads"
                );
                assert_eq!(
                    UnicodeWidthStr::width(&night.service[..night.name_range.start]),
                    2,
                    "{at}: the name sits two cells in"
                );
                assert_eq!(
                    field_col(day) - field_col(night),
                    1,
                    "{at}: the field moves one cell left"
                );
            }
        }
    }

    #[test]
    fn a_lane_row_puts_exactly_one_space_between_its_lead_and_its_name() {
        // The lane-side twin of `a_marked_row_puts_the_separator_left_of_the_marker`: read
        // the prefix off the **composed bytes** rather than rebuilding it from the same
        // `format!` the code used, so a stray pad cannot pass as the separator. Over the lane
        // names that actually break things — a bare word, a package-qualified name, a CJK-wide one
        // whose cells outrun its chars, and one long enough that `truncate_width` elides it
        // into the narrow column.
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
                    lead: QUEUE_LANE_GLYPH,
                };
                let (line, name_range, _) = queue_lane_line(cols, lane, 3, 2, 1);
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
                    queue_prefix_w(QUEUE_LANE_GLYPH),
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
        // lane lead to that family, and both of them to `queue_prefix_w(QUEUE_LANE_GLYPH)`,
        // which is what stops them drifting apart.
        //
        // The lead is read off a **composed** lane line, not respelled from the same
        // `format!` production uses.
        let cols = QueueCols {
            name: 40,
            usage: QUEUE_USAGE_MIN,
            lead: QUEUE_LANE_GLYPH,
        };
        let (line, name_range, _) = queue_lane_line(cols, "ops.gpu", 3, 2, 1);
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
        assert_eq!(
            UnicodeWidthStr::width(lead),
            queue_prefix_w(QUEUE_LANE_GLYPH)
        );
    }

    #[test]
    fn widening_one_lane_moves_no_cell_on_another() {
        // At the **section** level, over the adversarial fixture: a
        // `QueueCapacity` broadcast takes the widest lane from 3 to 8, and every cell of the
        // other two lanes is byte-identical afterwards. A fold over the section's widest bar
        // would move every other lane's prose five columns right.
        let mut m = stamped_queue_board();
        let before = queue_cells(&view(&m, m.started));
        assert_eq!(before.len(), 3, "the fixture's three lanes");
        m.apply(
            ServiceEvent::QueueCapacity {
                queue: "ops.gpu".to_owned(),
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
                service: "shipping.io-sync".to_owned(),
                queue: "ops.io".to_owned(),
            },
            m.started,
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "ops.gpu-thumb".to_owned(),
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
        // The footer half: a lane row's footer advertises exactly what works there — the two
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
            Some(&("h narrow".to_owned(), true)),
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

        // The drain half, under ADR-0026's 2026-10-07 amendment: a quit serves a lane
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
