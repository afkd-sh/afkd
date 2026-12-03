//! The only effectful module: the `ratatui`/`crossterm` terminal shell. It owns raw mode
//! (an RAII guard that restores the terminal on drop, during a panic unwind too), the
//! redraw, and keypresses translated to a [`Control`], and holds no domain logic. Every
//! fallible call maps to an [`io::Result`]. `crossterm` is reached only through
//! `ratatui::crossterm`, so it is the one version `ratatui` resolved.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Stdout, Write};
use std::num::NonZeroU16;
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use afkd_engine::logclock::{LogClock, StampTime};
use afkd_lang::{KeyChord, KeyToken, Keymap, NamedKey, Scope};
// `CellWidth` is a trait, in scope for `cell.cell_width()`; the buffer `Cell` is not
// imported, since `ratatui::widgets::Cell` owns that name.
use ratatui::buffer::{CellDiffOption, CellWidth};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::crossterm::{cursor, execute};
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Padding, Paragraph, Row as TableRow, Table, TableState,
};
use ratatui::{backend::CrosstermBackend, Terminal};
use unicode_width::UnicodeWidthStr;

use crate::help::help_lines;
use crate::infoview::{
    info_view, wrap_about, InfoView, Row as InfoRow, Section as InfoSection, ABOUT_HEADER,
};
use crate::keys::{self, act, Keys};
use crate::layout::{
    self, card_mark, list_view, plan_header, Align, Column, HeaderPlan, ListView, LoadLane,
    LoadPart, LoadSpan, Mark, Row, RowKind, UsageRanges, COLUMN_ORDER, TREE_BODY_BAR,
    TREE_CONNECTOR_LAST, TREE_CONNECTOR_MID,
};
use crate::legend::{self, BadgeEnds, Hint, ListFooter};
use crate::logview::{log_view, LogView};
use crate::model::{Badge, ConfirmVerb, DashboardModel, Pane, RunState, UiIntent};
use crate::notice::Verb;
use crate::palette::{self, Hue, Palette, Tone};
use crate::reply::{self, Owed};
use crate::scrollbar::Scrollbar;
use crate::tracetree::NodeStatus;
use crate::treeview::{
    self, body_gutter, gutter, more_text, status_glyph, BodyKind, BodyRow, TreeRow, TreeView,
    TreeVisibleRow,
};

/// A control the user asked of the shell, handed back to the app. The shell emits them
/// neutrally, knowing no engine control type; the app resolves the selected service and
/// translates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// `q` or Ctrl-C: quit gracefully. The dashboard keeps rendering the drain.
    Quit,
    /// `s`: start the selected service.
    StartSelected,
    /// `x`: stop the selected service.
    StopSelected,
    /// `t`: force one run of the selected idle service, whatever its trigger.
    RunSelected,
    /// `Ctrl-R`: reload the config.
    Reload,
    /// `r`: restart the selected service: a running one onto the current config, an orphan
    /// dropped, a stopped one started.
    RestartSelected,
    /// The force emit, synthesized in dispatch when the confirm modal accepts a force: the
    /// app re-gates the captured `Stopping` targets and forces each survivor.
    ForceConfirmed,
    /// The confirm modal's `y`: the app synthesizes the emit control for the captured verb.
    ConfirmAccepted,
    /// The confirm modal's `n`/`Esc`: nothing reaches the wire.
    ConfirmCancelled,
    /// `+`: widen the selected service's queue lane by one, sent as an absolute capacity.
    QueueWiden,
    /// `-`: narrow the selected service's queue lane by one. Narrowing never stops an
    /// in-flight run; the lane admits nobody new until it is under capacity.
    QueueNarrow,
    /// A pure selection/filter intent the caller applies to the model.
    Intent(UiIntent),
    /// The terminal changed shape: repaint with the new geometry, touching neither the model
    /// nor the wire.
    Redraw,
    /// No actionable control this tick.
    Continue,
}

/// Whether a draining daemon refuses `control`, read off the same table the footer hides
/// keys by, so the hidden keys are exactly the refused ones.
pub fn quitting_refuses(control: &Control) -> bool {
    control_action(control).is_some_and(keys::refused_while_quitting)
}

/// The keymap action a [`Control`] is advertised as. `ForceConfirmed` shares
/// `service_stop`'s: the force is the second press of that key.
fn control_action(control: &Control) -> Option<keys::Action> {
    match control {
        Control::StartSelected => Some(act::LIST_START),
        Control::StopSelected | Control::ForceConfirmed => Some(act::LIST_STOP),
        Control::RunSelected => Some(act::LIST_RUN),
        Control::RestartSelected => Some(act::LIST_RESTART),
        Control::QueueWiden => Some(act::LIST_QUEUE_WIDEN),
        Control::QueueNarrow => Some(act::LIST_QUEUE_NARROW),
        Control::Reload => Some(act::RELOAD),
        Control::Quit
        | Control::ConfirmAccepted
        | Control::ConfirmCancelled
        | Control::Intent(_)
        | Control::Redraw
        | Control::Continue => None,
    }
}

/// Best-effort restore of the terminal: show the cursor, leave the alternate screen and
/// raw mode. Idempotent and never panics, so both the guard's drop and the panic hook run it.
fn restore_terminal() {
    let mut out = io::stdout();
    let _ = execute!(out, cursor::Show, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

/// The OSC 11 query, which asks the terminal for its background colour.
const BACKGROUND_QUERY: &[u8] = b"\x1b]11;?\x1b\\";

/// The DA1 query, which every terminal answers, after its answer to any query before it. Sent
/// after [`BACKGROUND_QUERY`], its reply ends what the terminal has to say: a terminal that
/// reports its background has done so by then, and one that does not has said so.
const DEVICE_ATTRIBUTES_QUERY: &[u8] = b"\x1b[c";

/// How long top waits for the terminal to answer [`BACKGROUND_QUERY`] and
/// [`DEVICE_ATTRIBUTES_QUERY`].
const BACKGROUND_WAIT: Duration = Duration::from_millis(100);

/// Writes [`BACKGROUND_QUERY`] and [`DEVICE_ATTRIBUTES_QUERY`] to `output` and reads `input`
/// until it holds the DA1 reply or `wait` has passed since the write. It reads one byte at a
/// time once `poll` says one is ready, so nothing typed after the DA1 reply is taken from the
/// event reader. Returns the bytes read, which the palette parses (an unterminated or garbled
/// reply included), or `None` when the write fails or nothing arrived; and what the terminal
/// still owes, which [`Shell::poll_control`] drops when it comes late.
fn query_background<R: Read + AsFd, W: Write>(
    mut input: R,
    mut output: W,
    wait: Duration,
) -> (Option<Vec<u8>>, Owed) {
    let asked = output
        .write_all(BACKGROUND_QUERY)
        .and_then(|()| output.write_all(DEVICE_ATTRIBUTES_QUERY))
        .and_then(|()| output.flush());
    if asked.is_err() {
        return (None, Owed::nothing());
    }
    let deadline = Instant::now() + wait;
    let mut buf = Vec::new();
    let mut owed = Owed::new();
    while !owed.is_done() {
        let left = deadline.saturating_duration_since(Instant::now());
        // Rounded up, so a sub-millisecond remainder still waits rather than spins.
        let timeout = i32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
        if timeout == 0 {
            break;
        }
        let mut fd = libc::pollfd {
            fd: input.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` is one live `pollfd`, so `nfds` is 1, and its descriptor stays open
        // for the call because `input` borrows or owns it.
        let ready = unsafe { libc::poll(&raw mut fd, 1, timeout) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            break;
        }
        let mut byte = [0u8];
        match input.read(&mut byte) {
            Ok(1) => {
                buf.push(byte[0]);
                owed.read_skipping(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // End of input or a read error: no more reply will come.
            _ => break,
        }
    }
    ((!buf.is_empty()).then_some(buf), owed)
}

/// Asks the terminal on stdin and stdout for its background, waiting at most
/// [`BACKGROUND_WAIT`], and says what it still owes. Stdin, because the event reader reads it
/// when it is a terminal; when it is not, nothing is asked and nothing is owed. The read goes
/// through a duplicate of stdin's descriptor, so no buffer holds input past the replies.
fn ask_background() -> (Option<Vec<u8>>, Owed) {
    // coverage: effectful (the real terminal's stdin); e2e covers it in crates/cli/tests.
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return (None, Owed::nothing());
    }
    let Ok(fd) = stdin.as_fd().try_clone_to_owned() else {
        return (None, Owed::nothing());
    };
    query_background(File::from(fd), io::stdout(), BACKGROUND_WAIT)
}

/// An RAII guard: raw mode and the alternate screen on creation, restored on drop.
struct TermGuard;

impl TermGuard {
    /// Enters raw mode, reads the terminal's ground for `depth` ([`Palette::for_background`])
    /// and then enters the alternate screen, returning the guard, the depth to paint at and
    /// what the terminal still owes of its replies. Raw mode comes first, so the replies are
    /// neither echoed nor held for a line.
    fn enter(depth: Palette) -> io::Result<(Self, Palette, Owed)> {
        enable_raw_mode()?;
        // A depth that does not ask owes nothing.
        let mut owed = Owed::nothing();
        let palette = depth.for_background(|| {
            let (reply, left) = ask_background();
            owed = left;
            reply
        });
        let mut out = io::stdout();
        if let Err(e) = execute!(out, EnterAlternateScreen, cursor::Hide) {
            // Roll back raw mode, so a failure does not leave the terminal half-configured.
            let _ = disable_raw_mode();
            return Err(e);
        }
        Ok((Self, palette, owed))
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Whether the panic hook should stand down: the panicking thread is recovering its own
/// panic (a trigger catching a unit panic to keep polling), so the session is still live and
/// restoring would drop out of the alternate screen mid-dashboard.
fn panic_hook_stands_down() -> bool {
    afkd_engine::recover::recovering()
}

/// An RAII guard installing a panic hook that restores the terminal before the previous hook
/// prints, so a panic's message lands on the primary screen rather than on the alternate one
/// the unwind wipes. The hook is process-global and stands down for recovered panics. The
/// previous hook is moved into the new one, so drop reinstalls the default instead; the
/// session owns and ends the process, so nothing observes that.
struct PanicGuard;

impl PanicGuard {
    /// Installs the hook, moving the previous one into it.
    fn install() -> Self {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // A recovered panic: the session is still live.
            if panic_hook_stands_down() {
                return;
            }
            // First, so the previous hook prints on the primary screen.
            restore_terminal();
            previous(info);
        }));
        Self
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        // `take_hook` removes ours and reinstalls the default as its documented side effect.
        let _ = std::panic::take_hook();
    }
}

/// The terminal shell: a `ratatui` redraw and a `crossterm` input surface.
pub struct Shell {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    /// Held for its `Drop`, which restores the terminal.
    _guard: TermGuard,
    /// Held for its `Drop`, which reinstalls the default panic hook. Drop order against
    /// `_guard` is immaterial: both restore idempotently.
    _panic_guard: PanicGuard,
    /// The palette depth every render paints from, resolved at [`enter`](Shell::enter) and
    /// flattened to [`Palette::Plain`] under `NO_COLOR`. Colour is strictly additive over the
    /// bold/dim baseline.
    palette: Palette,
    /// Whether the terminal draws the host-load chips' round caps itself, read off the
    /// environment at [`enter`](Shell::enter) by [`palette::draws_round_caps`].
    round_caps: bool,
    /// ratatui's mirror of the model's selection, synced each frame.
    table_state: TableState,
    /// Session start: anchors the heartbeat's floored-second buckets to a fixed phase, which
    /// an advance-to-`now` cursor would shift under tick jitter.
    anchor: Instant,
    /// The last floored-second bucket painted in; [`heartbeat_due`](Shell::heartbeat_due)
    /// fires once per new bucket, so timers tick at most once per wall-second.
    heartbeat_bucket: u64,
    /// The civil clock a running node's `TOOK` measures against, sampled once per draw and
    /// passed to the pure builders as data.
    clock: Arc<dyn LogClock>,
    /// The held, heartbeat-quantized civil stamp of the frame on screen. It advances only on
    /// a new bucket, so a repaint between ticks cannot jump a `TOOK` sub-second, and the
    /// monotonic and civil clocks tick in lockstep.
    civil_now: StampTime,
    /// The lowered keymap behind both dispatch and every displayed key glyph, so what is
    /// advertised and what is obeyed cannot disagree.
    keymap: Keymap,
    /// What the terminal still owes of its replies to the start-up queries, from where
    /// [`enter`](Shell::enter) stopped reading them: [`poll_control`](Shell::poll_control)
    /// drops the keys crossterm makes of a reply that comes late.
    owed: Owed,
}

impl std::fmt::Debug for Shell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shell")
            .field("terminal", &self.terminal)
            .field("palette", &self.palette)
            .field("round_caps", &self.round_caps)
            .field("table_state", &self.table_state)
            .field("anchor", &self.anchor)
            .field("heartbeat_bucket", &self.heartbeat_bucket)
            .field("civil_now", &self.civil_now)
            .field("keymap", &self.keymap)
            .field("owed", &self.owed)
            .finish_non_exhaustive()
    }
}

/// The list header's prefix for a default-build model, for the render tests.
#[cfg(test)]
const HEADER_PREFIX: &str = concat!("afkd ", env!("CARGO_PKG_VERSION"), " · ");

/// The recede laid over the whole frame before a popup paints, so a modal reads as modal.
/// Only `DIM`, not [`recede_style`]'s muted fg: a whole-frame style cannot pick a leg per
/// cell, so the fg would sink into the selection bar and flatten the status hues the operator
/// reads while answering. Not gated on colour: `DIM` is an attribute, and under `NO_COLOR` it
/// is the only recede channel there is.
const BACKDROP_RECEDE: Style = Style::new().add_modifier(Modifier::DIM);

/// The disconnected overlay's two lines, drawn while `afk top` is detached and re-probing
/// over a frozen board. The `cli` e2e asserts on "Reconnecting".
const DISCONNECTED_LINE: &str = "Lost connection to the daemon";
const RECONNECTING_LINE: &str = "Reconnecting…";

/// The fixed render widths of the list's non-flex columns, read only through
/// [`column_width`]; `Service` is content-fit. The `State` column holds its widest
/// composite, `■ Stopping 365d 23h`: a `Length` cell clips without an ellipsis, so
/// `every_fixed_column_holds_its_widest_cell` pins each of these against drift.
const STATE_COL_WIDTH: u16 = 19;
/// The `Trigger` column width: the widest cadence `headless::trigger_label` can emit,
/// `Monthly at 09:15`. A config-sourced duration can exceed any budget, so the cell elides
/// rather than clipping; the app-side label test imports this to pin the vocabulary under it.
pub const TRIGGER_COL_WIDTH: u16 = 16;
/// The `Last Activity` column width, set by its 13-cell header.
const LIVENESS_COL_WIDTH: u16 = 13;
/// The `Next Run` column width: its header and the widest countdown, `365d 23h`, coincide.
const NEXT_COL_WIDTH: u16 = 8;

/// The gutter between adjacent table columns. The `Queues` section spends the same one
/// between its own columns.
pub(crate) const COLUMN_SPACING: u16 = 3;

/// The info view's minimum body width before it opens a second column.
const INFO_TWO_COL_MIN_WIDTH: u16 = 100;
/// The horizontal gutter between the info view's grid columns ([`render_info`]).
const INFO_COL_GUTTER: u16 = 2;

/// The idle-repaint cadence, so the `now`-fed timers tick.
const HEARTBEAT_CADENCE: Duration = Duration::from_secs(1);

/// The `Service` budget the narrow shed protects: the width it assumes a real row needs
/// before it keeps one more fixed column, putting the rungs at 90, 71 and 60. Assumed, never
/// measured, so the visible set is a pure function of the terminal width and a long name can
/// never drop a column.
const SERVICE_COL_WANT: u16 = 22;

/// The order [`visible_columns`] sheds in: static configuration before live clocks.
/// `Trigger` goes first, the widest and the one that never changes while the daemon runs; every
/// shed column is still shown on the info view. `Service` and `State` are never shed.
const SHED_ORDER: [Column; 3] = [Column::Trigger, Column::Next, Column::Liveness];

/// The width a set of columns reserves: their fixed widths plus the gaps between them. The
/// one place those are combined, so the shed ladder and the `Service` sizing agree.
fn column_reserve(cols: impl Iterator<Item = Column>) -> u16 {
    let (fixed, n) = cols.fold((0u16, 0u16), |(fixed, n), col| {
        (fixed + column_width(col).unwrap_or(0), n + 1)
    });
    fixed + COLUMN_SPACING * n.saturating_sub(1)
}

/// The list columns visible at terminal width `term_w`, in order: the one definition the
/// header, the widths and the body cells all project. A narrow terminal sheds whole columns
/// along [`SHED_ORDER`] while the set would not leave `Service` its [`SERVICE_COL_WANT`], so
/// the survivors keep full width rather than all being crushed together.
fn visible_columns(term_w: u16) -> impl Iterator<Item = Column> {
    let mut shed = 0;
    while shed < SHED_ORDER.len() && term_w < column_reserve(kept_columns(shed)) + SERVICE_COL_WANT
    {
        shed += 1;
    }
    kept_columns(shed)
}

/// The columns left once the first `shed` of [`SHED_ORDER`] are dropped.
fn kept_columns(shed: usize) -> impl Iterator<Item = Column> {
    COLUMN_ORDER
        .into_iter()
        .filter(move |c| !SHED_ORDER[..shed].contains(c))
}

/// The narrowest terminal at which the set with `shed` columns dropped first fits, for the
/// tests to derive rungs rather than write them down.
#[cfg(test)]
fn shed_rung(shed: usize) -> u16 {
    column_reserve(kept_columns(shed)) + SERVICE_COL_WANT
}

/// The reserved width of one column, or `None` for the content-fit `Service`.
fn column_width(col: Column) -> Option<u16> {
    match col {
        Column::State => Some(STATE_COL_WIDTH),
        Column::Service => None,
        Column::Trigger => Some(TRIGGER_COL_WIDTH),
        Column::Liveness => Some(LIVENESS_COL_WIDTH),
        Column::Next => Some(NEXT_COL_WIDTH),
    }
}

/// The width at or above which the table stretches to fill the terminal: the ladder's top
/// rung, derived so that widening any column moves it.
fn stretch_floor() -> u16 {
    column_reserve(COLUMN_ORDER.into_iter()) + SERVICE_COL_WANT
}

/// The spare cells at terminal width `term_w`. A function of the width alone, so a stretched
/// column cannot float as services come and go.
fn list_slack(term_w: u16) -> u16 {
    term_w.saturating_sub(stretch_floor())
}

/// The share of the slack the `Trigger` column takes; `Service` takes the rest.
const TRIGGER_SLACK_SHARE: u16 = 4;

/// The cap on the `Trigger` column's growth: past double its reserve no label uses another
/// cell, so the rest is better spent on the identity column.
const TRIGGER_STRETCH_MAX: u16 = TRIGGER_COL_WIDTH;

/// The `Trigger` column's render width at `term_w`, read by both its constraint and its
/// cell's eliding budget.
fn trigger_col_width(term_w: u16) -> u16 {
    TRIGGER_COL_WIDTH + (list_slack(term_w) / TRIGGER_SLACK_SHARE).min(TRIGGER_STRETCH_MAX)
}

/// The rendered width of one reserved column at `term_w`, or `None` for `Service`.
fn reserved_col_width(col: Column, term_w: u16) -> Option<u16> {
    match col {
        Column::Trigger => Some(trigger_col_width(term_w)),
        _ => column_width(col),
    }
}

/// The on-screen width of one column at `term_w`: the one number its header label, its
/// `Constraint` and its body cells project. Above [`stretch_floor`] the columns and gutters sum
/// to exactly `term_w`.
fn column_render_width(col: Column, content: u16, term_w: u16) -> u16 {
    reserved_col_width(col, term_w).unwrap_or_else(|| service_col_width(content, term_w))
}

/// The `ratatui` `Constraint` for one column.
fn column_constraint(col: Column, content: u16, term_w: u16) -> Constraint {
    Constraint::Length(column_render_width(col, content, term_w))
}

/// The `ratatui` `Alignment` for one column.
fn column_alignment(col: Column) -> Alignment {
    match col.align() {
        Align::Left => Alignment::Left,
        Align::Right => Alignment::Right,
    }
}

/// One aligned table cell: the one place the header row and the body cells resolve their
/// edge, so the two cannot flush opposite ways.
fn aligned_cell(line: Line<'_>, col: Column) -> Cell<'_> {
    Cell::from(line.alignment(column_alignment(col)))
}

/// The `Service` column's floor: its header plus one cell, since ratatui does not auto-fit
/// headers.
const SERVICE_COL_MIN: u16 = 8;

/// The content width of one row's `Service` cell, mirroring `row_cell`'s `Service` arm. A
/// real peek, the `Queues` header and a lane row overpaint past the column with an empty cell,
/// so they count as zero: a trace text or a lane name must not size the column every service
/// row shares.
pub(crate) fn service_cell_content_width(row: &Row) -> u16 {
    let width = |s: &str| s.width() as u16;
    match row.kind {
        RowKind::Service { .. }
        | RowKind::Group { .. }
        | RowKind::Peek { status: None }
        | RowKind::Spacer => width(&row.service),
        RowKind::Peek { status: Some(_) } | RowKind::QueuesHeader | RowKind::Queue { .. } => 0,
    }
}

/// The `Service` column's width at `term_w`, given the widest content over the fully expanded
/// rows. Below [`stretch_floor`] it is content-fit, clamped to what the visible columns leave,
/// so a collapse never reflows it. At and above the floor it is the flex sink and ignores
/// `content`, so no column moves as a service is added or renamed.
fn service_col_width(content: u16, term_w: u16) -> u16 {
    let avail = term_w.saturating_sub(column_reserve(visible_columns(term_w)));
    if term_w < stretch_floor() {
        return content.clamp(SERVICE_COL_MIN, avail.max(SERVICE_COL_MIN));
    }
    // The remainder, which makes the exact fill arithmetic rather than a rounding argument.
    // No underflow: above the floor `avail >= SERVICE_COL_WANT` and the stretch is a quarter.
    avail - (trigger_col_width(term_w) - TRIGGER_COL_WIDTH)
}

impl Shell {
    /// Enters raw mode and the alternate screen, restoring on drop. `NO_COLOR` overrides the
    /// `requested` palette here, the one place that precedence is enforced; a 24-bit depth
    /// left standing then becomes the day or night look, or 16 colours, by the terminal's
    /// answer about its background ([`Palette::for_background`]).
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a terminal that cannot enter raw mode or the alternate screen.
    pub fn enter(clock: Arc<dyn LogClock>, keymap: Keymap, requested: Palette) -> io::Result<Self> {
        // Before raw mode, so a panic during construction still restores and prints.
        let panic_guard = PanicGuard::install();
        let depth = session_depth(requested, std::env::var_os("NO_COLOR").as_deref());
        let (guard, palette, owed) = TermGuard::enter(depth)?;
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self {
            terminal,
            _guard: guard,
            _panic_guard: panic_guard,
            palette,
            round_caps: palette::draws_round_caps(|name| std::env::var_os(name)),
            table_state: TableState::default(),
            anchor: Instant::now(),
            heartbeat_bucket: 0,
            // The first draw sits in bucket 0, so this enter-time stamp is already correct.
            civil_now: clock.now_local(),
            clock,
            keymap,
            owed,
        })
    }

    /// Redraws the current view for `model` at `now`. `&mut`, so a view can stamp its measured
    /// geometry back onto the model for the scroll math.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a write to the terminal that fails.
    pub fn draw(&mut self, model: &mut DashboardModel, now: Instant) -> io::Result<()> {
        // Before re-sampling the bucket: moved after, `bucket_due` is always false and every
        // `TOOK` freezes.
        self.civil_now = quantized(
            self.anchor,
            now,
            self.heartbeat_bucket,
            self.civil_now,
            self.clock.now_local(),
            HEARTBEAT_CADENCE,
        );
        self.heartbeat_bucket = sample_bucket(self.anchor, now, HEARTBEAT_CADENCE);
        let civil = self.civil_now;
        // Before any view lays out, so the layout and the paint read one depth and one set of
        // chip caps.
        model.set_depth(self.palette);
        model.set_round_caps(self.round_caps);
        if model.is_info_view() {
            return self.draw_info(model, now, civil);
        }
        if model.is_run_view() {
            return self.draw_split(model, now, civil);
        }
        self.draw_list(model, now, civil)
    }

    /// Whether the 1 Hz idle heartbeat is due at `now`: a new floored-second bucket has begun
    /// since the last paint.
    #[must_use]
    pub fn heartbeat_due(&self, now: Instant) -> bool {
        bucket_due(self.anchor, now, self.heartbeat_bucket, HEARTBEAT_CADENCE)
    }

    /// The instant to feed [`draw`](Self::draw): a render clock that advances only when a new
    /// heartbeat bucket begins, so a keypress repaints content but no timer races ahead. Call
    /// it before `draw`, which stamps the bucket it compares against.
    #[must_use]
    pub fn render_clock(&self, render_now: Instant, now: Instant) -> Instant {
        quantized(
            self.anchor,
            now,
            self.heartbeat_bucket,
            render_now,
            now,
            HEARTBEAT_CADENCE,
        )
    }

    /// Renders the list view, also the log and info fallback.
    fn draw_list(
        &mut self,
        model: &mut DashboardModel,
        now: Instant,
        civil: StampTime,
    ) -> io::Result<()> {
        let size = self.terminal.size()?;
        let term_w = size.width;
        // Stamp the content width, which the peek's full-width lines budget against: no
        // highlight gutter is carved off, so it is the whole terminal width.
        model.set_list_content_width(usize::from(term_w));
        // The held civil stamp, so a repaint inside a bucket moves no peek duration.
        model.set_civil_now(civil);
        let keys = Keys::from(&self.keymap);
        let view = list_view(model, now, keys);
        let run_state = model.run_state;
        let palette = self.palette;
        // The layout already clamped the selection to the visible set.
        self.table_state.select(view.selected);
        let table_state = &mut self.table_state;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_list(frame, &view, table_state, run_state, palette);
            finish_frame(frame, overlay, palette, keys);
        })?;
        Ok(())
    }

    /// Redraws the run view: the pinned list-row header over the focused pane. Each pane's
    /// geometry is stamped onto the model before the builders read it, and both panes are
    /// built every frame. Falls back to the list if the service vanished.
    fn draw_split(
        &mut self,
        model: &mut DashboardModel,
        now: Instant,
        civil: StampTime,
    ) -> io::Result<()> {
        let size = self.terminal.size()?;
        let Some(focus) = model.run_focus() else {
            return self.draw_list(model, now, civil);
        };
        let keys = Keys::from(&self.keymap);
        let footer = run_footer(model, focus, now, keys);
        let footer_h = footer_rows(&footer, size.width, size.height).len() as u16;

        // The same size `render_split` draws, so the stamps match; the hidden pane stamps 0.
        let geom = split_geometry(Rect::new(0, 0, size.width, size.height), footer_h, focus);
        model.set_tree_viewport(geom.tree_body_h);
        model.set_log_viewport(geom.log_body_h);
        model.set_log_content_width(geom.log_content_w);
        model.set_civil_now(civil);

        // `tree_card()` resolves the run service whichever pane is focused.
        let Some(tree) = treeview::tree_view(model, geom.tree_body_h, civil, geom.tree_content_w)
        else {
            return self.draw_list(model, now, civil);
        };
        let Some(log) = log_view(model, geom.log_body_h, geom.log_content_w) else {
            return self.draw_list(model, now, civil);
        };
        let Some(card) = model.tree_card() else {
            return self.draw_list(model, now, civil);
        };
        // The run service's list row through the shared `service_row`, so it cannot drift
        // from the row it mirrors. Qualified, since nothing else in this view names the
        // service.
        let header_row = layout::service_row(model, card, "", layout::NameStyle::Qualified, now);
        // Keyed on the terminal width, so the header sheds exactly what the list sheds.
        let cols: Vec<Column> = visible_columns(size.width).collect();

        let palette = self.palette;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_split(
                frame,
                &header_row,
                &cols,
                &tree,
                &log,
                &footer,
                focus,
                palette,
            );
            finish_frame(frame, overlay, palette, keys);
        })?;
        Ok(())
    }

    /// Redraws the info view, falling back to the list if the service vanished.
    fn draw_info(
        &mut self,
        model: &mut DashboardModel,
        now: Instant,
        civil: StampTime,
    ) -> io::Result<()> {
        let keys = Keys::from(&self.keymap);
        let Some(view) = info_view(model, now, keys) else {
            return self.draw_list(model, now, civil);
        };
        let palette = self.palette;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_info(frame, &view, palette);
            finish_frame(frame, overlay, palette, keys);
        })?;
        Ok(())
    }

    /// Polls for a key for up to `timeout` and translates it in the surface `ctx` names: no key
    /// is [`Control::Continue`], a resize [`Control::Redraw`]. A key crossterm made of a late
    /// reply to the start-up queries is [`Control::Continue`] too, so the keymap never sees it.
    ///
    /// # Errors
    ///
    /// Returns the [`io::Error`] of a failed read of the terminal's events.
    pub fn poll_control(&mut self, timeout: Duration, ctx: KeyContext) -> io::Result<Control> {
        if !event::poll(timeout)? {
            return Ok(Control::Continue);
        }
        let event = event::read()?;
        if swallows_reply(&mut self.owed, &event) {
            return Ok(Control::Continue);
        }
        Ok(translate_event(&self.keymap, ctx, &event))
    }
}

/// Which surface owns the keys at a poll. The confirm modal takes precedence, then the help
/// overlay; `log`/`tree` are the run view's pane focus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a modal, the help overlay and a view can be up together, so each surface is a flag"
)]
pub struct KeyContext {
    /// The confirm modal is up ([`DashboardModel::is_confirming`]).
    pub confirm: bool,
    /// The `?` help overlay is open.
    pub help: bool,
    /// The list's filter is mid-typing.
    pub typing: bool,
    /// The run view is open with its log pane focused.
    pub log: bool,
    /// The info view is open.
    pub info: bool,
    /// The run view is open with its tree pane focused.
    pub tree: bool,
    /// The list cursor sits on a `Queues` lane row.
    pub queue_row: bool,
}

impl KeyContext {
    /// The surface `model` gives its keys to right now.
    #[must_use]
    pub fn of(model: &DashboardModel) -> Self {
        Self {
            confirm: model.is_confirming(),
            help: model.is_help_open(),
            typing: model.is_filter_typing(),
            log: model.is_log_view(),
            info: model.is_info_view(),
            tree: model.is_tree_view(),
            queue_row: model.selected_queue().is_some(),
        }
    }
}

/// The depth a session paints at: `requested`, unless `NO_COLOR` is present and non-empty,
/// which flattens every depth to [`Palette::Plain`].
fn session_depth(requested: Palette, no_color: Option<&OsStr>) -> Palette {
    match no_color {
        Some(v) if !v.is_empty() => Palette::Plain,
        _ => requested,
    }
}

/// The accent style for a badge's `state` cell. The bold/dim baseline always applies, so the
/// no-color render still carries the signal, and the palette fg layers on top: caution for
/// transitions, the accent for `busy` alone, the pre-run tier's own step, red for a crash, and
/// two grays for the resting states. At 24-bit the hue alone recedes, so the `DIM` goes: a
/// dimmed purple or faint is not the colour the night look names. `selected` only lifts a
/// stopped row's recede.
fn badge_style(badge: Badge, selected: bool, palette: Palette) -> Style {
    // Read the same predicate as the row's line style.
    if matches!(badge, Badge::Stopped) && !stopped_recede(badge, selected) {
        return Style::default();
    }
    let base = match badge {
        // Bold, so both read with colour off.
        Badge::Crashed | Badge::Busy => Style::default().add_modifier(Modifier::BOLD),
        // Dimmed, which keeps the pre-run states' accent from competing with `busy`.
        Badge::Stopped | Badge::Queued | Badge::Checking if !palette.truecolor() => {
            Style::default().add_modifier(Modifier::DIM)
        }
        _ => Style::default(),
    };
    if !palette.on() {
        return base;
    }
    let role = match badge {
        // A wedged `Stopping {elapsed}` in yellow flags a stuck drain.
        Badge::Starting | Badge::Stopping => Hue::Caution,
        Badge::Busy => Hue::Accent,
        // The accent itself at `ansi`, where only the baseline's DIM separates it, and a
        // purple of its own at `truecolor`.
        Badge::Queued | Badge::Checking => Hue::PreRun,
        Badge::Crashed => Hue::Alarm,
        // Two shades, so on and off stay distinct below the active badges.
        Badge::Idle => Hue::Secondary,
        Badge::Stopped => Hue::Faint,
    };
    palette.hue(role).map_or(base, |c| base.fg(c))
}

/// The `State` cell for a `badge`, shared by a service row and a crashed group header so
/// the two cannot drift. An `elapsed` appends as `{label} {elapsed}`, in the badge's tint. At
/// 24-bit `● Idle`'s dot takes the health green, so a live service reads alive at a glance
/// while its word stays secondary.
fn badge_cell(
    badge: Badge,
    elapsed: Option<&str>,
    selected: bool,
    palette: Palette,
) -> Cell<'static> {
    let text = badge_state_text(badge, elapsed);
    let line = match palette.hue(Hue::Ok) {
        Some(ok) if palette.truecolor() && matches!(badge, Badge::Idle) => {
            let (dot, word) = text.split_at(badge.glyph().len_utf8());
            Line::from(vec![
                Span::styled(dot.to_owned(), Style::default().fg(ok)),
                Span::raw(word.to_owned()),
            ])
        }
        _ => Line::from(text),
    };
    aligned_cell(line, Column::State).style(badge_style(badge, selected, palette))
}

/// The exact text a `State` cell renders, factored out so the width pin measures the very
/// string the cell paints.
fn badge_state_text(badge: Badge, elapsed: Option<&str>) -> String {
    match elapsed {
        Some(e) => format!("{} {} {e}", badge.glyph(), badge.label()),
        None => format!("{} {}", badge.glyph(), badge.label()),
    }
}

/// The accent style for the header status dot; the quitting accent is [`Badge::Stopping`]'s
/// own, so re-hueing the badge moves the header with it.
fn header_accent_style(run_state: RunState, palette: Palette) -> Style {
    match run_state {
        // The header never sits on a selection bar.
        RunState::Quitting { .. } => badge_style(Badge::Stopping, false, palette),
        RunState::Running => palette
            .hue(Hue::Ok)
            .map_or_else(Style::default, |c| Style::default().fg(c)),
    }
}

/// How far that accent reaches into the header's left rest: quitting tints the whole
/// segment, while running stays calm, a green dot with plain text. Style only, so the pad
/// math still describes the drawn row.
fn header_rest_style(run_state: RunState, palette: Palette) -> Style {
    match run_state {
        RunState::Quitting { .. } => header_accent_style(run_state, palette),
        RunState::Running => Style::default(),
    }
}

/// A style that only sets `role`'s fg, or no style where the depth spells no hue.
fn fg_style(palette: Palette, role: Hue) -> Style {
    palette
        .hue(role)
        .map_or_else(Style::default, |c| Style::default().fg(c))
}

/// A style that only sets the 24-bit-only `role`'s fg, or no style below 24-bit.
fn tone_style(palette: Palette, role: Tone) -> Style {
    palette
        .tone_hue(role)
        .map_or_else(Style::default, |c| Style::default().fg(c))
}

/// The title row's spans from the planned `plan`. At 24-bit a running header hues its runs:
/// every `·` faint, the up count green, the down count bold red when a service it counts
/// faulted and faint otherwise (cleanly stopped, or none down), and the cost in the caution
/// amber; the rest takes the ground. A quitting left rest keeps its one caution tint. Below
/// 24-bit only the dot and the quitting rest are hued.
fn title_spans(plan: HeaderPlan, run_state: RunState, palette: Palette) -> Vec<Span<'static>> {
    let night = palette.truecolor();
    let faint = fg_style(palette, Hue::Faint);
    let mut spans = if night {
        styled_partition(&plan.prefix, &[(plan.prefix_sep.clone(), faint)])
    } else {
        vec![Span::raw(plan.prefix)]
    };
    if let Some(skew) = plan.skew {
        spans.push(Span::styled(skew, skew_style(palette)));
    }
    spans.push(Span::styled(
        plan.dot.to_string(),
        header_accent_style(run_state, palette),
    ));
    match run_state {
        RunState::Running if night => {
            let mut runs: Vec<(Range<usize>, Style)> = plan
                .left_seps
                .iter()
                .map(|sep| (sep.clone(), faint))
                .collect();
            runs.push((plan.up.clone(), fg_style(palette, Hue::Ok)));
            if let Some((down, alarm)) = plan.down.clone() {
                // Without an alarm the count wears the faint a stopped row recedes in, so a
                // service stopped on purpose never reads as a fault.
                let style = if alarm {
                    fg_style(palette, Hue::Alarm).add_modifier(Modifier::BOLD)
                } else {
                    faint
                };
                runs.push((down, style));
            }
            runs.sort_by_key(|(range, _)| range.start);
            spans.extend(styled_partition(&plan.left_rest, &runs));
        }
        _ => spans.push(Span::styled(
            plan.left_rest,
            header_rest_style(run_state, palette),
        )),
    }
    spans.push(Span::raw(" ".repeat(plan.pad)));
    if night {
        let mut runs: Vec<(Range<usize>, Style)> = plan
            .right_seps
            .iter()
            .map(|sep| (sep.clone(), faint))
            .collect();
        if let Some(cost) = plan.cost {
            runs.push((cost, fg_style(palette, Hue::Caution)));
        }
        runs.sort_by_key(|(range, _)| range.start);
        spans.extend(styled_partition(&plan.right, &runs));
    } else {
        spans.push(Span::raw(plan.right));
    }
    spans
}

/// The column headers' style: bold below 24-bit, so they read as headers with colour off, and
/// at 24-bit the muted tone without the weight, so the rows under them carry the eye.
fn column_header_style(palette: Palette) -> Style {
    if palette.truecolor() {
        tone_style(palette, Tone::Muted)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    }
}

/// A `─` rule `width` cells wide in the night rule tone, or `None` below 24-bit, where the
/// list draws no rules.
fn rule_line(width: u16, palette: Palette) -> Option<Line<'static>> {
    palette
        .tone_hue(Tone::Rule)
        .map(|c| Line::styled("─".repeat(usize::from(width)), Style::default().fg(c)))
}

/// The header's `top <version>` skew segment: dim, never a status fg, since afkd bumps on
/// every commit and a skewed client is the normal steady state.
fn skew_style(palette: Palette) -> Style {
    if !palette.on() {
        return Style::default();
    }
    Style::default().add_modifier(Modifier::DIM)
}

/// The style of a key the selection can take in a [`hint_line`] row, its key and its label
/// alike, so the pair reads as one lit cell: the [`Hue::Bright`] fg, or bold under `NO_COLOR`.
/// Never `DIM`, which would pull a lit cell back toward the footer's base.
fn lit_key_style(palette: Palette) -> Style {
    palette.hue(Hue::Bright).map_or_else(
        || Style::default().add_modifier(Modifier::BOLD),
        |c| Style::default().fg(c),
    )
}

/// The style of a key the selection cannot take, its key and its label alike, in a
/// [`hint_line`] row and on a key badge: the free tone at 24-bit, the faint hue and `DIM` at
/// 16 colours, and `DIM` alone under `NO_COLOR`. At 24-bit the tone alone is the recede,
/// without the `DIM` a terminal would darken it by an amount of its own choosing.
fn receded_key_style(palette: Palette) -> Style {
    match palette.tone_hue(Tone::Free) {
        Some(c) => Style::default().fg(c),
        None => fg_style(palette, Hue::Faint).add_modifier(Modifier::DIM),
    }
}

/// Renders one footer row of [`Hint`]s into a styled `Line`, joined by the wrapper's own
/// [`legend::gap`] rule. A live key lights whole, its key and label in [`lit_key_style`]; a
/// key the selection cannot take recedes whole, in [`receded_key_style`]. Those are the
/// footer's only two style axes: `base` styles the gaps, a note's label and prose, and a
/// note's glyph wears [`note_glyph_style`].
fn hint_line(row: &[Hint], base: Style, palette: Palette) -> Line<'static> {
    let (lit, receded) = (lit_key_style(palette), receded_key_style(palette));
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, h) in row.iter().enumerate() {
        if i > 0 && legend::gap(&row[i - 1], h) == 2 {
            spans.push(Span::styled("  ".to_owned(), base));
        }
        match h {
            Hint::Key { keys, label, live } => {
                // One style for both spans, so a half-lit or half-receded cell is
                // unrepresentable.
                let style = if *live { lit } else { receded };
                spans.push(Span::styled(keys.clone(), style));
                spans.push(Span::styled(format!(" {label}"), style));
            }
            Hint::Note { glyph, label, mark } => {
                spans.push(Span::styled(
                    glyph.clone(),
                    note_glyph_style(*mark, base, palette),
                ));
                spans.push(Span::styled(format!(" {label}"), base));
            }
            Hint::Bare(s) => spans.push(Span::styled(s.clone(), base)),
            // A layout-pass marker, stripped before here.
            Hint::Break => {}
        }
    }
    Line::from(spans)
}

/// The style of one host-load run. Below 24-bit weight alone carries the strip, a lit run at
/// normal weight and the rest dim, so it reads identically under `NO_COLOR`. At 24-bit each
/// lane sits on a chip in a hue of its own, every bar cell at full weight since the hue is the
/// stated colour and the value beside it already marks "now"; the labels are muted, the values
/// take the ground and the separators stay dim.
fn load_span_style(span: &LoadSpan, palette: Palette) -> Style {
    let dim = Style::default().add_modifier(Modifier::DIM);
    if !palette.truecolor() {
        return if span.lit { Style::default() } else { dim };
    }
    let on_chip = |style: Style| {
        palette
            .tone_hue(Tone::Chip)
            .map_or(style, |chip| style.bg(chip))
    };
    match span.part {
        LoadPart::Label => tone_style(palette, Tone::Muted),
        LoadPart::Sep => dim,
        LoadPart::Value => Style::default(),
        LoadPart::Bars(LoadLane::Cpu) => on_chip(tone_style(palette, Tone::Plugin)),
        LoadPart::Bars(LoadLane::Mem) => on_chip(fg_style(palette, Hue::PreRun)),
        LoadPart::Bars(LoadLane::Net) => on_chip(fg_style(palette, Hue::Ok)),
        LoadPart::RoundCap => tone_style(palette, Tone::Chip),
        LoadPart::SquareCap => on_chip(Style::default()),
    }
}

/// Renders the neutral [`ListView`]: the pinned title band (title, host-load strip, spacer),
/// the flexing table, and the pinned footer; no outer frame. At 24-bit the spacer is a `─`
/// rule, and a second rule takes the row above the footer.
fn render_list(
    frame: &mut ratatui::Frame<'_>,
    view: &ListView,
    table_state: &mut TableState,
    run_state: RunState,
    palette: Palette,
) {
    // `plan_header` sheds and pads against this pane width, measuring the very spans drawn
    // here, so the right cluster lands on the edge and cannot overwrite the left.
    let area = frame.area();
    let plan = plan_header(&view.header, area.width as usize);
    let title = Line::from(title_spans(plan, run_state, palette));

    // The host-load strip, already sized by `plan_load_strip`; with none the row is blank.
    let strip = match &view.load {
        Some(load) => Line::from(
            load.spans
                .iter()
                .map(|s| Span::styled(s.text.clone(), load_span_style(s, palette)))
                .collect::<Vec<_>>(),
        ),
        None => Line::default(),
    };

    // The rule above the footer, drawn only at 24-bit: its row comes off the height the footer
    // is capped against, so the table keeps its body floor.
    let rule = rule_line(area.width, palette);
    let rule_rows = u16::from(rule.is_some());
    let footer = list_footer_lines(
        &view.footer,
        area.width,
        area.height.saturating_sub(rule_rows),
        palette,
    );

    let chunks = Layout::vertical([
        Constraint::Length(LIST_TITLE_ROWS),
        Constraint::Min(0),
        Constraint::Length(rule_rows),
        Constraint::Length(footer.len() as u16),
    ])
    .split(area);

    // Two lines into a three-row rect leave row 2 blank; at 24-bit the rule fills it.
    let band: Vec<Line<'_>> = [Some(title), Some(strip), rule.clone()]
        .into_iter()
        .flatten()
        .collect();
    frame.render_widget(Paragraph::new(band), chunks[0]);

    // The header labels, the widths and the body cells all project this one set.
    let cols: Vec<Column> = visible_columns(area.width).collect();

    let widths: Vec<Constraint> = cols
        .iter()
        .map(|c| column_constraint(*c, view.service_content_width, area.width))
        .collect();

    // The header flushes to the same edge as the cells beneath it.
    let header = TableRow::new(cols.iter().map(|c| aligned_cell(Line::from(c.label()), *c)))
        .style(column_header_style(palette));

    // The selected row carries a background bar; the per-cell status fgs stay on top of it.
    let service_w = column_render_width(Column::Service, view.service_content_width, area.width);
    let body: Vec<TableRow<'_>> = view
        .rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let selected = Some(i) == view.selected;
            render_row(r, &cols, selected, palette, area.width, service_w)
        })
        .collect();

    // Selection is a style, not a width, so no highlight gutter is reserved and nothing shifts
    // as it moves.
    let table = Table::new(body, widths)
        .header(header)
        .column_spacing(COLUMN_SPACING)
        // `Flex::Start` parks the freed width on the right on every shed rung; a no-op once
        // stretched.
        .flex(Flex::Start);

    // Bias the offset down so a selected service's trailing peek clears the floor; ratatui
    // retains a pre-set offset that keeps the selected row visible.
    if let Some(sel) = view.selected {
        let body_rows = chunks[1].height.saturating_sub(1) as usize;
        if let Some(want) = peek_floor_offset(&view.rows, sel, body_rows) {
            if want > table_state.offset() {
                *table_state.offset_mut() = want;
            }
        }
    }

    frame.render_stateful_widget(table, chunks[1], table_state);

    // A `Table` cell clips to its column, so the peek rails escape the grid by overpainting.
    // The scroll offset is read after the render, once ratatui has clamped the selection.
    render_peek_rails(frame, view, chunks[1], table_state.offset(), palette);

    // The `Queues` section is its own table, laid from column 0, overpainted the same way.
    render_queue_rows(frame, view, chunks[1], table_state.offset(), palette);

    if let Some(rule) = rule {
        frame.render_widget(Paragraph::new(rule), chunks[2]);
    }
    frame.render_widget(Paragraph::new(footer), chunks[3]);
}

/// The list footer's painted lines, the one source of its height for drawing and the tests.
/// Prose wraps as every footer does ([`footer_rows`]). The keys fit the width on one row of
/// badges ([`legend::fit_badges`]), under the lens affordance in the footer's dim base while a
/// lens is on. Both are capped to keep the table's body floor, so at one row the affordance
/// outranks the badges: it names the key that undoes a lens, and `?` is not lost behind it.
fn list_footer_lines(
    footer: &ListFooter,
    width: u16,
    term_h: u16,
    palette: Palette,
) -> Vec<Line<'static>> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    match footer {
        ListFooter::Prose(hints) => footer_rows(hints, width, term_h)
            .iter()
            .map(|row| hint_line(row, dim, palette))
            .collect(),
        ListFooter::Badges {
            keys,
            ends,
            affordance,
        } => {
            let mut lines: Vec<Line<'static>> = affordance
                .iter()
                .map(|a| Line::styled(a.clone(), dim))
                .collect();
            let fitted = legend::fit_badges(keys, usize::from(width), *ends);
            lines.push(badge_line(&fitted, *ends, palette));
            lines.truncate(footer_cap(term_h));
            lines
        }
    }
}

/// Paints one row of key badges, [`legend::BADGE_GAP`] apart: each key between its `ends`,
/// a space, then its label. A live badge at 24-bit is its key bold in the text tone on the
/// rule tone, its round caps in that tone or its blank ends on it, and its label muted; at 16
/// colours its key and blank ends are one bold reversed block beside a label in the footer's
/// dim base; under `NO_COLOR` its key is bold and its label plain. A badge the selection
/// cannot take recedes whole: its ends blank, its key and label in [`receded_key_style`], with
/// no chip and no block, so it keeps every width. A hint that is not a key paints as prose.
fn badge_line(row: &[Hint], ends: BadgeEnds, palette: Palette) -> Line<'static> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let [left, right] = ends.caps().unwrap_or(["", ""]);
    // A receded badge's ends: blank cells as wide as the caps they stand in for.
    let [blank_left, blank_right] =
        [left, right].map(|cap| " ".repeat(UnicodeWidthStr::width(cap)));
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, hint) in row.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" ".repeat(legend::BADGE_GAP)));
        }
        let Hint::Key { keys, label, live } = hint else {
            spans.extend(hint_line(std::slice::from_ref(hint), dim, palette).spans);
            continue;
        };
        if !*live {
            let receded = receded_key_style(palette);
            spans.extend([
                Span::styled(format!("{blank_left}{keys}{blank_right}"), receded),
                Span::raw(" "),
                Span::styled(label.clone(), receded),
            ]);
            continue;
        }
        if let Some(badge) = palette.tone_hue(Tone::Rule) {
            let key = tone_style(palette, Tone::Text).add_modifier(Modifier::BOLD);
            let cap = match ends {
                BadgeEnds::Round => Style::default().fg(badge),
                BadgeEnds::Blank | BadgeEnds::Bare => Style::default().bg(badge),
            };
            spans.extend([
                Span::styled(left, cap),
                Span::styled(keys.clone(), key.bg(badge)),
                Span::styled(right, cap),
                Span::raw(" "),
                Span::styled(label.clone(), tone_style(palette, Tone::Muted)),
            ]);
        } else {
            let (key, caption) = if palette.on() {
                (
                    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
                    dim,
                )
            } else {
                (
                    Style::default().add_modifier(Modifier::BOLD),
                    Style::default(),
                )
            };
            spans.extend([
                Span::styled(format!("{left}{keys}{right}"), key),
                Span::raw(" "),
                Span::styled(label.clone(), caption),
            ]);
        }
    }
    Line::from(spans)
}

/// Renders a view's wrapped footer `rows` into `area`.
fn render_footer(frame: &mut ratatui::Frame<'_>, rows: &[Vec<Hint>], area: Rect, palette: Palette) {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let footer: Vec<Line<'_>> = rows
        .iter()
        .map(|row| hint_line(row, dim, palette))
        .collect();
    frame.render_widget(Paragraph::new(footer), area);
}

/// Overpaints each real peek row's full-width line over its emptied `Service` cell, so the
/// rail right-flushes to the list's edge as in the run tree. A row's screen `y` is the body
/// top, one for the column header, then its distance below the scroll `offset`. The `empty`
/// placeholder has no rail and is not overpainted.
fn render_peek_rails(
    frame: &mut ratatui::Frame<'_>,
    view: &ListView,
    table: Rect,
    offset: usize,
    palette: Palette,
) {
    for (d, row) in view.rows.iter().enumerate() {
        // The status keys the ST glyph's hue.
        let RowKind::Peek {
            status: Some(status),
        } = row.kind
        else {
            continue;
        };
        // Only rows in the visible window; the header eats the first body row.
        if d < offset {
            continue;
        }
        let below_header = 1 + (d - offset) as u16;
        if below_header >= table.height {
            continue;
        }
        let rect = Rect {
            x: table.x,
            y: table.y + below_header,
            width: table.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(peek_row_spans(row.service.as_str(), status, palette)),
            rect,
        );
    }
}

/// Overpaints the `Queues` header and lane rows across the list's full content width, so the
/// section reads as its own table rather than clipping to the `Service` column. A lane hues
/// its `Usage` runs from the badge roles the rows above state; the header wears the list's
/// column-header style. A lane no run holds recedes as a stopped row does, through
/// [`lane_line_style`]. The spans are built from the composed string and only then clipped
/// span-wise: eliding the string first would invalidate the byte offsets [`UsageRanges`]
/// address. Each row keeps its selection style, so a selected lane wears the bar across the
/// whole width.
fn render_queue_rows(
    frame: &mut ratatui::Frame<'_>,
    view: &ListView,
    table: Rect,
    offset: usize,
    palette: Palette,
) {
    for (d, row) in view.rows.iter().enumerate() {
        // The header spells no bar to hue.
        let usage = match &row.kind {
            RowKind::QueuesHeader => None,
            RowKind::Queue {
                usage,
                held,
                waiting,
                ..
            } => Some((usage, (*held, *waiting))),
            _ => continue,
        };
        // Only rows in the visible window; the header eats the first body row.
        if d < offset {
            continue;
        }
        let below_header = 1 + (d - offset) as u16;
        if below_header >= table.height || table.width == 0 {
            continue;
        }
        let rect = Rect {
            y: table.y + below_header,
            height: 1,
            ..table
        };
        let selected = Some(d) == view.selected;
        let spans = match usage {
            None => vec![Span::raw(row.service.clone())],
            Some((usage, counts)) => {
                queue_lane_spans(row.service.as_str(), usage, counts, selected, palette)
            }
        };
        let style = match usage {
            None => row_style(selected, palette).patch(column_header_style(palette)),
            Some((_, (held, _))) => lane_line_style(held, selected, palette),
        };
        frame.render_widget(
            Paragraph::new(Line::from(elide_spans(spans, rect.width as usize))).style(style),
            rect,
        );
    }
}

/// Clips `spans` to `budget` display cells span-wise: whole spans while they fit, then the
/// crossing one cut with a trailing `…`. Clipping spans rather than the string keeps the
/// [`UsageRanges`] valid, so the bar's hues survive a clip. A line that fits comes back
/// unchanged.
fn elide_spans(spans: Vec<Span<'static>>, budget: usize) -> Vec<Span<'static>> {
    let width = |span: &Span<'_>| span.content.as_ref().width();
    if spans.iter().map(width).sum::<usize>() <= budget {
        return spans;
    }
    if budget == 0 {
        return Vec::new();
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut spent = 0usize;
    for (i, span) in spans.iter().enumerate() {
        let w = width(span);
        // Strictly less: one cell is always left for the crossing span's `…`.
        if spent + w < budget {
            spent += w;
            out.push(span.clone());
            continue;
        }
        // Fed the rest of the line, so the helper always sees an overrun and spends its last
        // cell on the `…`.
        let tail: String = spans[i..].iter().map(|s| s.content.as_ref()).collect();
        out.push(Span::styled(
            treeview::truncate_width(&tail, budget - spent),
            span.style,
        ));
        break;
    }
    out
}

/// The least table scroll offset that keeps the selected service's trailing peek rows on
/// screen, or `None` without a peek. ratatui only moves the offset to keep the selected row
/// visible, and peek rows are not selectable, so a last service's peek would spill below the
/// floor. Capped at `selected`, so the service itself never scrolls off the top.
fn peek_floor_offset(rows: &[Row], selected: usize, body_rows: usize) -> Option<usize> {
    let mut tail = selected;
    while tail + 1 < rows.len() && matches!(rows[tail + 1].kind, RowKind::Peek { .. }) {
        tail += 1;
    }
    if tail == selected {
        return None; // the selected row carries no trailing peek — nothing to bias.
    }
    // Never past `selected`, so ratatui keeps the pre-set offset across the render.
    Some((tail + 1).saturating_sub(body_rows).min(selected))
}

/// The height of a run-view pane's title band, the same `title + spacer` every pinned title
/// uses.
const PANE_TITLE_ROWS: u16 = TITLE_ROWS;

/// The run view's band geometry, computed once from the terminal `area` and `footer_h`, so
/// the viewport stamps and the render read one source. Every quantity saturates, so a tiny
/// terminal floors a pane to 0 rows.
#[derive(Debug, Clone, Copy)]
struct SplitGeometry {
    /// The pinned list-row header band (title + blank spacer, [`TITLE_ROWS`] tall).
    header: Rect,
    /// The whole tree pane rect (its own title row + body).
    tree: Rect,
    /// The whole log pane rect (its own title row + body).
    log: Rect,
    /// The pinned footer band.
    footer: Rect,
    /// The tree pane's body height (rows), for the cursor re-clamp viewport.
    tree_body_h: usize,
    /// The log pane's body height (rows), for the log scroll viewport.
    log_body_h: usize,
    /// The tree pane's content width (cols) after the scrollbar gutter.
    tree_content_w: usize,
    /// The log pane's content width (cols) after the scrollbar gutter.
    log_content_w: usize,
}

/// The run view's footer as [`Shell::draw_split`] composes it, for the render tests too.
fn run_footer(model: &DashboardModel, focus: Pane, now: Instant, keys: Keys<'_>) -> Vec<Hint> {
    let following = match focus {
        Pane::Tree => model.ui.tree_scroll().is_following(),
        Pane::Log => model.ui.log_scroll().is_following(),
    };
    treeview::split_footer(focus, following, model.flash_message(now).as_deref(), keys)
}

/// Lays the run view out into header, the shown pane and footer. The hidden pane gets a
/// zero-height rect of full width, so its stamped content width stays real.
fn split_geometry(area: Rect, footer_h: u16, focus: Pane) -> SplitGeometry {
    let bands = Layout::vertical([
        Constraint::Length(TITLE_ROWS),
        Constraint::Min(0),
        Constraint::Length(footer_h),
    ])
    .split(area);
    let body = bands[1];
    let empty = Rect::new(body.x, body.y, body.width, 0);
    let (tree, log) = match focus {
        Pane::Tree => (body, empty),
        Pane::Log => (empty, body),
    };
    SplitGeometry {
        header: bands[0],
        tree,
        log,
        footer: bands[2],
        tree_body_h: tree.height.saturating_sub(PANE_TITLE_ROWS) as usize,
        log_body_h: log.height.saturating_sub(PANE_TITLE_ROWS) as usize,
        tree_content_w: pane_content_width(tree.width),
        log_content_w: pane_content_width(log.width),
    }
}

/// A run-view pane's title, always bold: with one pane on screen it is the only thing
/// saying which pane you are in.
fn pane_title(label: &str) -> Paragraph<'static> {
    Paragraph::new(Line::from(Span::styled(
        label.to_owned(),
        Style::default().add_modifier(Modifier::BOLD),
    )))
}

/// Paints the `░` track and `█` thumb down the 1-col `bar_area`; `None` draws nothing.
fn render_scrollbar(frame: &mut ratatui::Frame<'_>, scrollbar: Option<Scrollbar>, bar_area: Rect) {
    let Some(bar) = scrollbar else {
        return;
    };
    let rows = bar_area.height as usize;
    let bar_lines: Vec<Line<'_>> = (0..rows)
        .map(|r| {
            let glyph = if r >= bar.thumb_start && r < bar.thumb_start + bar.thumb_len {
                "█"
            } else {
                "░"
            };
            Line::from(glyph)
        })
        .collect();
    frame.render_widget(
        Paragraph::new(bar_lines).style(Style::default().add_modifier(Modifier::DIM)),
        bar_area,
    );
}

/// Renders the run view's log pane: a scope-aware `Log · <node>` title, then the lines with
/// the scrollbar on the right.
fn render_log_pane(frame: &mut ratatui::Frame<'_>, view: &LogView, area: Rect) {
    let chunks =
        Layout::vertical([Constraint::Length(PANE_TITLE_ROWS), Constraint::Min(0)]).split(area);
    let label = match &view.scope {
        Some(node) => format!("Log · {node}"),
        None => "Log · all".to_owned(),
    };
    frame.render_widget(pane_title(&label), chunks[0]);
    let body = chunks[1];

    let cols = Layout::horizontal([Constraint::Min(0), Constraint::Length(1)]).split(body);
    let text_area = cols[0];
    let bar_area = cols[1];

    let lines: Vec<Line<'_>> = view.lines.iter().map(|l| Line::from(l.clone())).collect();
    frame.render_widget(Paragraph::new(lines), text_area);
    render_scrollbar(frame, view.scrollbar, bar_area);
}

/// Renders the info view: a pinned title, the sections as a grid of bordered panels, and the
/// footer. A second column opens at [`INFO_TWO_COL_MIN_WIDTH`], with a fixed section
/// assignment; a long value ellipsizes inside its panel rather than collapsing the page.
fn render_info(frame: &mut ratatui::Frame<'_>, view: &InfoView, palette: Palette) {
    let area = frame.area();
    let footer = footer_rows(&view.footer, area.width, area.height);

    let chunks = Layout::vertical([
        Constraint::Length(TITLE_ROWS),
        Constraint::Min(0),
        Constraint::Length(footer.len() as u16),
    ])
    .split(area);
    frame.render_widget(
        Paragraph::new(Line::from(format!("{} ", view.title))),
        chunks[0],
    );

    // Labels dim and values full-intensity; the `State` row's badge hue is the page's one
    // coloured accent.
    let dim = Style::default().add_modifier(Modifier::DIM);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let state_style = badge_style(view.state_badge, false, palette);
    let state_glyph = view.state_badge.glyph();

    // Inset by one column each side, so no panel border touches the terminal perimeter.
    let body = chunks[1].inner(Margin::new(1, 0));

    // The full-width `About` band, not a row inside Overview, whose narrow column would
    // ellipsize a sentence into uselessness. With no description no row is spent on it.
    let band = view
        .about
        .as_deref()
        .map(|text| wrap_about(text, body.width.saturating_sub(2) as usize))
        .filter(|rows| !rows.is_empty());
    let (band_area, body) = match &band {
        Some(rows) => {
            let split = Layout::vertical([
                Constraint::Length(rows.len() as u16 + 2),
                Constraint::Min(0),
            ])
            .split(body);
            (Some(split[0]), split[1])
        }
        None => (None, body),
    };
    if let (Some(rows), Some(area)) = (&band, band_area) {
        // A section's panel, but neutral: `State` stays the page's one coloured accent.
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(format!(" {ABOUT_HEADER} "), bold));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let lines: Vec<Line<'_>> = rows.iter().map(|row| Line::from(row.clone())).collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }

    let cols = if body.width >= INFO_TWO_COL_MIN_WIDTH {
        2
    } else {
        1
    };

    // A fixed section-to-column assignment, so the layout does not reflow with content.
    let mut columns: Vec<Vec<&InfoSection>> = vec![Vec::new(); cols];
    for section in &view.sections {
        let target = if cols == 2 {
            info_section_column(&section.header)
        } else {
            0
        };
        columns[target].push(section);
    }

    // Equal columns, each stacking its panels at their own row count plus borders, with a
    // trailing `Min(0)` soaking the slack.
    let areas = Layout::horizontal(vec![Constraint::Fill(1); cols])
        .spacing(INFO_COL_GUTTER)
        .split(body);
    for (col, col_area) in columns.iter().zip(areas.iter()) {
        let constraints: Vec<Constraint> = col
            .iter()
            .map(|s| Constraint::Length(s.rows.len() as u16 + 2))
            .chain(std::iter::once(Constraint::Min(0)))
            .collect();
        let panels = Layout::vertical(constraints).split(*col_area);
        for (section, panel) in col.iter().zip(panels.iter()) {
            // No `Padding`, unlike the popup dialogs: a gutter would cost two field rows per
            // panel across the whole grid, where a modal pays it once.
            let block = Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(format!(" {} ", section.header), bold));
            let inner = block.inner(*panel);
            frame.render_widget(block, *panel);
            let lines =
                section_body_lines(section, inner.width as usize, dim, state_style, state_glyph);
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }

    render_footer(frame, &footer, chunks[2], palette);
}

/// The grid column a section renders in when two-up: `Trigger` and `Usage` right, the rest
/// left.
fn info_section_column(header: &str) -> usize {
    match header {
        "Trigger" | "Usage" => 1,
        _ => 0,
    }
}

/// One panel's body lines: each `Field` a `label  value` line, padded to this panel's own
/// widest label and ellipsized inside the panel; each `Pair` two short scalars two-up. Labels
/// dim, values full-intensity, and the `State` row in its badge's hue.
fn section_body_lines(
    section: &InfoSection,
    inner_w: usize,
    dim: Style,
    state_style: Style,
    state_glyph: char,
) -> Vec<Line<'static>> {
    let field_label_w = section
        .rows
        .iter()
        .filter_map(|row| match row {
            InfoRow::Field((label, _)) => Some(label.chars().count()),
            InfoRow::Pair(_) => None,
        })
        .max()
        .unwrap_or(0);
    let pair_label_w = section
        .rows
        .iter()
        .filter_map(|row| match row {
            InfoRow::Pair(cells) => Some(cells),
            InfoRow::Field(_) => None,
        })
        .flat_map(|cells| cells.iter())
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0);
    let pair_first_w = section
        .rows
        .iter()
        .filter_map(|row| match row {
            InfoRow::Pair([(_, value), _]) => Some(pair_label_w + 1 + value.chars().count()),
            InfoRow::Field(_) => None,
        })
        .max()
        .unwrap_or(0);

    let mut lines: Vec<Line<'_>> = Vec::new();
    for row in &section.rows {
        match row {
            InfoRow::Field((label, value)) => {
                // Ellipsized, so it clips inside the panel and never overwrites a border.
                if label == "State" {
                    // The badge glyph and its space eat two cells of the value budget.
                    let budget = inner_w.saturating_sub(field_label_w + 3 + 2);
                    lines.push(Line::from(vec![
                        Span::styled(format!("{label:<field_label_w$}   "), dim),
                        Span::styled(format!("{state_glyph} "), state_style),
                        Span::styled(treeview::truncate_width(value, budget), state_style),
                    ]));
                } else {
                    let budget = inner_w.saturating_sub(field_label_w + 3);
                    lines.push(Line::from(vec![
                        Span::styled(format!("{label:<field_label_w$}   "), dim),
                        Span::raw(treeview::truncate_width(value, budget)),
                    ]));
                }
            }
            InfoRow::Pair([(la, va), (lb, vb)]) => {
                // Two short scalars two-up, never truncated.
                let used = pair_label_w + 1 + va.chars().count();
                let gap = pair_first_w.saturating_sub(used) + 3;
                lines.push(Line::from(vec![
                    Span::styled(format!("{la:<pair_label_w$} "), dim),
                    Span::raw(va.clone()),
                    Span::raw(" ".repeat(gap)),
                    Span::styled(format!("{lb:<pair_label_w$} "), dim),
                    Span::raw(vb.clone()),
                ]));
            }
        }
    }
    lines
}

/// Renders the run view's tree pane: its title, then one full-width line per visible row,
/// with the scrollbar on the right.
fn render_tree_pane(frame: &mut ratatui::Frame<'_>, view: &TreeView, area: Rect, palette: Palette) {
    let chunks =
        Layout::vertical([Constraint::Length(PANE_TITLE_ROWS), Constraint::Min(0)]).split(area);
    frame.render_widget(pane_title("Tree"), chunks[0]);
    let body = chunks[1];

    // The pure layer budgeted against this same reduced width, so the rail never overwrites
    // the scrollbar gutter.
    let cols = Layout::horizontal([Constraint::Min(0), Constraint::Length(1)]).split(body);
    let text_area = cols[0];
    let bar_area = cols[1];
    let pane_w = text_area.width as usize;

    let rows: Vec<Line<'_>> = view
        .rows
        .iter()
        .map(|row| match row {
            TreeVisibleRow::Node(node) => tree_row_line(node, pane_w, palette),
            TreeVisibleRow::Body(body) => tree_body_line(body),
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), text_area);
    render_scrollbar(frame, view.scrollbar, bar_area);
}

/// Renders the run view's pinned list-row header: the run service's row as a one-row
/// `Table` through [`render_row`] and the list's own constraints, with no column-header
/// line, so it cannot drift from the row it mirrors. `area.width` is the terminal width,
/// so it sheds exactly what the list sheds.
fn render_split_header(
    frame: &mut ratatui::Frame<'_>,
    header_row: &Row,
    cols: &[Column],
    area: Rect,
    palette: Palette,
) {
    let content = service_cell_content_width(header_row);
    let widths: Vec<Constraint> = cols
        .iter()
        .map(|c| column_constraint(*c, content, area.width))
        .collect();
    let service_w = column_render_width(Column::Service, content, area.width);
    let table = Table::new(
        vec![render_row(
            header_row, cols, false, palette, area.width, service_w,
        )],
        widths,
    )
    .column_spacing(COLUMN_SPACING)
    .flex(Flex::Start);
    frame.render_widget(table, area);
}

/// Renders the run view: the header, the one shown pane, and the single footer.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is one piece of the run view, borrowed from its own owner for this draw"
)]
fn render_split(
    frame: &mut ratatui::Frame<'_>,
    header_row: &Row,
    cols: &[Column],
    tree: &TreeView,
    log: &LogView,
    footer: &[Hint],
    focus: Pane,
    palette: Palette,
) {
    let area = frame.area();
    let footer_lines = footer_rows(footer, area.width, area.height);
    let geom = split_geometry(area, footer_lines.len() as u16, focus);

    render_split_header(frame, header_row, cols, geom.header, palette);
    match focus {
        Pane::Tree => render_tree_pane(frame, tree, geom.tree, palette),
        Pane::Log => render_log_pane(frame, log, geom.log),
    }

    render_footer(frame, &footer_lines, geom.footer, palette);
}

/// One run-tree row as a single full-width [`Line`]: the dim gutter, the label, a pad in the
/// label's style so no dim run crosses a selected band, then the rail cells. The pad fills
/// `pane_w` minus the drawn spans, so `ST` lands on the fixed right column.
fn tree_row_line(row: &TreeRow, pane_w: usize, palette: Palette) -> Line<'static> {
    let gutter = gutter(row);
    let gutter_w = UnicodeWidthStr::width(gutter.as_str());
    let label_w = UnicodeWidthStr::width(row.label.as_str());
    let rail = tree_rail_spans(row, palette);
    let rail_w: usize = rail
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let pad = pane_w.saturating_sub(gutter_w + label_w + rail_w);
    let mut spans = vec![
        Span::styled(gutter, GUTTER_STYLE),
        Span::styled(row.label.clone(), tree_label_style(row.selected, palette)),
        Span::styled(" ".repeat(pad), tree_label_style(row.selected, palette)),
    ];
    spans.extend(rail);
    Line::from(spans)
}

/// One run-tree body row, all dim: the gutter and `▏ ` bar, then the line or `… N more`.
fn tree_body_line(body: &BodyRow) -> Line<'static> {
    let text = match &body.kind {
        BodyKind::Line(text) => text.clone(),
        BodyKind::More(n) => more_text(*n),
    };
    Line::from(vec![
        Span::styled(body_gutter(&body.guides), GUTTER_STYLE),
        Span::styled(text, GUTTER_STYLE),
    ])
}

/// The rail spans for a row: the present `OUT`/`TOOK` cells and the `ST` cell, as the pure
/// layer measured them. A selected row brightens the cells, so it reads as one band.
fn tree_rail_spans(row: &TreeRow, palette: Palette) -> Vec<Span<'static>> {
    let mut cells: Vec<Span<'static>> = Vec::new();
    if !row.out_cell.is_empty() {
        cells.push(Span::styled(
            row.out_cell.clone(),
            rail_cell_style(row.selected, palette),
        ));
    }
    if !row.took_cell.is_empty() {
        cells.push(Span::styled(
            row.took_cell.clone(),
            rail_cell_style(row.selected, palette),
        ));
    }
    cells.push(status_cell(
        row.status,
        row.recovered,
        row.selected,
        palette,
    ));
    let mut spans = Vec::with_capacity(cells.len() * 2);
    for (i, cell) in cells.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(cell);
    }
    spans
}

/// The `ST` cell for a row, the only coloured cell on it, so a failing `✗` is where the eye
/// lands.
fn status_cell(
    status: NodeStatus,
    recovered: bool,
    selected: bool,
    palette: Palette,
) -> Span<'static> {
    Span::styled(
        status_glyph(status, recovered).to_owned(),
        status_style(status, recovered, selected, palette),
    )
}

/// The indent a dialog's listed item carries inside the popup gutter; prose and notes stay
/// flush.
const DIALOG_ITEM_INDENT: &str = "  ";

/// One listed item in a dialog body.
fn dialog_item_line(text: &str) -> Line<'static> {
    Line::from(format!("{DIALOG_ITEM_INDENT}{text}"))
}

/// A confirm-modal target line: the name behind its status diamond, through the same
/// [`card_mark`] as the list, a family by its base. A name the model does not hold falls back
/// to the bare name.
fn confirm_target_line<'a>(model: &DashboardModel, name: &str) -> Line<'a> {
    match model.row_card(name) {
        Some(card) => dialog_item_line(&format!("{} {name}", card_mark(card).glyph())),
        None => dialog_item_line(name),
    }
}

/// The tail every draw closure ends with: the capturing overlay, the night ground under
/// every cell no role hued, then the wide-glyph pin, which must see the finished frame.
fn finish_frame(
    frame: &mut ratatui::Frame<'_>,
    model: &DashboardModel,
    palette: Palette,
    keys: Keys<'_>,
) {
    render_overlays(frame, model, palette, keys);
    palette::paint_ground(frame.buffer_mut(), palette);
    pin_wide_glyph_widths(frame.buffer_mut());
}

/// Declares on every wide VS16 cell of the finished frame the width `unicode-width` measured,
/// the width the layout budgets against. Otherwise ratatui's diff re-emits a VS16 glyph's
/// trailing column (a workaround for terminals that fail to blank it) with no `MoveTo`, so
/// on a terminal that paints the glyph two wide the rest of the row lands one column right
/// until something repaints it. `ForcedWidth` makes the diff skip that column, so the next
/// cell gets its `MoveTo`. The trade: a terminal that ignores VS16 keeps one stale cell
/// rather than a misaligned row. Whole-frame, so no surface has to remember it.
fn pin_wide_glyph_widths(buf: &mut ratatui::buffer::Buffer) {
    for cell in &mut buf.content {
        let symbol = cell.symbol();
        // The length test skips the blank and ASCII cells the frame is mostly made of.
        if symbol.len() > 1 && symbol.contains('\u{FE0F}') {
            if let Some(width) = NonZeroU16::new(cell.cell_width()).filter(|w| w.get() > 1) {
                cell.set_diff_option(CellDiffOption::ForcedWidth(width));
            }
        }
    }
}

/// Draws the active capturing overlay over the base frame. [`finish_frame`] calls it last in
/// every draw closure, so `?` layers over every view: a second `terminal.draw` could not.
fn render_overlays(
    frame: &mut ratatui::Frame<'_>,
    model: &DashboardModel,
    palette: Palette,
    keys: Keys<'_>,
) {
    // The disconnected overlay outranks help: if help was open when the daemon died, the
    // lost connection is what the operator must see.
    if model.is_disconnected() {
        let lines = vec![Line::from(DISCONNECTED_LINE), Line::from(RECONNECTING_LINE)];
        render_popup(frame, "Disconnected", lines, palette);
    } else if let Some(pending) = model.pending_confirm() {
        // The confirm modal; the verb picks the wording. The keys whiten through
        // `hint_line`, so a service name above them can never dress as a key.
        let (title, lines): (Cow<'_, str>, Vec<Line<'_>>) = match &pending.verb {
            ConfirmVerb::Force => {
                // Two honesty lines before `y`: how many stuck services it hits, and that it
                // kills the running work but abandons a wedged thread, which keeps the
                // service poisoned until that thread finishes.
                let verb = pending.verb.verb();
                let count = pending.targets.len();
                let mut lines: Vec<Line<'_>> = vec![
                    Line::from(format!(
                        "{} {count} {}?",
                        verb.imperative(),
                        verb.noun(count)
                    )),
                    Line::from(""),
                ];
                for name in &pending.targets {
                    lines.push(confirm_target_line(model, name));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(
                    "Force kills the running work & abandons the wedged thread",
                ));
                lines.push(Line::from(
                    "The service reclaims once the abandoned thread finishes",
                ));
                lines.push(Line::from(""));
                lines.push(hint_line(
                    &confirm_hints(keys, "force"),
                    Style::default(),
                    palette,
                ));
                ("Force-stop".into(), lines)
            }
            // The four fan-out gates share one body; the verb only picks its words.
            ConfirmVerb::Run { skipped }
            | ConfirmVerb::Start { skipped }
            | ConfirmVerb::Stop { skipped }
            | ConfirmVerb::Restart { skipped } => fanout_confirm_modal(
                model,
                keys,
                palette,
                &pending.targets,
                *skipped,
                pending.verb.verb(),
            ),
        };
        render_popup(frame, &title, lines, palette);
    } else if model.is_help_open() {
        // Like the footer, the legend drops the rows a drain refuses.
        let hints = help_lines(
            model.ui.view(),
            model.is_flat(),
            keys.quitting(model.is_quitting()),
        );
        let lines = help_overlay_lines(&hints, palette);
        render_popup(frame, "Help", lines, palette);
    }
}

/// The confirm modal's accept and cancel hints, `accept_label` the bare verb (the title
/// already states the scope). From the same `confirm` scope the modal dispatches on, so it
/// never advertises a key it would ignore.
fn confirm_hints(keys: Keys<'_>, accept_label: &str) -> Vec<Hint> {
    [
        keys.hint(act::CONFIRM_ACCEPT, accept_label),
        keys.hint(act::CONFIRM_CANCEL, "cancel"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The shared body of an operator fan-out confirm: `<Verb> N service(s)?`, the targets capped
/// at `NAME_CAP` with a `… and N more` tail, an `N skipped` line so a shorter list does not
/// read as a bug, and the key legend. The title asks the question, since nothing has been
/// sent yet. The body opens and closes on content: [`render_popup`] owns the gutter.
fn fanout_confirm_modal<'a>(
    model: &DashboardModel,
    keys: Keys<'_>,
    palette: Palette,
    targets: &'a [String],
    skipped: usize,
    verb: Verb,
) -> (Cow<'a, str>, Vec<Line<'a>>) {
    const NAME_CAP: usize = 10;
    let count = targets.len();
    let mut lines: Vec<Line<'_>> = Vec::new();
    for name in targets.iter().take(NAME_CAP) {
        lines.push(confirm_target_line(model, name));
    }
    if count > NAME_CAP {
        lines.push(dialog_item_line(&format!(
            "… and {} more",
            count - NAME_CAP
        )));
    }
    if skipped > 0 {
        lines.push(Line::from(""));
        lines.push(Line::from(format!("{skipped} skipped")));
    }
    lines.push(Line::from(""));
    lines.push(hint_line(
        &confirm_hints(keys, &verb.imperative().to_lowercase()),
        Style::default(),
        palette,
    ));
    (
        format!("{} {count} {}?", verb.imperative(), verb.noun(count)).into(),
        lines,
    )
}

/// The `?` overlay's lines: each hint one row, its key column padded to the widest. Keys
/// whiten; a mark note's glyph takes its mark's hue at 24-bit; every other note stays plain.
fn help_overlay_lines(hints: &[Hint], palette: Palette) -> Vec<Line<'static>> {
    let base = Style::default();
    let key_style = lit_key_style(palette);
    // The widest cell across the rows, a `Bare` measured whole.
    let cell_w = hints
        .iter()
        .map(|h| match h {
            Hint::Key { keys, .. } => UnicodeWidthStr::width(keys.as_str()),
            Hint::Note { glyph, .. } => UnicodeWidthStr::width(glyph.as_str()),
            Hint::Bare(s) => UnicodeWidthStr::width(s.as_str()),
            // The overlay carries no category seam.
            Hint::Break => 0,
        })
        .max()
        .unwrap_or(0);
    hints
        .iter()
        .map(|h| match h {
            // The overlay lists the whole keymap, so every hint is live.
            Hint::Key { keys, label, .. } => {
                let pad = cell_w.saturating_sub(UnicodeWidthStr::width(keys.as_str()));
                Line::from(vec![
                    Span::styled(keys.clone(), key_style),
                    Span::styled(format!("{:pad$}  {label}", ""), base),
                ])
            }
            Hint::Note { glyph, label, mark } => {
                let pad = cell_w.saturating_sub(UnicodeWidthStr::width(glyph.as_str()));
                Line::from(vec![
                    Span::styled(glyph.clone(), note_glyph_style(*mark, base, palette)),
                    Span::styled(format!("{:pad$}  {label}", ""), base),
                ])
            }
            Hint::Bare(s) => Line::from(Span::styled(s.clone(), base)),
            Hint::Break => Line::default(),
        })
        .collect()
}

/// Draws a centered popup: recede the whole frame, `Clear` the popup's cells, then a bordered
/// `Block` titled `title` with a two-column, one-row gutter. Every popup goes through here,
/// so they all center, pad and recede alike. Call sites never pad their own `lines`: two
/// gutters would stack. `title` is Sentence case.
fn render_popup(
    frame: &mut ratatui::Frame<'_>,
    title: &str,
    lines: Vec<Line<'_>>,
    palette: Palette,
) {
    let content_w = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(title.chars().count());
    let width = (content_w as u16).saturating_add(6);
    let height = (lines.len() as u16).saturating_add(4);
    let full = frame.area();
    let area = centered_rect(width, height, full);
    let title_style = if palette.on() {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::new(2, 2, 1, 1))
        .title(Span::styled(format!(" {title} "), title_style));
    // Order is the trick: `set_style` patches every painted cell, so the base view recedes;
    // `Clear` then resets the popup's rect, modifier included, so the popup paints undimmed.
    frame.buffer_mut().set_style(full, BACKDROP_RECEDE);
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Centers a `width`×`height` rect within `area`, clamped to it.
fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let [row] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);
    let [cell] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(row);
    cell
}

/// The row style by selection: the selected row carries a background bar plus BOLD under
/// colour, `REVERSED` under `NO_COLOR`. BOLD is a theme-independent second cue for a terminal
/// that renders the bar faintly. No forced fg, so the per-cell status hues survive on the bar.
fn row_style(selected: bool, palette: Palette) -> Style {
    if !selected {
        return Style::default();
    }
    palette.hue(Hue::Selection).map_or_else(
        || Style::default().add_modifier(Modifier::REVERSED),
        |c| Style::default().bg(c).add_modifier(Modifier::BOLD),
    )
}

/// A group header's name style: bold, so it reads as a section title. A modifier only, so it
/// survives `NO_COLOR` and unions over the selection bar; scoped to the `Service` cell, so the
/// group's other cells keep their own recede.
const GROUP_NAME_STYLE: Style = Style::new().add_modifier(Modifier::BOLD);

/// The whole-line style for a peek row: [`recede_style`]'s muted dim, so it recedes even
/// where `DIM` renders weakly, plus italic for the `empty` placeholder, which reads as a
/// deliberate absence.
fn peek_line_style(empty: bool, palette: Palette) -> Style {
    let base = if palette.on() {
        recede_style(true, false, palette)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    if empty {
        base.add_modifier(Modifier::ITALIC)
    } else {
        base
    }
}

/// Splits a peek row's prefix at its first `▏ ` body bar: a grouped member's leading guide
/// takes [`connector_style`], so the `│` column runs unbroken from service to peek, and only
/// the body recedes. A guideless peek stays one dim span. The first `▏ ` is always the
/// gutter's, so a label embedding one cannot move the seam.
fn peek_prefix_spans(prefix: &str, empty: bool, palette: Palette) -> Vec<Span<'static>> {
    match prefix.split_once(TREE_BODY_BAR) {
        Some((guide, body)) if !guide.is_empty() => vec![
            Span::styled(guide.to_owned(), connector_style(palette)),
            Span::styled(
                format!("{TREE_BODY_BAR}{body}"),
                peek_line_style(empty, palette),
            ),
        ],
        _ => vec![Span::styled(
            prefix.to_owned(),
            peek_line_style(empty, palette),
        )],
    }
}

/// Emits `cell` as a byte partition of spans, each of `runs` in its own style and the rest
/// raw, so the spans concatenate back to `cell` and no measured column moves. `runs` must be
/// ascending and disjoint; an empty run is skipped, and a bad one degrades to one flat span,
/// loud in debug builds.
fn styled_partition(cell: &str, runs: &[(Range<usize>, Style)]) -> Vec<Span<'static>> {
    let flat = || vec![Span::raw(cell.to_owned())];
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut at = 0usize;
    for (range, style) in runs {
        if range.is_empty() {
            continue;
        }
        debug_assert!(
            range.start >= at,
            "the runs of a partition are ascending and disjoint: {range:?} after {at}"
        );
        let (Some(gap), Some(run)) = (cell.get(at..range.start), cell.get(range.clone())) else {
            return flat();
        };
        if !gap.is_empty() {
            spans.push(Span::raw(gap.to_owned()));
        }
        spans.push(Span::styled(run.to_owned(), *style));
        at = range.end;
    }
    if at == 0 {
        return flat();
    }
    if at < cell.len() {
        spans.push(Span::raw(cell[at..].to_string()));
    }
    spans
}

/// Splits a lane row's line into styled runs: held cells take `▶ Busy`'s style, waiting pips
/// `▷ Queued`'s, and the free cells and the fence recede. The styles are asked of
/// [`badge_style`] and [`recede_style`], never re-spelled, so re-hueing a badge moves the bar.
/// At 24-bit the lead and the fence are faint, the free cells take their own dark tone, and a
/// `Held` or `Waiting` count above 0 takes its run's hue; on the selection bar the quiet runs
/// keep the recede, since a dark tone sinks into the bar. The ranges come from the layout: a
/// lane name could spell any of those glyphs. A zero count takes the row's tone, which is the
/// ground on a lane in use and faint on a lane no run holds, whose line recedes as a stopped
/// row does ([`lane_line_style`]).
fn queue_lane_spans(
    cell: &str,
    usage: &UsageRanges,
    (held, waiting): (usize, usize),
    selected: bool,
    palette: Palette,
) -> Vec<Span<'static>> {
    let recede = recede_style(true, selected, palette);
    let held_style = badge_style(Badge::Busy, selected, palette);
    let waiting_style = badge_style(Badge::Queued, selected, palette);
    if !palette.truecolor() {
        let runs = [
            (usage.held.clone(), held_style),
            (usage.free.clone(), recede),
            (usage.fence.clone(), recede),
            (usage.waiting.clone(), waiting_style),
        ];
        return styled_partition(cell, &runs);
    }
    let quiet = |style: Style| if selected { recede } else { style };
    let faint = quiet(fg_style(palette, Hue::Faint));
    // A zero count takes the row's tone, so only a lane in use draws a hued number.
    let count = |n: usize, role: Hue| {
        if n > 0 {
            fg_style(palette, role)
        } else {
            Style::default()
        }
    };
    let runs = [
        (usage.lead.clone(), faint),
        (usage.held.clone(), held_style),
        (usage.free.clone(), quiet(tone_style(palette, Tone::Free))),
        (usage.fence.clone(), faint),
        (usage.waiting.clone(), waiting_style),
        (usage.held_count.clone(), count(held, Hue::Accent)),
        (usage.waiting_count.clone(), count(waiting, Hue::PreRun)),
    ];
    styled_partition(cell, &runs)
}

/// Splits a service row's string so its leading tree connector keeps full weight while the
/// content recedes with state. A no-fg guide span would pick up a `Stopped` row's tint
/// through the cascade, so the guide's weight would wobble down a group of stopped members;
/// [`connector_style`] resolves it the same for every badge. A top-level row's blank indent
/// rides the content. A `mark` run, the mark's range and style, follows the connector.
fn service_prefix_spans(
    service: &str,
    mark: Option<(Range<usize>, Style)>,
    palette: Palette,
) -> Vec<Span<'static>> {
    let guide = [TREE_CONNECTOR_MID, TREE_CONNECTOR_LAST]
        .into_iter()
        .find(|guide| service.starts_with(guide))
        .map(|guide| (0..guide.len(), connector_style(palette)));
    let runs: Vec<(Range<usize>, Style)> = guide.into_iter().chain(mark).collect();
    styled_partition(service, &runs)
}

/// A `Service` cell's text fitted to the column's `width`: the displayed name elides through
/// [`treeview::truncate_width`], so the cut shows as `…`, while the lead before it (connector,
/// chevron, mark or group icon, marker) and the copy count after it stay whole. A cell that
/// fits is the row's own. Where the lead and the count leave the name no cell, the whole cell
/// elides instead, so it still never outgrows its column.
fn fit_service_cell(row: &Row, width: u16) -> Cow<'_, str> {
    let width = usize::from(width);
    let service = row.service.as_str();
    if service.width() <= width {
        return Cow::Borrowed(service);
    }
    let parts = service
        .get(..row.name_range.start)
        .zip(service.get(row.name_range.clone()))
        .zip(service.get(row.name_range.end..));
    let Some(((lead, name), tail)) = parts else {
        return Cow::Owned(treeview::truncate_width(service, width));
    };
    match width
        .checked_sub(lead.width() + tail.width())
        .filter(|&budget| budget >= 1)
    {
        Some(budget) => Cow::Owned(format!(
            "{lead}{}{tail}",
            treeview::truncate_width(name, budget)
        )),
        None => Cow::Owned(treeview::truncate_width(service, width)),
    }
}

/// The style of a service row's mark. At 24-bit the hue alone: the parked blue, the
/// accent while it executes, the alarm while it is troubled, faint while it is stopped. Below
/// it the weight baseline applies, as a badge's does, so `NO_COLOR` still tells the marks
/// apart: a troubled mark bold, a stopped one dim. The 16-colour hue layers on top, the accent
/// for a clean mark. A troubled mark removes `DIM`, so on a stopped row it keeps its own
/// weight: trouble outranks off. `selected` lifts a stopped mark's recede with its row's.
fn mark_style(mark: Mark, selected: bool, palette: Palette) -> Style {
    if palette.truecolor() {
        return match mark {
            Mark::Parked => tone_style(palette, Tone::Mark),
            Mark::Executing => fg_style(palette, Hue::Accent),
            Mark::Troubled | Mark::ExecutingTroubled => fg_style(palette, Hue::Alarm),
            Mark::Stopped => fg_style(palette, Hue::Faint),
        };
    }
    let (base, role) = match mark {
        Mark::Parked | Mark::Executing => (Style::default(), Hue::Accent),
        Mark::Troubled | Mark::ExecutingTroubled => (
            Style::default()
                .add_modifier(Modifier::BOLD)
                .remove_modifier(Modifier::DIM),
            Hue::Alarm,
        ),
        // Read the same predicate as the row's line style.
        Mark::Stopped if !stopped_recede(Badge::Stopped, selected) => return Style::default(),
        Mark::Stopped => (Style::default().add_modifier(Modifier::DIM), Hue::Faint),
    };
    palette.hue(role).map_or(base, |c| base.fg(c))
}

/// The style of a [`Hint::Note`]'s glyph over `base`: a note that explains a row mark wears
/// that mark's [`mark_style`], so the legend and the list read one hue; any other note keeps
/// `base`.
fn note_glyph_style(mark: Option<Mark>, base: Style, palette: Palette) -> Style {
    mark.map_or(base, |m| base.patch(mark_style(m, false, palette)))
}

/// Splits a real peek's full-width line so its rightmost `ST` glyph takes the tree's status
/// hue through the shared [`status_cell`] and its guide keeps [`connector_style`]. The line
/// ends with the glyph by construction; if that ever broke it degrades to a flat render.
fn peek_row_spans(service: &str, status: NodeStatus, palette: Palette) -> Line<'static> {
    let glyph = status_glyph(status, false);
    let prefix = service.strip_suffix(glyph).unwrap_or(service);
    let mut spans = peek_prefix_spans(prefix, false, palette);
    spans.push(status_cell(status, false, false, palette));
    Line::from(spans)
}

/// Whether the stopped recede applies: only while the cursor is elsewhere, since a muted fg
/// on the selection bar is the hardest thing on the board to read and the row still says off
/// by shape. The one predicate the line style and the `State` cell share.
fn stopped_recede(badge: Badge, selected: bool) -> bool {
    matches!(badge, Badge::Stopped) && !selected
}

/// The whole-row line style: [`row_style`] with the stopped recede layered over, so a stopped
/// row recedes across the whole line at its badge's weight. Only `stopped`: a crash's red
/// lives in its `State` cell, not flooded across the line. The `DIM` applies under `NO_COLOR`
/// too, where a stopped row has the fewest other cues, and goes at 24-bit, where the faint
/// hue is the recede.
fn row_line_style(badge: Badge, selected: bool, palette: Palette) -> Style {
    let base = row_style(selected, palette);
    if !stopped_recede(badge, selected) {
        return base;
    }
    let receded = if palette.truecolor() {
        base
    } else {
        base.add_modifier(Modifier::DIM)
    };
    palette.hue(Hue::Faint).map_or(receded, |c| receded.fg(c))
}

/// The whole-line style of a queue lane that `held` runs hold. A lane no run holds recedes as
/// a stopped service row does, through [`row_line_style`] for [`Badge::Stopped`]: faint at
/// 24-bit, faint plus `DIM` at 16 colours, `DIM` under `NO_COLOR`, and lifted on the selection
/// bar exactly as a selected stopped row is. A lane one or more runs hold keeps the neutral
/// [`row_style`].
fn lane_line_style(held: usize, selected: bool, palette: Palette) -> Style {
    if held == 0 {
        row_line_style(Badge::Stopped, selected, palette)
    } else {
        row_style(selected, palette)
    }
}

/// One cell of a rendered [`Row`], keyed by its [`Column`], minted through [`aligned_cell`]
/// so its edge is the column's own. `selected` matters to the two recedes that resolve
/// differently on the selection bar; `service_w` is the `Service` column's render width.
fn row_cell(
    row: &Row,
    col: Column,
    selected: bool,
    palette: Palette,
    term_w: u16,
    service_w: u16,
) -> Cell<'_> {
    match col {
        // A group header surfaces only a crash, the one state that must survive a collapse.
        Column::State => match &row.kind {
            RowKind::Service { badge, elapsed, .. } => {
                badge_cell(*badge, elapsed.as_deref(), selected, palette)
            }
            RowKind::Group { crashed: true, .. } => {
                badge_cell(Badge::Crashed, None, selected, palette)
            }
            // A lane's state is its band, overpainted past this column.
            RowKind::Group { crashed: false, .. }
            | RowKind::Peek { .. }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => aligned_cell(Line::from(""), col),
        },
        // The composed string, its leading connector on its own span so the guide keeps full
        // weight while the content recedes.
        // The mark keeps its own look on a receding row too, so a stopped service that failed
        // still shows its alarm.
        // The layout measures the column from these very cells, so a name too wide for it
        // elides here, as the trigger does, against the width the column actually got.
        Column::Service => match &row.kind {
            RowKind::Service {
                mark, mark_range, ..
            } => {
                let fitted = fit_service_cell(row, service_w);
                // The lead is kept whole, so the mark's range still addresses the mark unless
                // the whole cell elided through it; then the mark's run is dropped.
                let kept = fitted
                    .get(mark_range.clone())
                    .is_some_and(|text| row.service.get(mark_range.clone()) == Some(text));
                let mark = kept.then(|| (mark_range.clone(), mark_style(*mark, selected, palette)));
                aligned_cell(
                    Line::from(service_prefix_spans(&fitted, mark, palette)),
                    col,
                )
            }
            // Bold, so the header reads as a section title.
            RowKind::Group { .. } => {
                aligned_cell(Line::from(fit_service_cell(row, service_w)), col)
                    .style(GROUP_NAME_STYLE)
            }
            // An empty peek's guide keeps the connector's weight, so the group `│` reads
            // unbroken; a real peek's cell is emptied and overpainted.
            RowKind::Peek { status: None } => aligned_cell(
                Line::from(peek_prefix_spans(row.service.as_str(), true, palette)),
                col,
            ),
            // Lines that escape the grid whole are emptied here and overpainted by
            // [`render_queue_rows`] or the peek rails.
            RowKind::Peek { status: Some(_) }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => aligned_cell(Line::from(""), col),
        },
        // The app builds the cadence with no knowledge of this width, so it elides here,
        // against the stretched width the column actually got.
        Column::Trigger => aligned_cell(
            trigger_line(
                treeview::truncate_width(row.trigger.as_str(), trigger_col_width(term_w) as usize),
                row_recedes(row, selected),
                palette,
            ),
            col,
        ),
        // Neutral in hue, no alarm-red: a stale age only dims.
        Column::Liveness => {
            aligned_cell(Line::from(row.liveness.as_str()), col).style(time_cell_style(
                &row.liveness,
                row.liveness_stale,
                row_recedes(row, selected),
                selected,
                palette,
            ))
        }
        // A far-off countdown dims the same way.
        Column::Next => aligned_cell(Line::from(row.next.as_str()), col).style(time_cell_style(
            &row.next,
            row.next_far,
            row_recedes(row, selected),
            selected,
            palette,
        )),
    }
}

/// Whether `row` is a stopped service's receding row, whose cells keep the row's recede and
/// add no hue of their own.
fn row_recedes(row: &Row, selected: bool) -> bool {
    matches!(row.kind, RowKind::Service { badge, .. } if stopped_recede(badge, selected))
}

/// A `Trigger` cell's line. At 24-bit a plugin trigger (`@afkd/linear.issue`) splits into its
/// faint `@scope/` and its name in the plugin tone, and every other trigger is secondary text.
/// The split is made on the elided text, so a cut label hues what it shows. A receding row's
/// trigger, and every trigger below 24-bit, takes no hue of its own.
fn trigger_line(text: String, recedes: bool, palette: Palette) -> Line<'static> {
    if !palette.truecolor() || recedes {
        return Line::from(text);
    }
    match text.strip_prefix('@').and_then(|rest| rest.find('/')) {
        Some(slash) => {
            // The scope runs through its `/`: the `@`, the slash's offset in the rest, the `/`.
            let (scope, name) = text.split_at(1 + slash + 1);
            Line::from(vec![
                Span::styled(scope.to_owned(), fg_style(palette, Hue::Faint)),
                Span::styled(name.to_owned(), tone_style(palette, Tone::Plugin)),
            ])
        }
        None => Line::from(Span::styled(text, fg_style(palette, Hue::Secondary))),
    }
}

/// The style of a `Last Activity` or `Next` cell showing `text`: [`recede_style`] when
/// `recede` (a stale age, a far countdown). At 24-bit a fresh or soon cell is muted, one step
/// above the faint recede, except on a receding row, whose recede it keeps, and on the
/// selection bar, where it keeps the row's own look so a fresh cell never reads fainter than a
/// stale one. A blank cell takes no style, so a line overpainted across it keeps the ground.
fn time_cell_style(
    text: &str,
    recede: bool,
    row_recedes: bool,
    selected: bool,
    palette: Palette,
) -> Style {
    if recede {
        return recede_style(true, selected, palette);
    }
    if palette.truecolor() && !text.is_empty() && !row_recedes && !selected {
        return tone_style(palette, Tone::Muted);
    }
    Style::default()
}

/// One neutral [`Row`] as a `ratatui` table row over `cols`: the whole-row line style, with
/// the per-cell styles cascading over it. `term_w` and `service_w`, the `Service` column's
/// render width, bound the two self-eliding cells.
fn render_row<'a>(
    row: &'a Row,
    cols: &[Column],
    selected: bool,
    palette: Palette,
    term_w: u16,
    service_w: u16,
) -> TableRow<'a> {
    // The cursor never sits on a peek, spacer or `Queues` header row.
    let selected = selected
        && !matches!(
            row.kind,
            RowKind::Peek { .. } | RowKind::Spacer | RowKind::QueuesHeader
        );
    // A service row takes its badge-tinted line style, and a lane the stopped recede when no
    // run holds it. Every other kind has no badge and takes the neutral selection style, so a
    // selected lane's bar reads like a service's.
    let line_style = match row.kind {
        RowKind::Service { badge, .. } => row_line_style(badge, selected, palette),
        RowKind::Queue { held, .. } => lane_line_style(held, selected, palette),
        RowKind::Group { .. } | RowKind::Peek { .. } | RowKind::QueuesHeader | RowKind::Spacer => {
            row_style(selected, palette)
        }
    };
    TableRow::new(
        cols.iter()
            .map(|c| row_cell(row, *c, selected, palette, term_w, service_w)),
    )
    .style(line_style)
}

/// The body rows the wrapped footer always leaves: the list's column header, a data row and
/// a margin. Legend overflow past that clips; the table never vanishes.
const FOOTER_BODY_FLOOR: u16 = 3;

/// The height of every view's pinned title band: the title and one blank spacer, so the
/// chrome and the body's first row do not read as one block. The one source for both the
/// layout and [`footer_rows`].
const TITLE_ROWS: u16 = 2;

/// The list's title band: [`TITLE_ROWS`] plus the host-load strip. The strip row is reserved
/// before any sample lands, so the board never jumps.
const LIST_TITLE_ROWS: u16 = TITLE_ROWS + 1;

/// The footer rows the shell renders, the one source of footer geometry for drawing and the
/// viewport stamps. A categorised footer takes the column grid's shortest fitting rung;
/// failing that, the hotkeys hidden behind the help key. An uncategorised footer wraps flat.
/// Capped so the body keeps its [`FOOTER_BODY_FLOOR`].
fn footer_rows(footer: &[Hint], width: u16, term_h: u16) -> Vec<Vec<Hint>> {
    let cap = footer_cap(term_h);
    // A narrow or short terminal hides the hotkeys, never a wide one.
    if let Some(grid) = legend::grid_rows(footer, width as usize).filter(|rows| rows.len() <= cap) {
        return grid;
    }
    // The hide is one row at most, so it always fits the cap.
    if let Some(rows) = legend::hidden_rows(footer) {
        return rows;
    }
    let mut rows = legend::wrap_hints(footer, width as usize);
    rows.truncate(cap);
    rows
}

/// The most rows a footer takes on a `term_h`-row terminal: what the title band and the body's
/// [`FOOTER_BODY_FLOOR`] leave, and always one.
fn footer_cap(term_h: u16) -> usize {
    usize::from(term_h.saturating_sub(TITLE_ROWS + FOOTER_BODY_FLOOR).max(1))
}

/// The height of a title-pinned body, for the render tests' log viewport.
#[cfg(test)]
fn log_body_height(term_h: u16, footer_h: u16) -> usize {
    // title(TITLE_ROWS) + footer(footer_h)
    (term_h as usize).saturating_sub(TITLE_ROWS as usize + footer_h as usize)
}

/// The width of a run-view pane's content: the terminal width minus the scrollbar gutter, the
/// width the pure layer budgets against.
fn pane_content_width(term_w: u16) -> usize {
    (term_w as usize).saturating_sub(1) // scrollbar(1)
}

/// The recede style shared by the `Last Activity` and `Next` cells: a muted fg and `DIM`.
/// Selection-aware: on the colour selection bar a muted fg sinks into the blue, so there it
/// drops the fg and the row's BOLD and lets `DIM` carry the muting. Wherever the fg is
/// dropped, `DIM` still carries the signal. At 24-bit, off the bar, the faint hue alone is the
/// recede, without the `DIM` that would darken it past the tone the night look names.
fn recede_style(recede: bool, selected: bool, palette: Palette) -> Style {
    if !recede {
        return Style::default();
    }
    let base = Style::default().add_modifier(Modifier::DIM);
    if selected && palette.on() {
        // Inherit the row's fg, which reads on the blue, and cancel its BOLD for this cell.
        base.remove_modifier(Modifier::BOLD)
    } else if palette.truecolor() {
        Style::default().fg(palette.always_hue(Hue::Faint))
    } else {
        // Ungated: the one fg afkd paints under `NO_COLOR` too.
        base.fg(palette.always_hue(Hue::Faint))
    }
}

/// The style for the list's tree connectors, a service row's `├─`/`└─` and the `│` on its
/// peek rows, so both draw one weight. Full weight: an explicit `Reset` fg, since a bare span
/// would inherit a `Stopped` row's mute through the cascade, and `DIM` removed, since
/// `Style::patch` applies the removal first. So the column keeps one weight down a group.
fn connector_style(palette: Palette) -> Style {
    let base = Style::default().remove_modifier(Modifier::DIM);
    palette.hue(Hue::Inherit).map_or(base, |c| base.fg(c))
}

/// The style for a run-tree row's status glyph. Bold for a failure or recovery and dim for
/// the rest, so `NO_COLOR` still reads; the hue layers on with colour. A selected row bolds
/// but keeps its hue.
fn status_style(status: NodeStatus, recovered: bool, selected: bool, palette: Palette) -> Style {
    let loud = recovered || matches!(status, NodeStatus::Failed | NodeStatus::Killed);
    // Selection changes weight, never the hue.
    let base = if loud || selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    if !palette.on() {
        return base;
    }
    let role = if recovered {
        Hue::Caution
    } else {
        match status {
            NodeStatus::Ok => Hue::Ok,
            NodeStatus::Failed | NodeStatus::Killed => Hue::Alarm,
            NodeStatus::Skipped | NodeStatus::Running | NodeStatus::Unknown => Hue::Faint,
        }
    };
    palette.hue(role).map_or(base, |c| base.fg(c))
}

/// The style for a run-tree row's `OUT`/`TOOK` cells: dim, or the label's selection style
/// so the selected row brightens as one. `ST` stays the only hued cell.
fn rail_cell_style(selected: bool, palette: Palette) -> Style {
    if selected {
        tree_label_style(true, palette)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

/// The style for a run-tree row's gutter: dim structural scaffolding.
const GUTTER_STYLE: Style = Style::new().add_modifier(Modifier::DIM);

/// The style for a run-tree row's label: normal, or bold (and white with colour) under the
/// cursor.
fn tree_label_style(selected: bool, palette: Palette) -> Style {
    if !selected {
        return Style::default();
    }
    let base = Style::default().add_modifier(Modifier::BOLD);
    palette.hue(Hue::Bright).map_or(base, |c| base.fg(c))
}

/// The floored-second bucket `now` falls in, measured from the session `anchor`: how
/// many whole `cadence` intervals have elapsed since enter. A **pure** function of `now`
/// (never of the last paint instant), so interleaved change-driven paints never shift a
/// later bucket's phase.
fn sample_bucket(anchor: Instant, now: Instant, cadence: Duration) -> u64 {
    (now.saturating_duration_since(anchor).as_millis() / cadence.as_millis().max(1)) as u64
}

/// Whether a new heartbeat bucket has begun since the one `painted`.
fn bucket_due(anchor: Instant, now: Instant, painted: u64, cadence: Duration) -> bool {
    sample_bucket(anchor, now, cadence) > painted
}

/// The clock a redraw renders against: `fresh` iff a new heartbeat bucket has begun since
/// the frame on screen, else `held`. One rule for both clock domains, so inside a bucket no
/// time-derived cell moves and across a boundary they all tick together.
fn quantized<T>(
    anchor: Instant,
    now: Instant,
    painted: u64,
    held: T,
    fresh: T,
    cadence: Duration,
) -> T {
    if bucket_due(anchor, now, painted, cadence) {
        fresh
    } else {
        held
    }
}

/// Whether `event` is a key crossterm made of a late reply the terminal still `owed`, which the
/// event path drops; `owed` walks on past it.
fn swallows_reply(owed: &mut Owed, event: &Event) -> bool {
    match event {
        Event::Key(key) => owed.take_key(&reply_bytes(*key).unwrap_or_default()),
        _ => false,
    }
}

/// The bytes crossterm read to make `key`, inverting its parse for the bytes a reply is made
/// of: a printable ASCII char, uppercase with SHIFT, is its byte, with ALT it follows an `ESC`;
/// a lone `Esc` is `ESC`, and Ctrl+`g` is BEL. `None` for any other key, which no reply makes.
fn reply_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let rest = key.modifiers - KeyModifiers::ALT;
    match key.code {
        KeyCode::Esc if key.modifiers.is_empty() => Some(vec![reply::ESC]),
        KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => Some(vec![reply::BEL]),
        KeyCode::Char(c) if c.is_ascii_graphic() || c == ' ' => {
            let shift = if c.is_ascii_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            let byte = u8::try_from(c).ok()?;
            (rest == shift).then(|| {
                if alt {
                    vec![reply::ESC, byte]
                } else {
                    vec![byte]
                }
            })
        }
        _ => None,
    }
}

/// Translates a terminal event: a key through [`translate_key`], a resize to a repaint. The
/// resize arm sits outside every surface gate, since a capturing surface would swallow it;
/// `draw` re-reads the real geometry. Mouse, paste and focus events are never enabled.
fn translate_event(keymap: &Keymap, ctx: KeyContext, event: &Event) -> Control {
    match event {
        Event::Key(key) => translate_key(keymap, ctx, *key),
        Event::Resize(_, _) => Control::Redraw,
        _ => Control::Continue,
    }
}

/// Translates a key event in the surface that owns the keys: the confirm modal first, so a
/// key meant for it never leaks, then the help overlay, both capturing, then the base views.
fn translate_key(keymap: &Keymap, ctx: KeyContext, key: KeyEvent) -> Control {
    if ctx.confirm {
        // Only y/n/Esc act: a stray key must never confirm a run or force.
        translate_confirm_key(keymap, key)
    } else if ctx.help {
        // Only `?`/Esc dismiss it.
        translate_help_key(keymap, key)
    } else if ctx.log || ctx.tree {
        // The run view owns the whole key surface while open; `tree` routes nav to its pane.
        translate_split_key(keymap, ctx.tree, key)
    } else if ctx.info {
        translate_info_key(keymap, key)
    } else if ctx.typing {
        // Filter typing is the one surface the keymap does not govern: every printable key is
        // input.
        translate_filter_key(key)
    } else {
        translate_list_key(keymap, ctx.queue_row, key)
    }
}

/// Bridges a crossterm [`KeyEvent`] to a config [`KeyChord`], or `None` for a key with no
/// binding vocabulary. The config crate must not know crossterm, so this lives here. The
/// spacebar maps to the named `space` key.
fn chord_of(key: KeyEvent) -> Option<KeyChord> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let token = match key.code {
        KeyCode::Char(' ') => KeyToken::Named(NamedKey::Space),
        KeyCode::Char(c) => KeyToken::Char(c),
        KeyCode::Enter => KeyToken::Named(NamedKey::Enter),
        KeyCode::Esc => KeyToken::Named(NamedKey::Esc),
        KeyCode::Tab => KeyToken::Named(NamedKey::Tab),
        KeyCode::Backspace => KeyToken::Named(NamedKey::Backspace),
        KeyCode::Up => KeyToken::Named(NamedKey::Up),
        KeyCode::Down => KeyToken::Named(NamedKey::Down),
        KeyCode::Left => KeyToken::Named(NamedKey::Left),
        KeyCode::Right => KeyToken::Named(NamedKey::Right),
        KeyCode::PageUp => KeyToken::Named(NamedKey::PageUp),
        KeyCode::PageDown => KeyToken::Named(NamedKey::PageDown),
        _ => return None,
    };
    Some(KeyChord { ctrl, key: token })
}

/// The [`Control`] a resolved keymap action emits: one table over the whole `(scope, name)`
/// pair, since `up` or `back` mean different things per scope. The overview verbs are
/// emitted neutrally for the app to gate. The `queues` lane verbs resolve to the same
/// controls as `+`/`-`, so the drain gate and dispatch are one implementation. The `_` arm
/// can only fire if the config table grew an action the shell forgot to wire.
fn control_for(action: keys::Action) -> Control {
    match action {
        act::QUIT => Control::Quit,
        act::RELOAD => Control::Reload,
        act::HELP => Control::Intent(UiIntent::HelpToggle),
        act::LIST_START => Control::StartSelected,
        act::LIST_STOP => Control::StopSelected,
        act::LIST_RUN => Control::RunSelected,
        act::LIST_RESTART => Control::RestartSelected,
        // A service row toggles its peek, a group header its collapse.
        act::LIST_PEEK => Control::Intent(UiIntent::ToggleCollapse),
        // Unconditional: `TreeOpen` needs no trace.
        act::LIST_OUTPUT => Control::Intent(UiIntent::TreeOpen),
        act::LIST_INFO => Control::Intent(UiIntent::InfoToggle),
        act::LIST_GROUP_COLLAPSE => Control::Intent(UiIntent::GroupCollapse),
        act::LIST_GROUP_EXPAND => Control::Intent(UiIntent::GroupExpand),
        act::LIST_COLLAPSE_ALL => Control::Intent(UiIntent::GroupCollapseAll),
        act::LIST_EXPAND_ALL => Control::Intent(UiIntent::GroupExpandAll),
        // A pure view toggle, so it needs no selection.
        act::LIST_VIEW => Control::Intent(UiIntent::ViewToggle),
        act::LIST_UP => Control::Intent(UiIntent::SelectUp),
        act::LIST_DOWN => Control::Intent(UiIntent::SelectDown),
        act::LIST_FIRST => Control::Intent(UiIntent::SelectFirst),
        act::LIST_LAST => Control::Intent(UiIntent::SelectLast),
        act::LIST_FILTER => Control::Intent(UiIntent::FilterBegin),
        act::LIST_FILTER_CLEAR => Control::Intent(UiIntent::FilterClear),
        // A pure display toggle, so it never reaches the daemon and the drain does not refuse it.
        act::LIST_FILTER_BUSY => Control::Intent(UiIntent::FilterBusyToggle),
        act::LIST_QUEUE_WIDEN | act::QUEUE_ROW_WIDEN => Control::QueueWiden,
        act::LIST_QUEUE_NARROW | act::QUEUE_ROW_NARROW => Control::QueueNarrow,
        act::RUN_FOCUS_NEXT => Control::Intent(UiIntent::RunFocusToggle),
        act::RUN_SCOPE => Control::Intent(UiIntent::RunScopeToggle),
        act::RUN_BACK => Control::Intent(UiIntent::TreeExit),
        act::TREE_UP => Control::Intent(UiIntent::TreeCursorUp),
        act::TREE_DOWN => Control::Intent(UiIntent::TreeCursorDown),
        act::TREE_TOGGLE => Control::Intent(UiIntent::TreeToggleCollapse),
        act::TREE_COLLAPSE => Control::Intent(UiIntent::TreeCollapse),
        act::TREE_EXPAND => Control::Intent(UiIntent::TreeExpand),
        act::TREE_FIRST => Control::Intent(UiIntent::TreeFirst),
        act::TREE_FOLLOW => Control::Intent(UiIntent::TreeFollowToggle),
        act::TREE_FRONTIER => Control::Intent(UiIntent::TreeFollowFrontier),
        act::TREE_EXPAND_ALL => Control::Intent(UiIntent::TreeExpandAll),
        act::TREE_COLLAPSE_ALL => Control::Intent(UiIntent::TreeCollapseAll),
        act::LOG_UP => Control::Intent(UiIntent::LogScrollUp),
        act::LOG_DOWN => Control::Intent(UiIntent::LogScrollDown),
        act::LOG_HALF_UP => Control::Intent(UiIntent::LogHalfPageUp),
        act::LOG_HALF_DOWN => Control::Intent(UiIntent::LogHalfPageDown),
        act::LOG_PAGE_UP => Control::Intent(UiIntent::LogPageUp),
        act::LOG_PAGE_DOWN => Control::Intent(UiIntent::LogPageDown),
        act::LOG_TOP => Control::Intent(UiIntent::LogTop),
        act::LOG_BOTTOM => Control::Intent(UiIntent::LogBottom),
        act::LOG_FOLLOW => Control::Intent(UiIntent::LogFollowToggle),
        act::INFO_BACK => Control::Intent(UiIntent::InfoExit),
        _ => Control::Continue,
    }
}

/// The [`Control`] `chord` resolves to in `scope`, or `None` to fall through to the next.
fn resolve(keymap: &Keymap, scope: Scope, chord: KeyChord) -> Option<Control> {
    keymap
        .action_for(scope, chord)
        .map(|name| control_for((scope, name)))
}

/// Confirms modal keys: accepts or cancels, every other key inert, so the modal is a hard
/// gate. `global` is not consulted, so quit and reload cannot leak through.
fn translate_confirm_key(keymap: &Keymap, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    match keymap.action_for(Scope::Confirm, chord) {
        Some("accept") => Control::ConfirmAccepted,
        Some("cancel") => Control::ConfirmCancelled,
        _ => Control::Continue,
    }
}

/// Help overlay keys: the help chord or `Esc` closes it, everything else is captured so a
/// dismissing key never falls through to the base view.
fn translate_help_key(keymap: &Keymap, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    if keymap.action_for(Scope::Global, chord) == Some("help") {
        Control::Intent(UiIntent::HelpToggle)
    } else if key.code == KeyCode::Esc {
        Control::Intent(UiIntent::HelpClose)
    } else {
        Control::Continue
    }
}

/// Info view keys: the `global` keys, then `info.back`; everything else is inert.
fn translate_info_key(keymap: &Keymap, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    resolve(keymap, Scope::Global, chord)
        .or_else(|| resolve(keymap, Scope::Info, chord))
        .unwrap_or(Control::Continue)
}

/// Runs view keys: `global`, then the `output` frame, then the shown pane's scope. The model's
/// pane guards make a stray key a no-op on the hidden pane.
fn translate_split_key(keymap: &Keymap, tree_focused: bool, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    let pane = if tree_focused {
        Scope::OutputTree
    } else {
        Scope::OutputLog
    };
    resolve(keymap, Scope::Global, chord)
        .or_else(|| resolve(keymap, Scope::Output, chord))
        .or_else(|| resolve(keymap, pane, chord))
        .unwrap_or(Control::Continue)
}

/// Lists keys when not typing: `global`, then `queues` on a lane row, then `overview`.
/// `queues` shadows `overview` and falls through on a miss, so `h`/`l` move the lane while
/// every other overview key keeps working.
fn translate_list_key(keymap: &Keymap, on_queue_row: bool, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    resolve(keymap, Scope::Global, chord)
        .or_else(|| {
            on_queue_row
                .then(|| resolve(keymap, Scope::Queues, chord))
                .flatten()
        })
        .or_else(|| resolve(keymap, Scope::Overview, chord))
        .unwrap_or(Control::Continue)
}

/// Filter-typing keys: Ctrl-C still quits, any other control chord is inert so `Ctrl-R`
/// never types an `r`, and printables build the filter.
fn translate_filter_key(key: KeyEvent) -> Control {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c') if control => Control::Quit,
        KeyCode::Char(_) if control => Control::Continue,
        KeyCode::Esc => Control::Intent(UiIntent::FilterClear),
        KeyCode::Enter => Control::Intent(UiIntent::FilterConfirm),
        KeyCode::Backspace => Control::Intent(UiIntent::FilterPop),
        KeyCode::Char(c) => Control::Intent(UiIntent::FilterPush(c)),
        _ => Control::Continue,
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;
    use crate::keys::testkit::{assert_no_literal_key_survives, stock, total_rebind};
    use crate::palette::SELECTION_BG;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// The [`KeyContext`] of the key surface `name`, the cursor off any lane row unless the
    /// surface is `lane`; `all` sets every flag at once, the precedence chain's worst case.
    fn ctx(name: &str) -> KeyContext {
        let none = KeyContext::default();
        match name {
            "list" => none,
            "lane" => KeyContext {
                queue_row: true,
                ..none
            },
            "typing" => KeyContext {
                typing: true,
                ..none
            },
            "log" => KeyContext { log: true, ..none },
            "tree" => KeyContext { tree: true, ..none },
            "info" => KeyContext { info: true, ..none },
            "help" => KeyContext { help: true, ..none },
            "confirm" => KeyContext {
                confirm: true,
                ..none
            },
            "all" => KeyContext {
                confirm: true,
                help: true,
                typing: true,
                log: true,
                info: true,
                tree: true,
                queue_row: true,
            },
            other => panic!("no key surface {other:?}"),
        }
    }

    /// Every key surface but `all`, by name — the [`ctx`] names a whole-surface sweep walks.
    const SURFACES: [&str; 8] = [
        "list", "lane", "typing", "log", "tree", "info", "help", "confirm",
    ];

    /// Translates a whole terminal `event` in the surface `name`, against the stock keymap.
    fn event_in(name: &str, event: &Event) -> Control {
        translate_event(&Keymap::default(), ctx(name), event)
    }

    #[test]
    fn a_resize_redraws_in_every_surface_including_the_capturing_ones() {
        // A resize is not a key, so no *capturing* surface may swallow it: the confirm modal,
        // the help overlay and filter typing all route keys through translators that return
        // `Continue` for everything they do not bind, and the resize arm sits outside all of
        // them. Every surface must ask for the repaint.
        let geometries = [
            // The documented `visible_columns` ladder rungs (`SERVICE_COL_WANT`), derived: all
            // five columns, no `Trigger`, no `Next Run`…
            (shed_rung(0), 40u16),
            (shed_rung(1), 24),
            (shed_rung(2), 10),
            // …and the degenerate zero area an emulator can report mid-drag. The verdict is
            // payload-independent — `draw` re-reads the real geometry — so even this redraws.
            (0, 0),
        ];
        for surface in SURFACES {
            for (w, h) in geometries {
                assert_eq!(
                    event_in(surface, &Event::Resize(w, h)),
                    Control::Redraw,
                    "a {w}x{h} resize must repaint the {surface}"
                );
            }
            // The non-goal, pinned: nothing else the terminal can send is actionable. Focus
            // reporting is never enabled (`TermGuard::enter`), so this arm stays inert.
            assert_eq!(
                event_in(surface, &Event::FocusGained),
                Control::Continue,
                "a focus event stays inert in the {surface}"
            );
            // Keys still route through `translate_key` untouched — asserted against that
            // function's own output over the same input, so the lift out of `poll_control` is
            // pinned as behaviour-preserving in every surface (and non-vacuous: the stock
            // table below resolves `q` and `y` to real controls).
            for k in [key('q'), key('y'), key('/'), ctrl('c'), code(KeyCode::Esc)] {
                assert_eq!(
                    event_in(surface, &Event::Key(k)),
                    translate_key(&Keymap::default(), ctx(surface), k),
                    "{k:?} in the {surface} must translate as it always did"
                );
            }
        }
    }

    #[test]
    fn every_surface_routes_the_stock_keymap() {
        // The stock keymap, one row per surface and control: every chord in a row must
        // translate to that control on that surface. The capturing surfaces come first in the
        // precedence chain — the confirm modal outranks everything (`all` sets every flag),
        // then help, then filter typing — and each answers only its own keys, leaving the rest
        // inert (`Continue`), so no list verb leaks through. In typing a printable char is
        // filter input, never a command, while `Ctrl+C` still quits. `q` is the single quit
        // key (`Q` is inert); `x` stops (no bare destructive key); `r` restarts and `Ctrl+R`
        // reloads, in the list only; `i` never scrolls; digits and the retired keys are
        // inert. On a lane row `h`/`←` and `l`/`→` resolve through the `queues` scope to the
        // two lane verbs, shadowing two chords of `overview`'s group fold without capturing the
        // surface. Neither lane verb is refused while quitting.
        use KeyCode::{Backspace, Down, Enter, Esc, Left, PageDown, PageUp, Right, Up, F};
        use UiIntent as U;
        let i = Control::Intent;
        let typed = |c: char| (key(c), i(U::FilterPush(c)));
        let rows: Vec<(&str, Vec<KeyEvent>, Control)> = vec![
            ("list", vec![key('q'), ctrl('c')], Control::Quit),
            (
                "list",
                vec![
                    key('Q'),
                    key('S'),
                    key('R'),
                    key('E'),
                    key('C'),
                    key('e'),
                    key('f'),
                    key('z'),
                    key('c'),
                    key('1'),
                    key('9'),
                    key('0'),
                    key('\\'),
                    code(F(5)),
                    ctrl('u'),
                    ctrl('d'),
                ],
                Control::Continue,
            ),
            ("list", vec![key('s')], Control::StartSelected),
            ("list", vec![key('x')], Control::StopSelected),
            ("list", vec![key('t')], Control::RunSelected),
            ("list", vec![key('r')], Control::RestartSelected),
            ("list", vec![ctrl('r')], Control::Reload),
            ("list", vec![key('o')], i(U::TreeOpen)),
            ("list", vec![key('i')], i(U::InfoToggle)),
            ("list", vec![code(Up), key('k')], i(U::SelectUp)),
            ("list", vec![code(Down), key('j')], i(U::SelectDown)),
            ("list", vec![key('g')], i(U::SelectFirst)),
            ("list", vec![key('G')], i(U::SelectLast)),
            ("list", vec![code(Enter), key(' ')], i(U::ToggleCollapse)),
            ("list", vec![key('h'), code(Left)], i(U::GroupCollapse)),
            ("list", vec![key('l'), code(Right)], i(U::GroupExpand)),
            ("list", vec![key('L')], i(U::GroupExpandAll)),
            ("list", vec![key('H')], i(U::GroupCollapseAll)),
            ("list", vec![key('/')], i(U::FilterBegin)),
            ("list", vec![key('?')], i(U::HelpToggle)),
            ("list", vec![code(Esc)], i(U::FilterClear)),
            ("list", vec![key('v')], i(U::ViewToggle)),
            ("list", vec![key('b')], i(U::FilterBusyToggle)),
            ("list", vec![key('+')], Control::QueueWiden),
            ("list", vec![key('-')], Control::QueueNarrow),
            ("lane", vec![key('h'), code(Left)], Control::QueueNarrow),
            ("lane", vec![key('l'), code(Right)], Control::QueueWiden),
            ("lane", vec![key('j')], i(U::SelectDown)),
            ("lane", vec![key('v')], i(U::ViewToggle)),
            ("lane", vec![key('/')], i(U::FilterBegin)),
            ("lane", vec![key('s')], Control::StartSelected),
            ("lane", vec![key('q')], Control::Quit),
            ("typing", vec![code(Backspace)], i(U::FilterPop)),
            ("typing", vec![code(Enter)], i(U::FilterConfirm)),
            ("typing", vec![code(Esc)], i(U::FilterClear)),
            ("typing", vec![ctrl('c')], Control::Quit),
            ("typing", vec![ctrl('r')], Control::Continue),
            ("log", vec![key('o'), code(Esc)], i(U::TreeExit)),
            ("log", vec![code(KeyCode::Tab)], i(U::RunFocusToggle)),
            (
                "log",
                vec![key('h'), key('l'), key('i'), key('r'), key('Q'), key('\\')],
                Control::Continue,
            ),
            ("log", vec![key('k'), code(Up)], i(U::LogScrollUp)),
            ("log", vec![key('j'), code(Down)], i(U::LogScrollDown)),
            ("log", vec![ctrl('u')], i(U::LogHalfPageUp)),
            ("log", vec![ctrl('d')], i(U::LogHalfPageDown)),
            ("log", vec![code(PageUp)], i(U::LogPageUp)),
            ("log", vec![code(PageDown)], i(U::LogPageDown)),
            ("log", vec![key('g')], i(U::LogTop)),
            ("log", vec![key('G')], i(U::LogBottom)),
            ("log", vec![key('f')], i(U::LogFollowToggle)),
            ("log", vec![key('?')], i(U::HelpToggle)),
            ("log", vec![key('q'), ctrl('c')], Control::Quit),
            ("log", vec![ctrl('r')], Control::Reload),
            ("log", vec![key('s')], i(U::RunScopeToggle)),
            ("tree", vec![key('k'), code(Up)], i(U::TreeCursorUp)),
            ("tree", vec![key('j'), code(Down)], i(U::TreeCursorDown)),
            (
                "tree",
                vec![
                    ctrl('u'),
                    ctrl('d'),
                    key('e'),
                    key('E'),
                    key('C'),
                    key('A'),
                    key('z'),
                    key('x'),
                    key('\\'),
                    code(F(2)),
                ],
                Control::Continue,
            ),
            (
                "tree",
                vec![code(Enter), key(' ')],
                i(U::TreeToggleCollapse),
            ),
            ("tree", vec![key('h'), code(Left)], i(U::TreeCollapse)),
            ("tree", vec![key('l'), code(Right)], i(U::TreeExpand)),
            ("tree", vec![key('o'), code(Esc)], i(U::TreeExit)),
            ("tree", vec![code(KeyCode::Tab)], i(U::RunFocusToggle)),
            ("tree", vec![key('g')], i(U::TreeFirst)),
            ("tree", vec![key('f')], i(U::TreeFollowToggle)),
            ("tree", vec![key('G')], i(U::TreeFollowFrontier)),
            ("tree", vec![key('L')], i(U::TreeExpandAll)),
            ("tree", vec![key('H')], i(U::TreeCollapseAll)),
            ("tree", vec![key('?')], i(U::HelpToggle)),
            ("tree", vec![key('q'), ctrl('c')], Control::Quit),
            ("tree", vec![ctrl('r')], Control::Reload),
            ("tree", vec![key('s')], i(U::RunScopeToggle)),
            ("info", vec![key('i'), code(Esc)], i(U::InfoExit)),
            ("info", vec![key('q'), ctrl('c')], Control::Quit),
            ("info", vec![ctrl('r')], Control::Reload),
            ("info", vec![key('?')], i(U::HelpToggle)),
            (
                "info",
                vec![key('Q'), key('j'), key('g'), key('l'), key('o'), key('\\')],
                Control::Continue,
            ),
            ("help", vec![key('?')], i(U::HelpToggle)),
            ("help", vec![code(Esc)], i(U::HelpClose)),
            (
                "help",
                vec![key('q'), key('j'), key('\\')],
                Control::Continue,
            ),
            ("confirm", vec![key('y')], Control::ConfirmAccepted),
            (
                "confirm",
                vec![key('n'), code(Esc)],
                Control::ConfirmCancelled,
            ),
            (
                "confirm",
                vec![key('x'), key('q'), ctrl('c'), key('z'), key('\\')],
                Control::Continue,
            ),
            ("all", vec![key('y')], Control::ConfirmAccepted),
        ];
        let typing = ['q', '?', 'r', 'b', '+', '-', 'd'].map(typed);
        let rows = rows
            .into_iter()
            .flat_map(|(surface, keys, want)| {
                keys.into_iter().map(move |k| (surface, k, want.clone()))
            })
            .chain(typing.into_iter().map(|(k, want)| ("typing", k, want)));
        for (surface, k, want) in rows {
            assert_eq!(
                translate_key(&Keymap::default(), ctx(surface), k),
                want,
                "{k:?} in the {surface}"
            );
        }
        assert!(!quitting_refuses(&Control::QueueWiden));
        assert!(!quitting_refuses(&Control::QueueNarrow));
    }

    #[test]
    fn a_rebind_moves_the_action_and_kills_the_old_chord() {
        // A rebind takes effect: the new chord drives the action, and the stock one does not
        // where nothing else in the view claims it — while every untouched action keeps its
        // stock chord. One row per rebound keymap, each with the chords it must
        // route, through the overview, the log and tree panes, the help overlay and the
        // confirm modal. `Esc` still closes help (its dismissal is not keymap-governed); the
        // modal stays a hard gate, so a `global` key (`q`) never leaks through it; unbinding a
        // control leaves its chord inert. The lane verbs are looked up in `queues` *first*
        // rather than instead, so an unbound or moved lane verb falls through to `overview`'s
        // group fold — which a lane row has no group to fold (`selected_group_target`).
        use KeyCode::{Enter, Esc, Tab};
        use UiIntent as U;
        type Rows = &'static [(Scope, &'static str, &'static [&'static str])];
        let i = Control::Intent;
        let rows: [(Rows, Vec<_>); 10] = [
            (
                &[(Scope::Overview, "view", &["F"])],
                vec![
                    ("list", key('v'), Control::Continue),
                    ("list", key('F'), i(U::ViewToggle)),
                ],
            ),
            (
                &[(Scope::Overview, "filter_busy", &["F"])],
                vec![
                    ("list", key('b'), Control::Continue),
                    ("list", key('F'), i(U::FilterBusyToggle)),
                ],
            ),
            (
                &[
                    (Scope::Overview, "queue_widen", &["W"]),
                    (Scope::Overview, "queue_narrow", &["N"]),
                ],
                vec![
                    ("list", key('+'), Control::Continue),
                    ("list", key('-'), Control::Continue),
                    ("list", key('W'), Control::QueueWiden),
                    ("list", key('N'), Control::QueueNarrow),
                ],
            ),
            (
                &[
                    (Scope::Overview, "queue_widen", &[]),
                    (Scope::Overview, "queue_narrow", &[]),
                ],
                vec![
                    ("list", key('+'), Control::Continue),
                    ("list", key('-'), Control::Continue),
                ],
            ),
            (
                &[
                    (Scope::Overview, "service_stop", &["d"]),
                    (Scope::OutputLog, "half_up", &["u"]),
                ],
                vec![
                    ("list", key('d'), Control::StopSelected),
                    ("list", key('x'), Control::Continue),
                    ("list", key('s'), Control::StartSelected),
                    ("list", key('t'), Control::RunSelected),
                    ("log", key('u'), i(U::LogHalfPageUp)),
                    ("log", ctrl('u'), Control::Continue),
                    ("log", ctrl('d'), i(U::LogHalfPageDown)),
                ],
            ),
            (
                &[(Scope::Global, "help", &["ctrl-h"])],
                vec![
                    ("list", ctrl('h'), i(U::HelpToggle)),
                    ("list", key('?'), Control::Continue),
                    ("help", ctrl('h'), i(U::HelpToggle)),
                    ("help", code(Esc), i(U::HelpClose)),
                    ("help", key('?'), Control::Continue),
                ],
            ),
            (
                &[(Scope::Confirm, "accept", &["a"])],
                vec![
                    ("confirm", key('a'), Control::ConfirmAccepted),
                    ("confirm", key('y'), Control::Continue),
                    ("confirm", key('q'), Control::Continue),
                    ("confirm", key('n'), Control::ConfirmCancelled),
                    ("confirm", code(Esc), Control::ConfirmCancelled),
                ],
            ),
            (
                &[(Scope::OutputTree, "toggle", &["x"])],
                vec![
                    ("tree", key('x'), i(U::TreeToggleCollapse)),
                    ("tree", code(Enter), Control::Continue),
                    ("tree", code(Tab), i(U::RunFocusToggle)),
                    ("tree", key('q'), Control::Quit),
                ],
            ),
            (
                &[(Scope::Queues, "narrow", &[])],
                vec![
                    ("lane", key('h'), i(U::GroupCollapse)),
                    ("lane", key('l'), Control::QueueWiden),
                ],
            ),
            (
                &[
                    (Scope::Queues, "narrow", &[","]),
                    (Scope::Queues, "widen", &["."]),
                ],
                vec![
                    ("lane", key(','), Control::QueueNarrow),
                    ("lane", key('.'), Control::QueueWiden),
                    ("lane", key('h'), i(U::GroupCollapse)),
                ],
            ),
        ];
        for (src, chords) in rows {
            let km = Keymap::rebound(src);
            for (surface, k, want) in chords {
                assert_eq!(
                    translate_key(&km, ctx(surface), k),
                    want,
                    "{k:?} in the {surface} under {src:?}"
                );
            }
        }
    }

    #[test]
    fn panic_hook_stands_down_only_inside_a_recovery_scope() {
        // The trigger/TUI seam: the global terminal-restoring panic hook must NOT
        // restore the terminal for a panic the panicking thread is about to catch
        // itself (a trigger swallowing a unit panic to keep polling, ADR-0024) —
        // otherwise a recovered unit panic drops the live session out of the
        // alternate screen mid-poll. The hook gates on this predicate.
        assert!(
            !panic_hook_stands_down(),
            "a normal panic still restores the terminal"
        );
        let scope = afkd_engine::recover::RecoveryScope::enter();
        assert!(
            panic_hook_stands_down(),
            "inside a RecoveryScope the hook stands down (no teardown mid-session)"
        );
        drop(scope);
        assert!(!panic_hook_stands_down());
    }

    #[test]
    fn each_badge_paints_its_hue_and_weight_on_every_palette() {
        // Observed through the real list render, one board per palette carrying every badge,
        // over names that move a badge's column — wide CJK, a long one, and a **decomposed**
        // one whose `o` + U+0308 is one grapheme in two chars. Each badge cell is read straight
        // off the buffer. With colour OFF the signal survives in the modifier alone: crashed
        // and busy bold, stopped and the pre-run tier dim, idle and the transitional states
        // bare — so the two resting states split normal/DIM. With colour ON the hue is layered
        // over that baseline, never traded for it: busy is the lone cyan accent, the pre-run
        // tier keeps it at sixteen colours (told apart by the dim) and earns its own purple at
        // 24-bit — a different **foreground**, not merely a modifier a terminal may drop — the
        // transitional states pop yellow, and the resting states recede in two shades,
        // visibly distinct side by side. At 24-bit the hue alone carries the recede, so no
        // badge is dimmed there, and the idle dot is the health green.
        use crate::model::{CardModel, DashboardModel};
        let (width, height) = (110u16, 24u16);
        // (a needle on the row, the service, its badge, the badge's glyph)
        let board = [
            ("監", "監視サービス", Badge::Busy, "▶"),
            (
                "groom_backlog",
                "groom_backlog_and_reconcile_kanban",
                Badge::Queued,
                "▷",
            ),
            (
                "wo\u{308}rker",
                "cafe\u{301}_wo\u{308}rker",
                Badge::Checking,
                "◎",
            ),
            ("_backup", "夜間_backup", Badge::Crashed, "✕"),
            ("arming", "arming_daemon", Badge::Starting, "◌"),
            ("draining", "draining_daemon", Badge::Stopping, "■"),
            ("alpha-idle", "alpha-idle", Badge::Idle, "●"),
            ("bravo-stopped", "bravo-stopped", Badge::Stopped, "□"),
        ];
        let cards = board.iter().map(|&(_, name, badge, _)| {
            let mut c = CardModel::seed(name, "kanban", false);
            c.badge = badge;
            c
        });
        let m = DashboardModel::seed("afkd.conf", Instant::now(), cards.collect());
        // The cursor's row would lift a stopped badge; it rests on busy, which is
        // selection-blind and bold either way.
        assert_eq!(m.selected_card().map(|c| c.badge), Some(Badge::Busy));
        let (none, bold, dim) = (Modifier::empty(), Modifier::BOLD, Modifier::DIM);
        let accent = Color::Rgb(0x7a, 0xa2, 0xf7);
        let pre_run = Color::Rgb(0xbb, 0x9a, 0xf7);
        let caution = Color::Rgb(0xe0, 0xaf, 0x68);
        let alarm = Color::Rgb(0xf7, 0x76, 0x8e);
        let ok = Color::Rgb(0x9e, 0xce, 0x6a);
        let faint = Color::Rgb(0x56, 0x5f, 0x89);
        // (palette, badge, fg, modifiers it must carry, modifiers it must not)
        let rows = [
            (Palette::Night, Badge::Crashed, alarm, bold, dim),
            (Palette::Night, Badge::Busy, accent, bold, dim),
            (Palette::Night, Badge::Queued, pre_run, none, bold | dim),
            (Palette::Night, Badge::Checking, pre_run, none, bold | dim),
            (Palette::Night, Badge::Starting, caution, none, bold | dim),
            (Palette::Night, Badge::Stopping, caution, none, bold | dim),
            (Palette::Night, Badge::Idle, ok, none, bold | dim),
            (Palette::Night, Badge::Stopped, faint, none, bold | dim),
            (Palette::Ansi, Badge::Crashed, Color::Red, bold, none),
            (Palette::Ansi, Badge::Busy, Color::Cyan, bold, none),
            (Palette::Ansi, Badge::Queued, Color::Cyan, dim, none),
            (Palette::Ansi, Badge::Checking, Color::Cyan, dim, none),
            (Palette::Ansi, Badge::Starting, Color::Yellow, none, none),
            (Palette::Ansi, Badge::Stopping, Color::Yellow, none, none),
            (Palette::Ansi, Badge::Idle, Color::Gray, none, dim),
            (Palette::Ansi, Badge::Stopped, Color::DarkGray, dim, none),
            (Palette::Plain, Badge::Crashed, Color::Reset, bold, none),
            (Palette::Plain, Badge::Busy, Color::Reset, bold, none),
            (Palette::Plain, Badge::Queued, Color::Reset, dim, none),
            (Palette::Plain, Badge::Checking, Color::Reset, dim, none),
            (
                Palette::Plain,
                Badge::Starting,
                Color::Reset,
                none,
                bold | dim,
            ),
            (
                Palette::Plain,
                Badge::Stopping,
                Color::Reset,
                none,
                bold | dim,
            ),
            (Palette::Plain, Badge::Idle, Color::Reset, none, bold | dim),
            (Palette::Plain, Badge::Stopped, Color::Reset, dim, none),
        ];
        // The badge cell on its service's own row, so it never latches the header's `●`.
        let look = |buf: &ratatui::buffer::Buffer, badge: Badge| -> (Color, Modifier) {
            let &(needle, _, _, sym) = board.iter().find(|r| r.2 == badge).unwrap();
            let y = (0..height - 1)
                .find(|&y| row_text(buf, y, width).contains(needle))
                .unwrap_or_else(|| panic!("the {badge:?} row renders"));
            let x = (0..width)
                .find(|&x| glyph(buf, x, y) == sym)
                .unwrap_or_else(|| panic!("{sym:?} is not on the {badge:?} row"));
            let cell = buf.cell((x, y)).unwrap();
            (cell.fg, cell.modifier)
        };
        for (palette, badge, fg, must, must_not) in rows {
            let terminal = render_list_buf(&m, width, height, palette);
            let (got_fg, got) = look(terminal.backend().buffer(), badge);
            assert_eq!(got_fg, fg, "{badge:?} ({palette:?}): the hue");
            assert!(
                got.contains(must),
                "{badge:?} ({palette:?}): {got:?} lacks {must:?}"
            );
            assert!(
                !got.intersects(must_not),
                "{badge:?} ({palette:?}): {got:?}"
            );
        }
        let terminal = render_list_buf(&m, width, height, Palette::Ansi);
        let buf = terminal.backend().buffer();
        assert_ne!(
            look(buf, Badge::Idle).0,
            look(buf, Badge::Stopped).0,
            "the resting shades"
        );
    }

    /// A realistic quitting board for the header drain-look tests: a unicode-named service is
    /// mid-run and already `Stopping` — so the header carries a full ` (1 busy)` drain suffix
    /// **and** the list carries a `■ Stopping` badge to read that header against — beside a
    /// long hyphenated armed one and a paused one. The drain is stamped at `m.started` and
    /// returned with a `now` 3h10m later, so `Quitting 3h 10m (1 busy)` is the drain's real
    /// age — a wedged shutdown, the state that actually holds a header this long. The wide
    /// value is deliberate: it gives the span/pad assertions a long segment to measure. The
    /// short end (`Quitting 0s`, where the pad is widest) is pinned by
    /// [`the_header_row_is_drawn_exactly_as_measured`] off this same fixture.
    fn quitting_board() -> (DashboardModel, Instant) {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "lunchbox-promo.conf",
            Instant::now(),
            vec![
                CardModel::seed("stäubchen-north", "webhook", false),
                CardModel::seed("nightly-backup-and-report-rotation", "manual", false),
                CardModel::seed("weekly-report", "cron", false),
            ],
        );
        for event in [
            ServiceEvent::Armed {
                service: "stäubchen-north".into(),
            },
            ServiceEvent::RunStarted {
                service: "stäubchen-north".into(),
            },
            ServiceEvent::Stopping {
                service: "stäubchen-north".into(),
            },
            ServiceEvent::Armed {
                service: "nightly-backup-and-report-rotation".into(),
            },
            ServiceEvent::Paused {
                service: "weekly-report".into(),
                paused: true,
            },
        ] {
            m.apply(event, m.started);
        }
        m.select_initial();
        m.begin_quitting(m.started);
        let now = m.started + Duration::from_mins(190);
        (m, now)
    }

    /// The header's drain segment as drawn: the `[start, end)` column range covering the dot
    /// **and** the left rest, taken from [`plan_header`] over the very view being rendered —
    /// never a re-typed string, so the assertion measures what the shell measured.
    fn drain_segment_cols(view: &ListView, w: u16) -> (u16, u16) {
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let p = plan_header(&view.header, w as usize);
        let start = UnicodeWidthStr::width(p.prefix.as_str())
            + p.skew.as_deref().map_or(0, UnicodeWidthStr::width);
        let end = start
            + UnicodeWidthChar::width(p.dot).unwrap_or(0)
            + UnicodeWidthStr::width(p.left_rest.as_str());
        (start as u16, end as u16)
    }

    #[test]
    fn the_drain_segment_wears_the_stopping_badge_and_running_tints_only_the_dot() {
        // The one segment that says "this daemon is tearing down" reads as a
        // single coloured run — glyph, `Quitting`, the uptime, the inter-word spaces and the
        // `(1 busy)` suffix all carry the hue of the `Stopping` badge, and its glyph *is* that
        // badge's: one fixture, one render, so re-glyphing or re-hueing the badge (the single
        // source) alone fails here rather than drifting silently. The hue neither leaks left
        // into the identity prefix nor swallows the right telemetry cluster. The calm default
        // stays calm: on the same board before `q`, a healthy header is a green dot with plain
        // text — the whole-segment tint is bounded to the tearing-down state on purpose.
        let (w, h) = (120u16, 12u16);
        let (mut m, now) = quitting_board();
        let view = list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = list.backend().buffer();
        let row0 = row_text(buf, 0, w);
        assert!(
            row0.contains("■ Quitting 3h 10m (1 busy)"),
            "the header announces the drain: {row0:?}"
        );
        // The badge cell of the one `Stopping` service, found by scanning the body rows for
        // the `■ Stopping` label rather than pinning a row/column.
        let (badge_x, badge_y) = (2..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .find(|&(x, y)| glyph(buf, x, y) == "■" && row_text(buf, y, w).contains("■ Stopping"))
            .expect("a drained service wears the Stopping badge");
        let hue = cell_fg(buf, badge_x, badge_y);
        assert_eq!(hue, Some(Color::Yellow), "the drain hue today");
        let (start, end) = drain_segment_cols(&view, w);
        assert_eq!(
            glyph(buf, start, 0),
            "■",
            "the header's drain glyph is the badge's"
        );
        for x in start..end {
            assert_eq!(
                cell_fg(buf, x, 0),
                hue,
                "column {x} is untinted in {row0:?}"
            );
        }
        assert_eq!(
            cell_fg(buf, start - 1, 0),
            Some(Color::Reset),
            "the prefix stays plain"
        );
        let right_col = (0..w)
            .rev()
            .find(|&x| !glyph(buf, x, 0).trim().is_empty())
            .expect("the right telemetry cluster is drawn");
        assert!(right_col >= end, "the right cluster sits past the segment");
        assert_eq!(
            cell_fg(buf, right_col, 0),
            Some(Color::Reset),
            "the telemetry is plain"
        );

        m.run_state = RunState::Running; // the same rich board, before `q`
        let view = list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = list.backend().buffer();
        let (start, end) = drain_segment_cols(&view, w);
        assert_eq!(glyph(buf, start, 0), "●");
        assert_eq!(
            cell_fg(buf, start, 0),
            Some(Color::Green),
            "the running dot's accent"
        );
        for x in start + 1..end {
            assert_eq!(
                cell_fg(buf, x, 0),
                Some(Color::Reset),
                "running text at column {x}"
            );
        }
    }

    #[test]
    fn the_header_row_is_drawn_exactly_as_measured() {
        // A glyph is not a colour — under `NO_COLOR` the drain segment still reads
        // `■ Quitting`, carries no hue at all, and the row the shell draws reassembles
        // byte-for-byte from the spans `plan_header` measured, which fill the pane exactly.
        // Held at both ends of the segment: a wedged 3h10m drain, and one that just began —
        // `0s`, the **shortest** segment this header can produce, so the pad is at its widest.
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let (w, h) = (120u16, 12u16);
        let (m, wedged) = quitting_board();
        for (now, segment) in [
            (wedged, "■ Quitting 3h 10m (1 busy)"),
            (m.started, "■ Quitting 0s (1 busy)"),
        ] {
            let view = list_view(&m, now, stock());
            let list = render_list_buf_at(&m, now, w, h, Palette::Plain);
            let buf = list.backend().buffer();
            let row0 = row_text(buf, 0, w);
            assert!(
                row0.contains(segment),
                "the header reads {segment:?}: {row0:?}"
            );
            let (start, end) = drain_segment_cols(&view, w);
            for x in start..end {
                assert_eq!(
                    cell_fg(buf, x, 0),
                    Some(Color::Reset),
                    "a hue at column {x}"
                );
            }
            let p = plan_header(&view.header, w as usize);
            let drawn = format!(
                "{}{}{}{}{}{}",
                p.prefix,
                p.skew.clone().unwrap_or_default(),
                p.dot,
                p.left_rest,
                " ".repeat(p.pad),
                p.right,
            );
            assert_eq!(drawn, row0, "the drawn row is the planned row");
            assert_eq!(
                UnicodeWidthStr::width(p.prefix.as_str())
                    + p.skew.as_deref().map_or(0, UnicodeWidthStr::width)
                    + UnicodeWidthChar::width(p.dot).unwrap_or(0)
                    + UnicodeWidthStr::width(p.left_rest.as_str())
                    + p.pad
                    + UnicodeWidthStr::width(p.right.as_str()),
                w as usize,
                "the measured spans fill the pane exactly at {segment:?}"
            );
        }
    }

    #[test]
    fn help_overlay_whitens_keys_without_brackets() {
        // The `?` help overlay drops the `[…]` — each `Hint::Key`'s cell
        // whitens structurally (bright white under color), the 🪦 orphan `Hint::Note` row
        // stays plain, and no rendered row carries a bracket.
        use crate::model::{Pane, ViewMode};
        for view in [
            ViewMode::List,
            ViewMode::Run {
                service: "svc".into(),
                focus: Pane::Log,
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            let hints = help_lines(&view, false, stock());
            let lines = help_overlay_lines(&hints, Palette::Ansi);
            for (h, line) in hints.iter().zip(&lines) {
                // No bracket glyph renders in any cell.
                for span in &line.spans {
                    assert!(
                        !span.content.contains('[') && !span.content.contains(']'),
                        "help row carries no bracket: {line:?}"
                    );
                }
                // The key cell whitens; the `!` note cell stays plain.
                let white = line.spans.iter().any(|s| s.style.fg == Some(Color::White));
                match h {
                    Hint::Note { .. } => assert!(!white, "the sigil row stays un-whitened"),
                    Hint::Key { .. } => assert!(white, "a key row whitens its key cell"),
                    Hint::Bare(_) | Hint::Break => {}
                }
            }
        }
    }

    /// The styles a key cell paints at `palette`, lit and receded, written out as literals so a
    /// change of tone fails a test rather than moving with the code.
    fn key_cell_literals(palette: Palette) -> (Style, Style) {
        let fg = |c: Color| Style::default().fg(c);
        match palette {
            Palette::Plain => (
                Style::default().add_modifier(Modifier::BOLD),
                Style::default().add_modifier(Modifier::DIM),
            ),
            Palette::Ansi => (
                fg(Color::White),
                fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Palette::Night => (
                fg(Color::Rgb(0xf0, 0xf6, 0xfc)),
                fg(Color::Rgb(0x3b, 0x42, 0x61)),
            ),
            Palette::Day => (
                fg(Color::Rgb(0x1a, 0x1b, 0x26)),
                fg(Color::Rgb(0xa8, 0xae, 0xcb)),
            ),
        }
    }

    /// A footer row holding every cell kind `hint_line` meets: live and dead keys with
    /// multi-word and hyphenated labels, a mark note, and a glued `Bare` carrying a non-ASCII
    /// needle and its clearing key.
    fn every_cell_kind_row() -> Vec<Hint> {
        vec![
            Hint::dim_key("t", "run now"),
            Hint::key("Enter", "peek"),
            Hint::key("x", "force-stop"),
            Hint::dim_key("s", "node output"),
            Hint::mark_note(Mark::Executing, "Executing now"),
            Hint::bare(" · /stäubchen (esc)"),
        ]
    }

    #[test]
    fn hint_line_paints_two_axes() {
        // `hint_line` paints the run and info footers, a flash, the filter prompt and a
        // confirm's legend. On every depth a live key cell lights whole, its key and label in
        // one style, and a key the selection cannot take recedes whole; a note's label, the
        // gaps and the glued prose keep the footer's base. Read off the rendered line, walking
        // the row's hints beside the spans they produced.
        let row = every_cell_kind_row();
        let dim = Style::default().add_modifier(Modifier::DIM);
        // Which spans each depth lights, in painted order: `Plain` first, then `Ansi`.
        let mut lit_masks: Vec<Vec<bool>> = Vec::new();
        for palette in [Palette::Plain, Palette::Ansi, Palette::Night, Palette::Day] {
            let (lit, receded) = key_cell_literals(palette);
            let line = hint_line(&row, dim, palette);
            let mut spans = line.spans.iter();
            let (mut live_cells, mut dead_cells) = (0usize, 0usize);
            for (i, h) in row.iter().enumerate() {
                if i > 0 && legend::gap(&row[i - 1], h) == 2 {
                    let gap = spans.next().expect("the separator span");
                    assert_eq!(gap.style, dim, "{palette:?}: a gap keeps the base");
                }
                match h {
                    Hint::Key { keys, live, .. } => {
                        let key = spans.next().expect("the key span");
                        let label = spans.next().expect("the label span");
                        let want = if *live {
                            live_cells += 1;
                            lit
                        } else {
                            dead_cells += 1;
                            receded
                        };
                        // **Both** spans, so a half-lit or half-receded cell fails here.
                        assert_eq!(
                            (key.style, label.style),
                            (want, want),
                            "{palette:?}: `{keys}` (live={live}) paints its key and label alike"
                        );
                    }
                    Hint::Note { mark, .. } => {
                        let glyph = spans.next().expect("the note's glyph");
                        let label = spans.next().expect("the note's label");
                        assert_eq!(
                            glyph.style,
                            note_glyph_style(*mark, dim, palette),
                            "{palette:?}: the note's glyph wears its mark"
                        );
                        assert_eq!(
                            label.style, dim,
                            "{palette:?}: a note's label keeps the base"
                        );
                    }
                    Hint::Bare(text) => {
                        let span = spans.next().expect("the bare span");
                        assert_eq!(
                            span.style, dim,
                            "{palette:?}: prose keeps the base: {text:?}"
                        );
                    }
                    Hint::Break => {}
                }
            }
            assert_eq!(
                spans.next(),
                None,
                "{palette:?}: every span is accounted for"
            );
            assert_eq!(
                (live_cells, dead_cells),
                (2, 2),
                "{palette:?}: the row exercises both axes"
            );
            // No dynamic text lights, no bracket renders, and the styling drops no character.
            for span in line.spans.iter().filter(|s| s.style == lit) {
                assert!(
                    !span.content.contains("stäubchen"),
                    "{palette:?}: dynamic text is never lit: {:?}",
                    span.content
                );
            }
            let joined: String = line.spans.iter().map(|s| s.content.to_string()).collect();
            assert!(
                !joined.contains('['),
                "{palette:?}: no bracket renders: {joined:?}"
            );
            assert_eq!(
                joined,
                legend::render_text(&row),
                "{palette:?}: the styling drops no character"
            );
            lit_masks.push(line.spans.iter().map(|s| s.style == lit).collect());
        }
        // Under `NO_COLOR` the line carries no hue, and a span bolds exactly where the
        // 16-colour line lights it.
        assert_eq!(
            lit_masks[0], lit_masks[1],
            "NO_COLOR bolds exactly where the 16-colour line lights a key cell"
        );
        for span in &hint_line(&row, dim, Palette::Plain).spans {
            assert_eq!(
                span.style.fg, None,
                "no hue under NO_COLOR on {:?}",
                span.content
            );
        }
    }

    #[test]
    fn a_footer_row_lights_and_recedes_whole_cells_on_every_palette() {
        // Drawn as a frame is drawn, the footer and then the ground, so the ground is seen to
        // repaint neither key style. Every cell of a key cell, its key, the space and its
        // label, carries that cell's one style, and at 24-bit none of them carries `DIM`.
        use ratatui::backend::TestBackend;
        let row = every_cell_kind_row();
        let text = legend::render_text(&row);
        let width = 100u16;
        for palette in [Palette::Plain, Palette::Ansi, Palette::Night, Palette::Day] {
            let (lit, receded) = key_cell_literals(palette);
            let mut terminal = Terminal::new(TestBackend::new(width, 2)).unwrap();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_footer(frame, std::slice::from_ref(&row), area, palette);
                    palette::paint_ground(frame.buffer_mut(), palette);
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            assert_eq!(
                row_text(buf, 0, width).trim_end(),
                text,
                "{palette:?}: the row"
            );
            for (cell_text, want) in [
                ("t run now", receded),
                ("Enter peek", lit),
                ("x force-stop", lit),
                ("s node output", receded),
            ] {
                let at = text.find(cell_text).expect("the cell is in the row");
                let x0 = UnicodeWidthStr::width(&text[..at]) as u16;
                for dx in 0..cell_text.len() as u16 {
                    let cell = buf.cell((x0 + dx, 0)).unwrap();
                    assert_eq!(
                        (cell.fg, cell.modifier),
                        (want.fg.unwrap_or(Color::Reset), want.add_modifier),
                        "{palette:?}: `{cell_text}` cell {dx} wears its cell's one style"
                    );
                    if palette.truecolor() {
                        assert!(
                            !cell.modifier.contains(Modifier::DIM),
                            "{palette:?}: `{cell_text}` carries no DIM at 24-bit"
                        );
                    }
                }
            }
        }
    }

    /// The one-service model with its service armed to `Idle`, the board the info footer
    /// opens over.
    fn idle_service_model() -> DashboardModel {
        use crate::event::ServiceEvent;
        let mut m = one_service_model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            m.started,
        );
        m
    }

    /// The **uncategorised** info-view footer (`i/Esc back`, `? help`, `q quit`) — the one
    /// shape that still reaches [`legend::wrap_hints`] and its truncation.
    fn info_footer() -> Vec<Hint> {
        let mut m = idle_service_model();
        m.apply_intent(UiIntent::InfoToggle);
        info_view(&m, m.started, stock())
            .expect("the info view opens")
            .footer
    }

    #[test]
    fn footer_rows_caps_at_the_body_floor() {
        // The pathological guard: on a short terminal the footer is capped so at least
        // `FOOTER_BODY_FLOOR` rows are left for the body. A categorised footer this narrow is
        // under the ceiling, so it hides its hotkeys — one row at 20×8, comfortably inside the
        // cap of `8 - TITLE_ROWS - 3 = 3`.
        let footer = treeview::split_footer(Pane::Log, false, None, stock());
        assert_eq!(
            footer_rows(&footer, 20, 8)
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            ["? help"],
            "the hide shape fits under the cap",
        );
        // The cap never falls below one row, even on a 1-cell-tall terminal, and the row it
        // keeps is `? help`.
        assert_eq!(
            footer_rows(&footer, 20, 1)
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            ["? help"],
        );
        // The truncation itself now only ever runs on an *uncategorised* footer. Two measured
        // geometries where the cap genuinely bites — the over-wide `i/Esc back` atom takes its
        // own row at 8 — each guarded by a precondition so neither can go vacuous.
        let info = info_footer();
        for (w, h, want) in [(8u16, 7u16, 2usize), (16, 6, 1)] {
            let cap = (h - TITLE_ROWS - FOOTER_BODY_FLOOR).max(1) as usize;
            assert!(
                legend::wrap_hints(&info, w as usize).len() > cap,
                "the info legend wraps past the cap of {cap} at {w}×{h}",
            );
            let mut flat = legend::wrap_hints(&info, w as usize);
            flat.truncate(cap);
            assert_eq!(footer_rows(&info, w, h), flat, "truncated at {w}×{h}");
            assert_eq!(footer_rows(&info, w, h).len(), want);
        }
    }

    /// The armed one-service model under a wide-glyph, namespace-qualified, non-ASCII name —
    /// the shape the row's display-column math has to survive.
    fn idle_unicode_model() -> DashboardModel {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox.stäubchen-north",
                "Every 5m",
                false,
            )],
        );
        m.select_initial();
        m.apply(
            ServiceEvent::Armed {
                service: "lunchbox.stäubchen-north".into(),
            },
            m.started,
        );
        m
    }

    /// The rows of a rendered footer that carry a hotkey — the ladder's rung.
    fn hotkey_rows(rows: &[Vec<Hint>]) -> usize {
        rows.iter()
            .filter(|row| row.iter().any(|h| matches!(h, Hint::Key { .. })))
            .count()
    }

    #[test]
    fn footer_rows_walks_the_ladder_then_hides() {
        // Column by column from 240 down to 20 on the log pane's footer: every width is a rung
        // of the grid ladder or the hide shape — never a flat wrap, never a fourth hotkey row —
        // and the rung count only ever *falls* as the terminal narrows. The ladder's **order**
        // is pinned, not just its membership: the grid wherever it fits, else the hide. Above
        // the footer's 55-col narrowest rung every hint the flat wrap paints is still on
        // screen; below it exactly one key is, and it is `? help`.
        let footer = treeview::split_footer(Pane::Log, false, None, stock());
        let h = 24u16;
        let mut rung = 0usize;
        for w in (20u16..=240).rev() {
            let rows = footer_rows(&footer, w, h);
            let grid = legend::grid_rows(&footer, w as usize);
            let want = grid
                .clone()
                .or_else(|| legend::hidden_rows(&footer))
                .expect("the run footer is categorised, so it always has a shape");
            assert_eq!(rows, want, "at {w} the footer takes the ladder's next rung");
            let painted = hotkey_rows(&rows);
            assert!(painted <= 3, "the ceiling holds at {w}: {rows:?}");
            if grid.is_some() {
                assert!(
                    painted >= rung,
                    "the rung never grows as the terminal widens: {painted} at {w}",
                );
                rung = painted;
            }
            let text = rows
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>()
                .join("\n");
            let keys = [
                "k/j or ↑↓ scroll",
                "Ctrl+U/D ½page",
                "PgUp/PgDn page",
                "g/G top/bot",
                "f follow ○",
                "Tab tree",
                "s scope",
                "o/Esc back",
                "? help",
                "q quit",
            ];
            if w >= 55 {
                for key in keys {
                    assert!(text.contains(key), "{key:?} survives at {w}: {text:?}");
                }
            } else {
                assert_eq!(
                    keys.iter()
                        .copied()
                        .filter(|key| text.contains(key))
                        .collect::<Vec<_>>(),
                    ["? help"],
                    "below the grid only the help key is painted at {w}: {text:?}",
                );
            }
        }
    }

    #[test]
    fn a_badge_change_moves_no_footer_string() {
        // Observed differentially on a real backend: at 80×24 walk one service through `Stopped →
        // Starting → Idle → Busy` and the footer row is **byte-identical** every frame — only
        // the styles move, and the `t` badge's key, ends and label move together. A badge that
        // dropped a key it cannot take would slide the keys right of it left. The fixture is
        // the wide-glyph, namespace-qualified, non-ASCII name, so the row above the footer is a
        // realistic width too.
        type CellLook = (Color, Modifier);
        let (w, h) = (80u16, 24u16);
        let mut m = idle_unicode_model();
        let mut frames: Vec<(Badge, String, Vec<CellLook>)> = Vec::new();
        for badge in [Badge::Stopped, Badge::Starting, Badge::Idle, Badge::Busy] {
            m.cards[0].badge = badge;
            let terminal = render_list_buf(&m, w, h, Palette::Ansi);
            let buf = terminal.backend().buffer();
            // The `t run now` badge's eleven cells, its ` t ` key with its two blank ends, the
            // space and the label: the axis that *should* move.
            let (tx, ty) =
                find_painted(buf, w, h, " t  run now").expect("the `t run now` badge is painted");
            let styles: Vec<CellLook> = (0..11)
                .map(|dx| {
                    buf.cell((tx + dx, ty))
                        .map(|c| (c.fg, c.modifier))
                        .expect("a cell")
                })
                .collect();
            frames.push((badge, row_text(buf, h - 1, w), styles));
        }
        let (_, first_text, _) = &frames[0];
        for (badge, text, _) in &frames {
            assert_eq!(
                text, first_text,
                "{badge:?} repaints the same footer strings"
            );
        }
        // …and the whole badge is what tracks the state: on the `Idle` frame `t` is a bold
        // reversed block beside a dim label, and on the other three its ends, key and label
        // recede together, dark gray and dim, with no block.
        for (badge, _, styles) in &frames {
            let (key, label) = if matches!(badge, Badge::Idle) {
                (
                    (Color::Reset, Modifier::REVERSED | Modifier::BOLD),
                    (Color::Reset, Modifier::DIM),
                )
            } else {
                (
                    (Color::DarkGray, Modifier::DIM),
                    (Color::DarkGray, Modifier::DIM),
                )
            };
            let mut want = vec![key; 3];
            want.push((Color::Reset, Modifier::empty()));
            want.extend([label; 7]);
            assert_eq!(*styles, want, "{badge:?} weights the whole `t` badge");
        }
        assert_ne!(
            frames[1].2, frames[2].2,
            "the styles are what differ between Starting and Idle"
        );
    }

    /// The idle service's five footer badges, as `(key, label)`.
    const FOOTER_BADGES: [(&str, &str); 5] = [
        ("t", "run now"),
        ("o", "output"),
        ("Enter", "peek"),
        ("x", "stop"),
        ("?", "help"),
    ];

    /// The columns one footer badge takes.
    struct BadgeColumns {
        /// The left end, empty with no ends.
        left: Range<u16>,
        /// The key.
        key: Range<u16>,
        /// The right end, empty with no ends.
        right: Range<u16>,
        /// The label, after the space.
        label: Range<u16>,
    }

    /// The columns of each badge in a row of `badges` drawn from column 0 with `end` cells
    /// either side of each key.
    fn badge_columns(badges: &[(&str, &str)], end: u16) -> Vec<BadgeColumns> {
        let mut x = 0u16;
        let mut out = Vec::new();
        for (key, label) in badges {
            let take = |x: &mut u16, n: usize| {
                let start = *x;
                *x += n as u16;
                start..*x
            };
            let left = take(&mut x, usize::from(end));
            let key = take(&mut x, key.len());
            let right = take(&mut x, usize::from(end));
            x += 1;
            let label = take(&mut x, label.len());
            x += legend::BADGE_GAP as u16;
            out.push(BadgeColumns {
                left,
                key,
                right,
                label,
            });
        }
        out
    }

    #[test]
    fn the_list_footer_draws_five_badges_on_each_palette() {
        // Read off the bottom row of a real render at 100×24, cell by cell, over the
        // wide-glyph, non-ASCII service, idle and then busy, so `t run now` is live and then
        // dead. A dead badge recedes whole, its ends, key and label in the receded key style
        // with no chip or block, and every key and label keeps its column; with round caps its
        // two caps draw as blank cells. At day a live key is bold in the text tone, so the
        // ground darkens it to bright.
        const RULE: Color = Color::from_u32(0x0029_2e42);
        const TEXT: Color = Color::from_u32(0x00c0_caf5);
        const MUTED: Color = Color::from_u32(0x0073_7aa2);
        const FREE: Color = Color::from_u32(0x003b_4261);
        const DAY_RULE: Color = Color::from_u32(0x00d0_d5e3);
        const DAY_BRIGHT: Color = Color::from_u32(0x001a_1b26);
        const DAY_MUTED: Color = Color::from_u32(0x0068_709a);
        const DAY_FREE: Color = Color::from_u32(0x00a8_aecb);
        let (w, h) = (100u16, 24u16);
        // The gap is three cells to the next badge, which opens on its own blank end.
        let square = " t  run now    o  output    Enter  peek    x  stop    ?  help";
        let round =
            "\u{E0B6}t\u{E0B4} run now   \u{E0B6}o\u{E0B4} output   \u{E0B6}Enter\u{E0B4} peek   \
                     \u{E0B6}x\u{E0B4} stop   \u{E0B6}?\u{E0B4} help";
        let legs = [
            ("24-bit, round caps", Palette::Night, true, round, 1),
            ("24-bit, square ends", Palette::Night, false, square, 1),
            ("24-bit day, round caps", Palette::Day, true, round, 1),
            ("24-bit day, square ends", Palette::Day, false, square, 1),
            ("16 colours", Palette::Ansi, false, square, 1),
            (
                "NO_COLOR",
                Palette::Plain,
                false,
                "t run now   o output   Enter peek   x stop   ? help",
                0,
            ),
        ];
        for (leg, palette, round, text, end) in legs {
            for badge in [Badge::Idle, Badge::Busy] {
                let mut model = idle_unicode_model();
                model.cards[0].badge = badge;
                model.set_round_caps(round);
                let terminal = render_list_buf(&model, w, h, palette);
                let buf = terminal.backend().buffer();
                let text = if round && badge == Badge::Busy {
                    text.replacen("\u{E0B6}t\u{E0B4}", " t ", 1)
                } else {
                    text.to_owned()
                };
                assert_eq!(row_text(buf, h - 1, w).trim_end(), text, "{leg}, {badge:?}");
                let cell = |x: u16| buf.cell((x, h - 1)).expect("an in-grid cell");
                for (i, columns) in badge_columns(&FOOTER_BADGES, end).into_iter().enumerate() {
                    let BadgeColumns {
                        left,
                        key,
                        right,
                        label,
                    } = columns;
                    let live = i != 0 || badge == Badge::Idle;
                    let ctx = format!("{leg}, {badge:?}, {:?}", FOOTER_BADGES[i]);
                    // The receded look of a dead badge's every cell, ends included.
                    let receded = match palette {
                        Palette::Night => (FREE, Color::Reset, Modifier::empty()),
                        Palette::Day => (DAY_FREE, Color::Reset, Modifier::empty()),
                        Palette::Ansi => (Color::DarkGray, Color::Reset, Modifier::DIM),
                        Palette::Plain => (Color::Reset, Color::Reset, Modifier::DIM),
                    };
                    for x in left.chain(right) {
                        let got = cell(x);
                        if !live {
                            assert_eq!(
                                (got.symbol(), (got.fg, got.bg, got.modifier)),
                                (" ", receded),
                                "{ctx}: a dead badge's end is blank, with no chip or block"
                            );
                            continue;
                        }
                        match (palette, round) {
                            (Palette::Night, true) => assert_eq!(got.fg, RULE, "{ctx}: cap fg"),
                            (Palette::Night, false) => assert_eq!(got.bg, RULE, "{ctx}: end bg"),
                            (Palette::Day, true) => assert_eq!(got.fg, DAY_RULE, "{ctx}: cap fg"),
                            (Palette::Day, false) => assert_eq!(got.bg, DAY_RULE, "{ctx}: end bg"),
                            _ => assert_eq!(
                                (got.fg, got.bg, got.modifier),
                                (cell(key.start).fg, Color::Reset, cell(key.start).modifier),
                                "{ctx}: the blank ends are the key's own block"
                            ),
                        }
                    }
                    for x in key {
                        let got = cell(x);
                        let want = match (palette, live) {
                            (_, false) => receded,
                            (Palette::Night, true) => (TEXT, RULE, Modifier::BOLD),
                            (Palette::Day, true) => (DAY_BRIGHT, DAY_RULE, Modifier::BOLD),
                            (Palette::Ansi, true) => (
                                Color::Reset,
                                Color::Reset,
                                Modifier::REVERSED | Modifier::BOLD,
                            ),
                            (Palette::Plain, true) => (Color::Reset, Color::Reset, Modifier::BOLD),
                        };
                        assert_eq!((got.fg, got.bg, got.modifier), want, "{ctx}: key cell {x}");
                    }
                    for x in label {
                        let got = cell(x);
                        let want = match (palette, live) {
                            (_, false) => receded,
                            (Palette::Night, true) => (MUTED, Color::Reset, Modifier::empty()),
                            (Palette::Day, true) => (DAY_MUTED, Color::Reset, Modifier::empty()),
                            (Palette::Ansi, true) => (Color::Reset, Color::Reset, Modifier::DIM),
                            (Palette::Plain, true) => {
                                (Color::Reset, Color::Reset, Modifier::empty())
                            }
                        };
                        assert_eq!(
                            (got.fg, got.bg, got.modifier),
                            want,
                            "{ctx}: label cell {x}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_narrow_terminal_drops_badges_and_keeps_help() {
        // On a real backend at each width the drop order turns at: the rightmost key that is
        // not `? help` goes first, `x`, then `Enter`, then `o`, then `t`, and `? help` stays.
        // The square ends measure as the round caps do, so the 24-bit board turns at the same
        // widths as the 16-colour one.
        let m = idle_unicode_model();
        for palette in [Palette::Ansi, Palette::Night] {
            for (w, keep) in [
                (61u16, &[0, 1, 2, 3, 4][..]),
                (60, &[0, 1, 2, 4]),
                (49, &[0, 1, 4]),
                (34, &[0, 4]),
                (21, &[4]),
            ] {
                let terminal = render_list_buf(&m, w, 24, palette);
                let buf = terminal.backend().buffer();
                let want = keep
                    .iter()
                    .map(|&i| {
                        let (key, label) = FOOTER_BADGES[i];
                        format!(" {key}  {label}")
                    })
                    .collect::<Vec<_>>()
                    .join("   ");
                assert_eq!(
                    row_text(buf, 23, w).trim_end(),
                    want,
                    "{palette:?} at {w} columns"
                );
            }
        }
    }

    #[test]
    fn the_lens_affordance_rides_a_row_above_the_badges() {
        // A filter and the busy lens both on: the row above the badges names each lens and
        // the key that clears it, in the footer's dim base and no colour on any palette. On a
        // terminal so short the footer gets one row, the affordance takes it.
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        let mut m = idle_unicode_model();
        m.apply(
            ServiceEvent::RunStarted {
                service: "lunchbox.stäubchen-north".into(),
            },
            m.started,
        );
        m.apply_intent(UiIntent::FilterBegin);
        for c in "stäub".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        m.apply_intent(UiIntent::FilterBusyToggle);
        let affordance = "/stäub (esc) · busy only (b)";
        let w = 100u16;
        for palette in [Palette::Night, Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf(&m, w, 24, palette);
            let buf = terminal.backend().buffer();
            assert_eq!(row_text(buf, 22, w).trim_end(), affordance, "{palette:?}");
            assert!(
                row_text(buf, 23, w).contains("run now"),
                "{palette:?}: the badges sit under it"
            );
            let ground = if palette == Palette::Night {
                Color::from_u32(0x00c0_caf5)
            } else {
                Color::Reset
            };
            for x in 0..UnicodeWidthStr::width(affordance) as u16 {
                let c = buf.cell((x, 22)).expect("an in-grid cell");
                assert_eq!(
                    (c.fg, c.bg, c.modifier),
                    (ground, Color::Reset, Modifier::DIM),
                    "{palette:?}: affordance cell {x}"
                );
            }

            // Two title rows and the body floor of three leave one row of a six-row terminal.
            let short = list_footer_lines(&list_view(&m, m.started, stock()).footer, w, 6, palette);
            let text: Vec<String> = short
                .iter()
                .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            assert_eq!(
                text,
                [affordance],
                "{palette:?}: the affordance outranks the badges"
            );
        }
    }

    #[test]
    fn the_footer_never_paints_more_than_three_hotkey_rows() {
        // The ceiling and the body floor together, over every categorised footer × the widths
        // and heights an operator can actually produce: at most three rows of hotkeys, and
        // never more rows than the cap leaves.
        let mut footers: Vec<Vec<Hint>> = Vec::new();
        for following in [false, true] {
            for focus in [Pane::Tree, Pane::Log] {
                footers.push(treeview::split_footer(focus, following, None, stock()));
            }
        }
        for footer in &footers {
            for h in [6u16, 7, 8, 24, 40] {
                let cap = h.saturating_sub(TITLE_ROWS + FOOTER_BODY_FLOOR).max(1) as usize;
                for w in 10u16..=240 {
                    let rows = footer_rows(footer, w, h);
                    assert!(
                        hotkey_rows(&rows) <= 3,
                        "the ceiling holds at {w}×{h}: {rows:?}",
                    );
                    assert!(
                        rows.len() <= cap,
                        "the body floor holds at {w}×{h}: {rows:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn a_short_terminal_hides_the_hotkeys() {
        // A terminal too short for the width's rung hides the hotkeys rather than truncating a
        // flat wrap mid-legend. The tree pane's 80-col rung is 3 rows, so `h = 7` (a cap of 2)
        // is the first height that cannot hold it — the precondition is computed off that cap
        // rather than typed out, so a rung change cannot make this vacuous.
        let footer = treeview::split_footer(Pane::Tree, false, None, stock());
        let (w, h) = (80u16, 7u16);
        let cap = (h - TITLE_ROWS - FOOTER_BODY_FLOOR).max(1) as usize;
        assert!(
            legend::grid_rows(&footer, w as usize).is_some_and(|rows| rows.len() > cap),
            "the 80-col rung wants more rows than this terminal's cap of {cap}",
        );
        assert_eq!(
            footer_rows(&footer, w, h),
            legend::hidden_rows(&footer).expect("the run footer is categorised"),
        );
        // The ladder helps the short terminal for free: widen the same 7-row terminal past the
        // footer's one-row band and it takes that rung instead of hiding.
        let wide = footer_rows(&footer, 129, h);
        assert_eq!(
            wide,
            legend::grid_rows(&footer, 129).expect("the tree footer grids at 129"),
        );
        assert_eq!(wide.len(), 1, "one hotkey row and nothing else: {wide:?}");
    }

    #[test]
    fn the_run_footer_takes_the_grid_header_less_on_both_panes() {
        // The run view's footer grids on either shown pane, with the nav category
        // spilling into a sibling column — and, with no `· maximized` tag (ADR-0076),
        // it composes no `Hint::bare` at all, so it contributes **no** header row. Every
        // painted row carries a hotkey.
        let (w, h) = (80u16, 24u16);
        for focus in [Pane::Tree, Pane::Log] {
            let footer = treeview::split_footer(focus, true, None, stock());
            let rows = footer_rows(&footer, w, h);
            assert_eq!(
                rows,
                legend::grid_rows(&footer, w as usize)
                    .unwrap_or_else(|| panic!("the {focus:?} run footer grids at 80")),
            );
            // Measured off the built footer at 80x24: the tree's wider nav cells and its
            // longer `s node output` need three rows where the log already fits two.
            let want = if focus == Pane::Tree { 3 } else { 2 };
            assert_eq!(rows.len(), want, "no header row on {focus:?}: {rows:?}");
            assert_eq!(
                hotkey_rows(&rows),
                rows.len(),
                "no row is a bare tag on {focus:?}: {rows:?}",
            );
        }
    }

    #[test]
    fn the_tree_paints_a_group_header_and_indented_members() {
        // Observed on a real `TestBackend`: a file-derived group header (📜 + name, and nothing
        // after it) is drawn, and its two members sit beneath it with `├─`/`└─` connectors
        // (ADR-0066). The whole-buffer scan proves the tree actually renders, not just that
        // the neutral `Row`s carry the right strings.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy", "manual", false),
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "web.conf".to_owned();
            // Park the members: a bare seed is `Badge::Starting`, which renders the filled
            // executing diamond ◆; this test pins the outline ◇, so hold them armed/idle.
            card.badge = Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the web.conf header
        m.apply_intent(UiIntent::ToggleCollapse); // expand it
        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        // The `📜` occupies two cells; `TestBackend` paints its continuation cell as a space,
        // so scan the icon and name separately rather than pinning the exact gap.
        assert!(
            whole.contains("📜"),
            "the scroll icon is painted: {whole:?}"
        );
        // The collapse chevron leads the Service cell, in front of the scroll icon (no `#`
        // column holds it) — `⊟ 📜`.
        assert!(
            whole.contains("⊟ 📜"),
            "the chevron leads the scroll icon: {whole:?}"
        );
        assert!(
            whole.contains("web.conf"),
            "the group name is painted: {whole:?}",
        );
        // No count rides the name, parenthesized or worded: the name ends the Service
        // cell, so only padding follows it. Since the footer names no selection the
        // header row is the one place the buffer paints the name at all, so the loop is a
        // single-site check — kept as a loop so a second painting site would be covered too.
        for (at, _) in whole.match_indices("web.conf") {
            let tail = whole[at + "web.conf".len()..].trim_start();
            assert!(
                !tail.starts_with('('),
                "a parenthesized count is painted after the name: {whole:?}",
            );
        }
        assert!(
            !whole.contains("service"),
            "no worded member count is painted either: {whole:?}",
        );
        // The connector, the one-cell parked mark, one space, then the name.
        assert!(
            whole.contains("├─ ◇ deploy"),
            "the first member's connector + parked mark is painted: {whole:?}",
        );
        assert!(
            whole.contains("└─ ◇ nightly"),
            "the last member's connector + parked mark is painted: {whole:?}",
        );
    }

    /// The package board, the shape the flat/grouped lead-in tests below measure. Deliberately
    /// adversarial rather than `foo.bar`:
    ///
    /// - `lunchbox.digest` — a member under its group header (so its *row* spells the leaf,
    ///   while flat view spells it in full),
    /// - `promo.develop` — a second package's member,
    /// - `harbour.夜間_backup` — a wide-unicode leaf on an **orphan** (ADR-0028) whose group is
    ///   gone, so it is a *top-level* qualified row and its cell carries the 🪦 marker ahead of
    ///   the name: the composed prefix a naive whole-cell split would misread.
    fn namespaced_fixture() -> DashboardModel {
        use crate::model::{Badge, CardModel, DashboardModel};
        let card = |name: &str, group: &str, orphan: bool| {
            let mut c = CardModel::seed(name, "monthly", false);
            c.group = group.to_owned();
            c.badge = Badge::Idle;
            c.orphan = orphan;
            c
        };
        DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![
                card("lunchbox.digest", "lunchbox", false),
                card("promo.develop", "promo", false),
                card("harbour.夜間_backup", "", true),
            ],
        )
    }

    /// The columns of row `y` holding a name separator glyph — every `.` or `:` cell, in order.
    fn separator_cols(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> Vec<u16> {
        (0..w)
            .filter(|&x| matches!(glyph(buf, x, y).as_str(), "." | ":"))
            .collect()
    }

    /// Renders just the run view's **pinned list-row header** for `row` — the real
    /// [`render_split_header`] path, without the tree/log panes around it.
    fn render_header_buf(
        row: &Row,
        w: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use ratatui::backend::TestBackend;
        let cols: Vec<Column> = visible_columns(w).collect();
        let mut terminal = Terminal::new(TestBackend::new(w, 1)).unwrap();
        terminal
            .draw(|frame| render_split_header(frame, row, &cols, Rect::new(0, 0, w, 1), palette))
            .unwrap();
        terminal
    }

    #[test]
    fn a_qualified_name_reads_at_one_weight_on_every_surface() {
        // Observed on a real `TestBackend` through the four surfaces that spell a qualified
        // name — the grouped list (a top-level orphan row), flat view (every row, the cursor's
        // first one on the selection bar), the run view's pinned header — from ONE shared
        // fixture, and a queue lane's row, which `render_queue_rows` overpaints whole, under
        // both palettes. Every separator cell paints its glyph in the very style of the name
        // glyphs either side of it: not blanked, not dimmed, and on the bar it keeps the row's
        // BOLD.
        let flat = crate::model::testkit::packages();
        let mut grouped = flat.clone();
        grouped.apply_intent(UiIntent::ViewToggle);
        let (w, h) = (120u16, 16u16);
        let header_row = layout::service_row(
            &grouped,
            grouped
                .row_card("selfdev.develop")
                .expect("the pool's row card"),
            "",
            layout::NameStyle::Qualified,
            grouped.started,
        );
        // The lane row is found by kind, never by its name: the `ops.gpu-render` *service* row
        // spells the lane's name first.
        let lanes = stamped_queue_board(w);
        let lane_y = LIST_TITLE_ROWS
            + 1
            + lane_row(&list_view(&lanes, lanes.started, stock()), "ops.gpu").0 as u16;
        for palette in [Palette::Plain, Palette::Ansi] {
            let grouped_term = render_list_buf(&grouped, w, h, palette);
            let flat_term = render_list_buf(&flat, w, h, palette);
            let header_term = render_header_buf(&header_row, w, palette);
            let lane_term = render_list_buf(&lanes, w, 21, palette);
            let find = |buf: &ratatui::buffer::Buffer, needle: &str| {
                (0..h)
                    .find(|&y| row_text(buf, y, w).contains(needle))
                    .unwrap_or_else(|| panic!("a row spelling {needle}"))
            };
            let (grouped_buf, flat_buf) = (
                grouped_term.backend().buffer(),
                flat_term.backend().buffer(),
            );
            let surfaces: [(&str, &ratatui::buffer::Buffer, u16, &str); 5] = [
                (
                    "grouped orphan",
                    grouped_buf,
                    find(grouped_buf, "lunchbox.digest"),
                    "lunchbox.digest",
                ),
                (
                    "flat pool",
                    flat_buf,
                    find(flat_buf, "selfdev.develop"),
                    "selfdev.develop",
                ),
                (
                    "flat selected",
                    flat_buf,
                    find(flat_buf, "alpha.svc"),
                    "alpha.svc",
                ),
                (
                    "run header",
                    header_term.backend().buffer(),
                    0,
                    "selfdev.develop",
                ),
                (
                    "queue lane",
                    lane_term.backend().buffer(),
                    lane_y,
                    "ops.gpu",
                ),
            ];
            for (what, buf, y, needle) in surfaces {
                assert!(row_text(buf, y, w).contains(needle), "{what}: no {needle}");
                let cols = separator_cols(buf, y, w);
                assert_eq!(
                    cols.len(),
                    needle.matches('.').count(),
                    "{what}: every separator paints: {:?}",
                    row_text(buf, y, w)
                );
                for x in cols {
                    let look = |x: u16| (cell_fg(buf, x, y), cell_mod(buf, x, y));
                    assert!(
                        !cell_mod(buf, x, y).contains(Modifier::DIM),
                        "{what}: the separator at {x} is not dimmed (palette={palette:?})"
                    );
                    assert_eq!(
                        look(x),
                        look(x - 1),
                        "{what}: the separator at {x} reads as the glyph before it"
                    );
                    assert_eq!(
                        look(x),
                        look(x + 1),
                        "{what}: the separator at {x} reads as the glyph after it"
                    );
                }
            }
        }
        // The flat board boots with its cursor on row 0, so the bar's leg above is live.
        let flat_term = render_list_buf(&flat, w, h, Palette::Ansi);
        let buf = flat_term.backend().buffer();
        let y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("alpha.svc"))
            .expect("the selected row");
        let dot = separator_cols(buf, y, w)[0];
        assert_eq!(cell_bg(buf, dot, y), Some(SELECTION_BG), "on the bar");
        assert!(
            cell_mod(buf, dot, y).contains(Modifier::BOLD),
            "the separator keeps the selected row's BOLD"
        );
    }

    /// The stopped member of [`stopped_row_fixture`] — wide CJK in its tail.
    const STOPPED_MEMBER: &str = "harbour_grooming_監視";
    /// Its ASCII head, the key a **buffer** row scan matches on: a wide glyph paints a blank
    /// continuation cell, so the rendered row spells `…_監 視` and never the name itself.
    const STOPPED_MEMBER_HEAD: &str = "harbour_grooming_";

    /// The board the stopped-row weight tests render: a `harbour.conf` group holding an Idle
    /// `harbour_dev` and a Stopped `harbour_grooming_監視`, expanded, cursor left on the group
    /// header (row 0) so **both** members render unselected.
    ///
    /// Deliberately adversarial where it matters for a whole-row weight: the stopped member's
    /// name carries wide CJK (its cells must recede with the rest of the row), its `Trigger`
    /// outgrows the column at [`stopped_row_width`] so the cell ends in the elision `…` (the
    /// eliding seam must recede too), and the idle sibling wears the widest exact-fit label in
    /// the vocabulary. Both cards are stamped a **fresh** `last_activity_at` so the age cell holds
    /// real text — and, on the selected leg, so the only cells [`recede_style`] would leave dim
    /// (a stale age, a far `Next`) are provably absent.
    fn stopped_row_fixture() -> DashboardModel {
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut idle = CardModel::seed("harbour_dev", "Monthly at 09:15", false);
        idle.badge = Badge::Idle;
        let mut stopped = CardModel::seed(STOPPED_MEMBER, STOPPED_MEMBER_TRIGGER, false);
        stopped.badge = Badge::Stopped;
        let mut m = DashboardModel::seed("root.conf", Instant::now(), vec![idle, stopped]);
        for card in &mut m.cards {
            card.group = "harbour.conf".to_owned();
            card.last_activity_at = Some(m.started);
        }
        // The board boots flat (ADR-0066 amendment) and these tests render the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the harbour.conf header
        m.apply_intent(UiIntent::ToggleCollapse); // expand it
        m
    }

    /// The 18-cell jittered cadence [`stopped_row_fixture`]'s stopped member carries — the one
    /// label in the vocabulary that outgrows [`TRIGGER_COL_WIDTH`], and the reason its cell
    /// carries an elision `…` at all.
    const STOPPED_MEMBER_TRIGGER: &str = "Every 100ms~1500ms";

    /// The terminal width the stopped-row weight tests render at: the **widest** one whose
    /// `Trigger` column is still narrower than [`STOPPED_MEMBER_TRIGGER`], so the cell keeps the
    /// elision the AC reads. Derived rather than typed — the stretch spends a quarter of the
    /// slack on `Trigger` ([`trigger_col_width`]), so this walks up with the share and the cap
    /// instead of going stale — and comfortably past the fixture's own name cell, whose wide
    /// tail [`an_unselected_stopped_row_reads_at_its_badges_weight`] reads by its `監` needle.
    #[expect(
        clippy::maybe_infinite_iter,
        reason = "the walk ends at the first width whose column holds the cadence; a bound \
                  written in would be an invented number"
    )]
    fn stopped_row_width() -> u16 {
        (stretch_floor()..)
            .take_while(|&w| trigger_col_width(w) < STOPPED_MEMBER_TRIGGER.width() as u16)
            .last()
            .expect("the fixture's cadence outgrows the column at the stretch floor")
    }

    /// The `(x, y)` where `needle` begins on the row carrying `service` — scanned in **screen
    /// columns**, so a wide glyph left of it (a CJK name) shifts a byte index but
    /// not this probe.
    fn cell_on_row(
        buf: &ratatui::buffer::Buffer,
        w: u16,
        h: u16,
        service: &str,
        needle: &str,
    ) -> (u16, u16) {
        let y = (0..h)
            .find(|&y| row_text(buf, y, w).contains(service))
            .unwrap_or_else(|| panic!("service {service:?} not rendered"));
        let x = (0..w)
            .find(|&x| {
                let mut got = String::new();
                for probe in x..w {
                    got.push_str(&glyph(buf, probe, y));
                    if got.len() >= needle.len() {
                        break;
                    }
                }
                got.starts_with(needle)
            })
            .unwrap_or_else(|| {
                panic!(
                    "{needle:?} not on the {service:?} row: {:?}",
                    row_text(buf, y, w)
                )
            });
        (x, y)
    }

    /// The `(fg, modifiers)` the buffer holds where `needle` begins on `service`'s row — the
    /// whole look of a cell, read off one render.
    fn look_on_row(
        buf: &ratatui::buffer::Buffer,
        w: u16,
        h: u16,
        service: &str,
        needle: &str,
    ) -> (Option<Color>, Modifier) {
        let (x, y) = cell_on_row(buf, w, h, service, needle);
        (cell_fg(buf, x, y), cell_mod(buf, x, y))
    }

    #[test]
    fn an_unselected_stopped_row_reads_at_its_badges_weight() {
        // Observed through the real list render: an **unselected** stopped row must
        // read at *one* weight — its own `□ Stopped` badge's. The name, the `Trigger` cadence
        // (through its elision `…`) and the `Last Activity` age each read the same `(fg,
        // modifier)` as that row's `State` cell, asserted as a read-equality of buffer cells on
        // one render rather than against a re-typed `DarkGray + DIM` literal. On both `color`
        // legs: the recede rides the `DIM`, so it survives with no palette — which is what makes
        // a stopped row tell itself apart from an idle one under `NO_COLOR` by more than its
        // badge and its ▫ mark.
        let m = stopped_row_fixture();
        // `stopped_row_width` is the widest terminal that still elides the fixture's cadence —
        // above it the `Trigger` column stretches past the label and the `…` needle below has
        // nothing to read.
        let (w, h) = (stopped_row_width(), 12u16);
        // 27 s after the stamped activity: the age cell holds a real, *fresh* `27s` (no
        // `recede_style` dim of its own to confuse the equality).
        let now = m.started + Duration::from_secs(27);
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf_at(&m, now, w, h, palette);
            let buf = terminal.backend().buffer();
            let stopped = STOPPED_MEMBER_HEAD;
            let badge = look_on_row(buf, w, h, stopped, "□");
            for (needle, cell) in [
                ("v", "the name"),
                ("監", "the name's wide tail"),
                ("E", "the trigger"),
                ("…", "the trigger's elision"),
                ("27s", "the age"),
            ] {
                assert_eq!(
                    look_on_row(buf, w, h, stopped, needle),
                    badge,
                    "palette = {palette:?}: {cell} reads at the badge's weight"
                );
            }

            // Fixture health, so that equality cannot pass vacuously: the shared look *is* the
            // recede — dim on both legs, dark-gray only where there is a palette.
            let (fg, modifier) = badge;
            assert!(
                modifier.contains(Modifier::DIM),
                "palette = {palette:?}: the shared look is the recede's dim"
            );
            assert_eq!(
                fg,
                if palette.on() {
                    Some(Color::DarkGray)
                } else {
                    Some(Color::Reset)
                },
                "palette = {palette:?}: the hue is layered only where there is a palette"
            );

            // The idle sibling does not join it — the recede is the stopped row's alone — and
            // the stopped row's own `└` guide escapes it on both legs: it reads the very
            // look of the idle sibling's `├`, one unbroken, full-weight guide down the group.
            for needle in ["v", "M"] {
                let (fg, modifier) = look_on_row(buf, w, h, "harbour_dev", needle);
                assert!(
                    !modifier.contains(Modifier::DIM) && fg != Some(Color::DarkGray),
                    "palette = {palette:?}: the idle sibling's {needle:?} cell keeps full weight"
                );
            }
            let (fg, modifier) = look_on_row(buf, w, h, stopped, "└");
            assert!(
                !modifier.contains(Modifier::DIM) && fg != Some(Color::DarkGray),
                "palette = {palette:?}: the stopped row's tree guide keeps full weight"
            );
            assert_eq!(
                (fg, modifier),
                look_on_row(buf, w, h, "harbour_dev", "├"),
                "palette = {palette:?}: the stopped and idle connectors read one weight"
            );
        }
    }

    #[test]
    fn a_selected_stopped_row_lifts_its_recede_and_restores_it_off_the_cursor() {
        // Under the cursor the recede lifts entirely — `DarkGray` sinks into the
        // `SELECTION_BG` bar and `DIM` under `REVERSED` is no better, so the one row the
        // operator is looking at trades the cue for legibility (it still says "off" by shape:
        // `□ Stopped`, the ▫ mark, the blank `Next Run`). Asserted as a scan of the **whole**
        // row — no cell carrying `DIM` or a `DarkGray` fg — which is sound for this fixture
        // precisely because it holds neither of the cells the non-goals leave receding on a
        // selected row: its age is fresh and its `Next` is blank.
        let mut m = stopped_row_fixture();
        let stopped = STOPPED_MEMBER_HEAD;
        while m.selected_card().map(|c| c.name.as_str()) != Some(STOPPED_MEMBER) {
            m.apply_intent(UiIntent::SelectDown);
        }
        let (w, h) = (stopped_row_width(), 12u16);
        let now = m.started + Duration::from_secs(27);
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf_at(&m, now, w, h, palette);
            let buf = terminal.backend().buffer();
            // The four cells that move, first and by name, so a failure says *which* cell
            // stayed behind rather than just a column number.
            for (needle, cell) in [
                ("v", "the name"),
                ("E", "the trigger"),
                ("27s", "the age"),
                ("□", "the State badge"),
            ] {
                let (fg, modifier) = look_on_row(buf, w, h, stopped, needle);
                assert_eq!(
                    (
                        fg == Some(Color::DarkGray),
                        modifier.contains(Modifier::DIM)
                    ),
                    (false, false),
                    "palette = {palette:?}: {cell} lifts with its row"
                );
            }
            let y = cell_on_row(buf, w, h, stopped, "□").1;
            for x in 0..w {
                assert_ne!(
                    cell_fg(buf, x, y),
                    Some(Color::DarkGray),
                    "palette = {palette:?}: column {x} of the selected stopped row is still gray"
                );
                assert!(
                    !cell_mod(buf, x, y).contains(Modifier::DIM),
                    "palette = {palette:?}: column {x} of the selected stopped row is still dim"
                );
            }

            // And it still reads as *selected*: the bar + BOLD under colour, REVERSED without.
            let (nx, ny) = cell_on_row(buf, w, h, stopped, "v");
            if palette.on() {
                assert_eq!(
                    cell_bg(buf, nx, ny),
                    Some(SELECTION_BG),
                    "the lifted row keeps the selection bar"
                );
                assert!(
                    cell_mod(buf, nx, ny).contains(Modifier::BOLD),
                    "the lifted row keeps the selected BOLD"
                );
            } else {
                assert!(
                    cell_mod(buf, nx, ny).contains(Modifier::REVERSED),
                    "the lifted NO_COLOR row keeps its REVERSED selection"
                );
            }
        }

        // Walk the cursor back off: the recede returns on the very next paint, at the badge's
        // weight again (the equality above, re-read after the move).
        m.apply_intent(UiIntent::SelectUp);
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf_at(&m, now, w, h, palette);
            let buf = terminal.backend().buffer();
            let badge = look_on_row(buf, w, h, stopped, "□");
            assert!(
                badge.1.contains(Modifier::DIM),
                "palette = {palette:?}: the recede is back on the next paint"
            );
            for needle in ["v", "E", "27s"] {
                assert_eq!(
                    look_on_row(buf, w, h, stopped, needle),
                    badge,
                    "palette = {palette:?}: {needle:?} recedes with the row again"
                );
            }
        }
    }

    #[test]
    fn a_long_group_name_extends_the_service_width_and_truncates_gracefully() {
        // A group header rides the content-fit Service column, so a long name just extends
        // the measured width (no fixed-width concern) — and at a terminal too narrow to hold the
        // whole cell, that name elides with `…` behind its chevron and icon (no panic, no
        // overflow past the column).
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};
        let long = "a_very_long_group_name_that_would_blow_the_service_column_wide_open.conf";
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("m1", "manual", false),
                CardModel::seed("m2", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = long.to_owned();
            card.badge = Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the group header
        m.apply_intent(UiIntent::ToggleCollapse); // expand it
        let now = m.started;

        // The header cell reads `⊟ 📜 <long>.conf`; the content-fit width folds it, so the
        // measured width reserves the whole cell.
        let view = list_view(&m, now, stock());
        let header = &view.rows[0];
        assert_eq!(header.service, format!("⊟ 📜 {long}"));
        assert!(
            view.service_content_width >= service_cell_content_width(header),
            "the content-fit width ({}) measures the header ({})",
            view.service_content_width,
            service_cell_content_width(header),
        );

        // Render far too narrow to hold the long name: the cell truncates to the column and the
        // render doesn't panic.
        let (w, h) = (24u16, 8u16);
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            !whole.contains(long),
            "the long name is truncated to the narrow column: {whole:?}",
        );

        // The chevron+icon prefix survives truncation — asserted on the **header row**, at the
        // narrowest width whose Service column can hold the prefix at all (at 24 the shed has
        // bottomed out at `Service`+`State`, whose reserve alone exceeds the terminal, so the
        // column is squeezed below its `SERVICE_COL_MIN` floor — thinner than `⊟ 📜` itself).
        // Row-scoped deliberately: the assertion is about what survives the *column* squeeze,
        // so a whole-buffer needle would prove nothing about the row.
        let (w, h) = (32u16, 8u16);
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let header_row = (0..h)
            .map(|y| row_text(buf, y, w))
            .find(|t| t.starts_with('⊟'))
            .expect("the group header row renders");
        assert!(
            header_row.starts_with("⊟ 📜"),
            "the chevron+icon prefix survives truncation: {header_row:?}",
        );
        assert!(
            !header_row.contains(long),
            "…while the long name is still cut from it: {header_row:?}",
        );
        assert!(
            header_row.contains('…'),
            "the cut shows as an ellipsis: {header_row:?}",
        );
    }

    /// Names that outgrow a narrow `Service` column, every card `Idle`, grouped and fully
    /// expanded on the first `ViewToggle` (the groups are stamped before `seed`, as
    /// [`crate::model::testkit::packages`] does): a one-copy family under a short group, a long
    /// group over a fitting member, a fitting top-level row, and an orphan whose name mixes an
    /// emoji, a diacritic and wide CJK behind its 🪦 marker, so a budget is spent in cells.
    fn long_names() -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, group: &str, orphan: bool| {
            let mut c = CardModel::seed(name, "monthly", false);
            c.group = group.to_owned();
            c.badge = Badge::Idle;
            c.orphan = orphan;
            c
        };
        let long_group = "trädgårdar_och_blomsterlådor_för_shoppen_a";
        DashboardModel::seed(
            "daemon.afk",
            Instant::now(),
            vec![
                card("acmeshop.content_butiksskyltning.0", "acmeshop", false),
                card(&format!("{long_group}.vakt"), long_group, false),
                card("nightly", "", false),
                card("reports_📈_début_宽字符", "", true),
            ],
        )
    }

    #[test]
    fn fit_service_cell_cuts_only_the_name_and_never_outgrows_its_width() {
        // Swept over every width from the narrowest unsqueezed table up, grouped and flat (so
        // qualified names and the flat lead are covered): a fitting cell is the row's own, and
        // a cut one keeps its lead and its count around a name ending in `…`.
        let mut m = long_names();
        for _ in 0..2 {
            m.apply_intent(UiIntent::ViewToggle);
            let view = list_view(&m, m.started, stock());
            let named = view
                .rows
                .iter()
                .filter(|r| matches!(r.kind, RowKind::Service { .. } | RowKind::Group { .. }));
            for row in named {
                let lead = &row.service[..row.name_range.start];
                let tail = &row.service[row.name_range.end..];
                for w in 30..=200 {
                    let cw = column_render_width(Column::Service, view.service_content_width, w);
                    let fitted = fit_service_cell(row, cw);
                    assert!(
                        fitted.width() <= usize::from(cw),
                        "{fitted:?} outgrows its {cw} cells at {w}",
                    );
                    if row.service.width() <= usize::from(cw) {
                        assert!(
                            matches!(fitted, Cow::Borrowed(s) if s == row.service),
                            "a fitting {:?} is the row's own at {w}: {fitted:?}",
                            row.service,
                        );
                    } else if lead.width() + tail.width() < usize::from(cw) {
                        assert!(
                            fitted.starts_with(lead) && fitted.ends_with(&format!("…{tail}")),
                            "{:?} cuts only its name at {w}: {fitted:?}",
                            row.service,
                        );
                    }
                }
            }
        }

        // One family row by hand: exactly fitting, one cell short, and too narrow for the
        // lead and count to leave the name a cell.
        let view = list_view(&m, m.started, stock());
        let row = view
            .rows
            .iter()
            .find(|r| r.service.ends_with("×1"))
            .expect("the family row");
        let whole = row.service.width() as u16;
        assert_eq!(
            fit_service_cell(row, whole),
            row.service.as_str(),
            "an exact fit"
        );
        let short = fit_service_cell(row, whole - 1);
        assert!(
            short.ends_with("… ×1") && short.width() == usize::from(whole - 1),
            "one cell short: {short:?}",
        );
        let lead = row.service[..row.name_range.start].width() as u16;
        let squeezed = fit_service_cell(row, lead + 3);
        assert!(
            squeezed.ends_with('…') && squeezed.width() <= usize::from(lead + 3),
            "no cell left for the name, so the whole cell elides: {squeezed:?}",
        );
    }

    #[test]
    fn a_long_name_elides_in_its_column_keeping_its_lead_and_count() {
        // A service or group name wider than the `Service` column ends in `…` inside it, as a
        // trigger does, so the cut shows; the connector, chevron, glyph, marker and a family's
        // `×1` stay whole, and a fitting name renders unchanged. Read off a real `TestBackend`
        // at a shed rung where the board outgrows the column.
        let mut m = long_names();
        m.apply_intent(UiIntent::ViewToggle);
        let now = m.started;
        let view = list_view(&m, now, stock());
        let w = shed_rung(2);
        let cw = service_col_width(view.service_content_width, w);
        assert_eq!(
            cw, 22,
            "the board outgrows the column, which sits at its clamp"
        );

        // Each named row's Service cell, read cell by cell with a wide glyph once.
        let cells = |w: u16, palette: Palette| {
            let terminal = render_list_buf_at(&m, now, w, 16, palette);
            let buf = terminal.backend().buffer().clone();
            let cw = column_render_width(Column::Service, view.service_content_width, w);
            let named =
                view.rows.iter().enumerate().filter(|(_, r)| {
                    matches!(r.kind, RowKind::Service { .. } | RowKind::Group { .. })
                });
            let cells: Vec<(u16, String)> = named
                .map(|(i, _)| {
                    let y = LIST_TITLE_ROWS + 1 + i as u16;
                    (y, spelled_from(&buf, y, 0, cw).trim_end().to_owned())
                })
                .collect();
            (buf, cw, cells)
        };

        let (buf, _, narrow) = cells(w, Palette::Plain);
        let spelled: Vec<&str> = narrow.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(
            spelled,
            [
                "⊟ 📦 acmeshop",
                "└─ ◇ content_butik… ×1",
                "⊟ 📦 trädgårdar_och_b…",
                "└─ ◇ vakt",
                "  ◇ nightly",
                "  ◇ 🪦reports_📈_débu…",
            ],
            "only the names that outgrow the column elide, and only their names",
        );
        for (y, cell) in &narrow {
            assert!(
                cell.width() <= usize::from(cw),
                "{cell:?} fits its {cw} cells"
            );
            assert_eq!(
                column_slice(&buf, w, cw, COLUMN_SPACING, *y),
                " ".repeat(usize::from(COLUMN_SPACING)),
                "{cell:?} leaves the gutter before `State` blank",
            );
        }

        // At a wide terminal every name fits and renders whole.
        let (_, _, wide) = cells(200, Palette::Plain);
        let whole: Vec<&str> = view
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Service { .. } | RowKind::Group { .. }))
            .map(|r| r.service.as_str())
            .collect();
        let spelled: Vec<&str> = wide.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(
            spelled, whole,
            "a name that fits is drawn as the row composed it"
        );

        // The elided family row keeps its connector's and its mark's hues on their glyphs.
        let (narrow_buf, _, narrow) = cells(w, Palette::Night);
        let (wide_buf, _, wide) = cells(200, Palette::Night);
        let (ny, wy) = (narrow[1].0, wide[1].0);
        for (x, what) in [(0, "connector"), (3, "mark")] {
            assert_eq!(
                (glyph(&narrow_buf, x, ny), cell_fg(&narrow_buf, x, ny)),
                (glyph(&wide_buf, x, wy), cell_fg(&wide_buf, x, wy)),
                "the elided row's {what} keeps its glyph and hue",
            );
        }

        // The run view's pinned header elides against the width its own constraint gets.
        let card = m
            .row_card("acmeshop.content_butiksskyltning")
            .expect("the family's row card");
        let header_row = layout::service_row(&m, card, "", layout::NameStyle::Qualified, now);
        let terminal = render_header_buf(&header_row, w, Palette::Plain);
        let hw = service_col_width(service_cell_content_width(&header_row), w);
        let header = spelled_from(terminal.backend().buffer(), 0, 0, hw);
        let header = header.trim_end();
        assert!(
            header.starts_with("◇ acmeshop.") && header.ends_with("… ×1"),
            "the header's name elides between its mark and its count: {header:?}",
        );
        assert!(
            header.width() <= usize::from(hw),
            "{header:?} fits its {hw} cells"
        );
    }

    #[test]
    fn a_collapsed_group_paints_the_crashed_badge_and_a_healthy_group_is_blank() {
        // A collapsed group with a crashed member paints `✕ Crashed` (red under color)
        // in its State cell — the crash survives the collapse — while a group with no crashed
        // member leaves State blank. Observed on a real `TestBackend`.
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy", "manual", false),
                CardModel::seed("watch_repo", "manual", false),
                CardModel::seed("infra_job", "manual", false),
            ],
        );
        m.cards[0].group = "lunchbox.conf".to_owned();
        m.cards[1].group = "lunchbox.conf".to_owned();
        m.cards[2].group = "infra.conf".to_owned();
        // A crashed member of lunchbox.conf; the group is collapsed by default (ADR-0066),
        // so the crash must ride the header alone.
        m.cards[1].badge = Badge::Crashed;

        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();
        let whole = whole_buf(buf, w, h);
        assert!(
            whole.contains("Crashed"),
            "the collapsed group paints the crash badge: {whole:?}",
        );
        // Exactly one `✕` on screen: the collapsed group header's (its crashed member is
        // hidden), and the healthy `infra.conf` header's State cell is blank.
        assert_eq!(
            whole.matches('✕').count(),
            1,
            "one crash badge (the group header), none on the healthy group: {whole:?}",
        );
        // The `✕` glyph renders red under color.
        let (cx, cy) = (0..h)
            .find_map(|y| (0..w).find(|&x| glyph(buf, x, y) == "✕").map(|x| (x, y)))
            .expect("the crash glyph renders somewhere");
        assert_eq!(
            cell_fg(buf, cx, cy),
            Some(Color::Red),
            "the group's crash badge is red",
        );
    }

    #[test]
    fn a_group_header_name_is_bold_selected_or_not() {
        // A group/config-file header's NAME renders bold (a section-header weight) while an
        // *unselected* service under it keeps its base weight. Observed on a real `TestBackend`
        // over a realistic config-file group, for both colour values (bold is a modifier, so
        // `NO_COLOR`-safe). Here the selection sits on the first *member*, so the group header is
        // unselected — proving the bold is the group's own weight, not the selection's — and the
        // base-weight assertion reads the *second, unselected* member (a selected row also
        // bolds as its second cue, so the plain-service proof must avoid the cursor row).
        // With the cursor back on the header, the selection bar and the bold compose (bg =
        // selected, bold = it's a group) with no ambiguity.
        use crate::model::{Badge, CardModel, DashboardModel, UiIntent};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_lunchbox", "manual", false),
                CardModel::seed("nightly_backup", "manual", false),
            ],
        );
        for c in &mut m.cards {
            c.group = "lunchbox.conf".to_owned();
            c.badge = Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty. Expand from
        // the header, then step the cursor down onto the first member so the group header itself
        // is *not* the selected row.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the lunchbox.conf header
        m.apply_intent(UiIntent::ToggleCollapse);
        m.apply_intent(UiIntent::SelectDown); // onto deploy_lunchbox, a member row
        let (w, h) = (120u16, 12u16);
        for palette in [Palette::Plain, Palette::Ansi] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let gy = (0..h)
                .find(|&y| row_text(buf, y, w).contains("lunchbox.conf"))
                .expect("the group header row renders");
            let gx = text_col(buf, gy, w, "lunchbox").expect("the group name on its row");
            assert!(
                cell_mod(buf, gx, gy).contains(Modifier::BOLD),
                "the unselected group header name is bold (palette={palette:?})",
            );
            assert!(
                !cell_mod(buf, gx, gy).contains(Modifier::DIM),
                "the group header name is not dim (palette={palette:?})",
            );
            let my = (0..h)
                .find(|&y| row_text(buf, y, w).contains("nightly_backup"))
                .expect("the unselected member row renders");
            let mx = text_col(buf, my, w, "nightly").expect("the member name on its row");
            assert!(
                !cell_mod(buf, mx, my).contains(Modifier::BOLD),
                "an unselected service row name keeps its base weight, not bold (palette={palette:?})",
            );
        }
        m.apply_intent(UiIntent::SelectUp); // back onto the lunchbox.conf header
        let terminal = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();
        let gy = (0..h)
            .find(|&y| row_text(buf, y, w).contains("lunchbox.conf"))
            .expect("the group header row renders");
        let gx = text_col(buf, gy, w, "lunchbox").expect("the group name on its row");
        assert!(
            cell_mod(buf, gx, gy).contains(Modifier::BOLD),
            "the selected group's bold"
        );
        assert_eq!(
            cell_bg(buf, gx, gy),
            Some(SELECTION_BG),
            "the selected group's bar"
        );
    }

    #[test]
    fn every_fixed_column_holds_its_widest_cell() {
        // A fixed-`Length` `Table` cell truncates without an ellipsis, so every value a fixed
        // column can render must fit its named reserve, or a long-idle age, a long-running
        // badge or a far countdown silently clips (ADR-0030, ADR-0070) — and every header must
        // fit too, or the title clips instead of the values. The widths are format-**derived**
        // (the 3-digit-day ceiling), so each column is driven through the exact formatter its
        // cell paints with, at every unit band (each boundary *and* its ceiling, where the low
        // component is widest). Where the widest value **saturates** the reserve, it is pinned
        // exactly: no dead cells are held off the content-fit `Service` column, and a shape
        // one cell wider trips here rather than clipping in silence. `Last Activity` is the one
        // column its header sets the floor of (the run elapsed rides the `▶ Busy` badge now).
        // `State`'s widest is `■ Stopping 365d 23h` (`◎ Checking 365d 23h` ties it); a busy
        // multi-copy family's share rides between the label and the elapsed and saturates the
        // family board's wider column at both counts' ceiling. The `Trigger` cell is
        // **vocabulary**-derived and the vocabulary lives one crate up (the DAG runs
        // `afkd-app → afkd-tui`): the app's `trigger_label_names_every_registered_kind` proves
        // no label exceeds the reserve, and this side pins that its widest label saturates it.
        use crate::layout::{format_elapsed, liveness_cell};
        use unicode_width::UnicodeWidthStr;
        let now = Instant::now();
        let bands = [
            0u64,
            59,
            60,
            100,
            59 * 60,
            59 * 60 + 59,
            3600,
            23 * 3600,
            23 * 3600 + 59 * 60,
            86_400,
            365 * 86_400 + 23 * 3600,
        ];
        let elapsed: Vec<String> = bands
            .iter()
            .map(|&secs| format_elapsed(Duration::from_secs(secs)))
            .collect();
        // Age-only, in-flight or idle alike: the cell is a bare `{age}` at every band.
        let ages: Vec<String> = bands
            .iter()
            .flat_map(|&secs| {
                [None, Some(now)].map(|in_flight| {
                    let at = now + Duration::from_secs(secs);
                    liveness_cell(in_flight, Some(now), false, at).text
                })
            })
            .collect();
        let bare = [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ]
        .map(|badge| badge_state_text(badge, None));
        let timed = [
            Badge::Busy,
            Badge::Starting,
            Badge::Queued,
            Badge::Checking,
            Badge::Stopping,
        ];
        let states: Vec<String> = timed
            .iter()
            .flat_map(|&b| elapsed.iter().map(move |e| badge_state_text(b, Some(e))))
            .chain(bare)
            .collect();
        // (column, every value it can render, its reserve, saturated by the widest value)
        let columns = [
            (Column::Liveness, ages, LIVENESS_COL_WIDTH, false),
            (Column::State, states, STATE_COL_WIDTH, true),
            (Column::Next, elapsed.clone(), NEXT_COL_WIDTH, true),
            (
                Column::Trigger,
                vec!["Monthly at 09:15".into()],
                TRIGGER_COL_WIDTH,
                true,
            ),
        ];
        for (col, values, reserve, saturated) in columns {
            let label = col.label();
            assert!(
                label.width() as u16 <= reserve,
                "the {label:?} header clips"
            );
            for value in &values {
                assert!(
                    value.width() as u16 <= reserve,
                    "{label}: {value:?} clips at {reserve}"
                );
            }
            let widest = values.iter().map(|v| v.width() as u16).max();
            assert_eq!(
                widest == Some(reserve),
                saturated,
                "{label}: the widest value is {widest:?} cells against {reserve}",
            );
        }
    }

    #[test]
    fn the_state_cell_carries_the_run_and_dwell_elapsed() {
        // End-to-end through the real list render (ADR-0030), one coloured frame: a busy
        // service running 5m 25s, last silent 3m 45s, shows `Busy 5m 25s` in `State` and a
        // bare `3m 45s` in `Last Activity` — the run elapsed rides the badge, the age cell
        // carries one number, read out of its own column since both are bare two-unit tokens.
        // Two transitional services show their dwell the same way, across the minute boundary:
        // `arming` in `Starting` for 1m 2s and `draining` in `Stopping` for 3m 5s (a wedged
        // drain worth watching), the whole badge Yellow, distinct from a Busy cyan.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("svc", "manual", false),
                CardModel::seed("arming", "manual", false),
                CardModel::seed("draining", "manual", false),
            ],
        );
        let (w, h) = (120u16, 24u16);
        let now = m.started + Duration::from_mins(10);
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since =
            Some(now.checked_sub(Duration::from_secs(5 * 60 + 25)).unwrap());
        m.cards[0].last_activity_at =
            Some(now.checked_sub(Duration::from_secs(3 * 60 + 45)).unwrap());
        m.cards[1].badge = Badge::Starting;
        m.cards[1].state_entered_at = Some(now.checked_sub(Duration::from_secs(62)).unwrap());
        m.cards[2].badge = Badge::Stopping;
        m.cards[2].state_entered_at =
            Some(now.checked_sub(Duration::from_secs(3 * 60 + 5)).unwrap());
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();
        let text = whole_buf(buf, w, h);
        assert_eq!(
            column_cell(buf, w, h, "Last Activity", "svc").as_deref(),
            Some("3m 45s"),
            "the Last Activity cell shows the bare silence age: {text:?}"
        );
        // The lowercase `busy …` composite is gone from the age cell: no `busy ` is left on
        // screen.
        assert_eq!(text.matches("busy ").count(), 0, "{text:?}");
        for (name, want, glyph, fg) in [
            ("svc", "▶ Busy 5m 25s", "▶", Color::Cyan),
            ("arming", "◌ Starting 1m 2s", "◌", Color::Yellow),
            ("draining", "■ Stopping 3m 5s", "■", Color::Yellow),
        ] {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(name))
                .unwrap_or_else(|| panic!("the {name} row renders"));
            let row = row_text(buf, y, w);
            assert!(
                row.contains(want),
                "the {name} State cell is not {want:?}: {row:?}"
            );
            // The glyph cell starts the styled `State` cell.
            let gx = text_col(buf, y, w, glyph).unwrap_or_else(|| panic!("the {name} glyph"));
            assert_eq!(
                cell_fg(buf, gx, y),
                Some(fg),
                "the {name} badge's hue: {row:?}"
            );
        }
    }

    #[test]
    fn a_selected_receded_cell_stays_legible_on_the_selection_bar() {
        // End-to-end through the real list render: a `DarkGray` recede would sink into the
        // steel-blue `SELECTION_BG` (and the row's BOLD would union over its DIM), so on the
        // *selected* row a receded cell drops the fg and the bold and mutes by DIM alone. One
        // realistic mixed frame: two Idle services, both stale **and** far, at distinct magnitudes
        // per row (the `20m 43s` age + a 59m `Next` on the selected row, an hour-band `1h 5m` +
        // `2h` on the unselected one) so every needle resolves unambiguously, with a non-ASCII and
        // a long name so the columns are measured against realistic widths, not `foo`. A third,
        // fresh row (a 27s age, a 45s countdown) is the contrast: it keeps full weight.
        use crate::model::{CardModel, DashboardModel};
        fn model() -> DashboardModel {
            let mut m = DashboardModel::seed(
                "lunchbox-promo.conf",
                Instant::now(),
                vec![
                    CardModel::seed("stäubchen-north", "webhook", false),
                    CardModel::seed("nightly-backup-and-report-rotation", "manual", false),
                    CardModel::seed("ops.reindex_日次", "manual", false),
                ],
            );
            for c in &mut m.cards {
                c.badge = Badge::Idle;
            }
            m.select_initial(); // row 0 — the unicode-named service
            m
        }

        let (w, h) = (120u16, 12u16);
        let mut m = model();
        let now = m.started + Duration::from_hours(2);
        m.cards[0].last_activity_at =
            Some(now.checked_sub(Duration::from_secs(20 * 60 + 43)).unwrap()); // 20m 43s ago
        m.cards[0].next_run_at = Some(now + Duration::from_mins(59)); // 59m out — far
        m.cards[1].last_activity_at = Some(now.checked_sub(Duration::from_mins(65)).unwrap()); // 1h 5m ago
        m.cards[1].next_run_at = Some(now + Duration::from_hours(2)); // 2h out — far
        m.cards[2].last_activity_at = Some(now.checked_sub(Duration::from_secs(27)).unwrap()); // fresh
        m.cards[2].next_run_at = Some(now + Duration::from_secs(45)); // soon

        let terminal = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();
        let sel_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("stäubchen"))
            .expect("the selected service row renders");
        let unsel_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly-backup"))
            .expect("the unselected service row renders");

        // The selected row's two receded cells: on the bar, no fg of their own (nothing sinks
        // into the blue), DIM present, and the row's BOLD cancelled.
        let sel_live_x = text_col(buf, sel_y, w, "20m 43s").expect("the 20m 43s age cell");
        let sel_next_x = text_col(buf, sel_y, w, "59m").expect("the 59m countdown cell");
        for (x, what) in [(sel_live_x, "liveness"), (sel_next_x, "next")] {
            assert_eq!(
                cell_bg(buf, x, sel_y),
                Some(SELECTION_BG),
                "the selected {what} cell sits on the bar: {:?}",
                row_text(buf, sel_y, w)
            );
            assert_eq!(
                cell_fg(buf, x, sel_y),
                Some(Color::Reset),
                "the selected {what} cell keeps the row's fg, not a DarkGray lost in the bar: {:?}",
                row_text(buf, sel_y, w)
            );
            assert!(
                cell_mod(buf, x, sel_y).contains(Modifier::DIM),
                "the selected {what} cell still recedes (DIM): {:?}",
                row_text(buf, sel_y, w)
            );
            assert!(
                !cell_mod(buf, x, sel_y).contains(Modifier::BOLD),
                "the row's BOLD is dropped on the receded {what} cell: {:?}",
                row_text(buf, sel_y, w)
            );
        }

        // …and they are provably *quieter* than a full-weight neighbour on that same bar: the
        // selected row's Trigger cell carries no per-cell style, so it reads the row's bold.
        let trigger_x = text_col(buf, sel_y, w, "webhook").expect("the trigger cell");
        assert!(
            cell_mod(buf, trigger_x, sel_y).contains(Modifier::BOLD),
            "a full-weight cell on the selected row stays bold: {:?}",
            row_text(buf, sel_y, w)
        );
        assert!(
            !cell_mod(buf, trigger_x, sel_y).contains(Modifier::DIM),
            "a full-weight cell on the selected row carries no DIM: {:?}",
            row_text(buf, sel_y, w)
        );

        // Parity on the bar: both receded columns resolve to the same painted look, read off the
        // buffer over this one fixture — the shared `recede_style` survives the new selection bit.
        assert_eq!(
            cell_fg(buf, sel_live_x, sel_y),
            cell_fg(buf, sel_next_x, sel_y),
            "both receded columns paint the same fg on the bar"
        );
        assert_eq!(
            cell_mod(buf, sel_live_x, sel_y),
            cell_mod(buf, sel_next_x, sel_y),
            "both receded columns paint the same modifiers on the bar"
        );

        // In the same frame: the unselected row's receded cells are unchanged — DarkGray +
        // DIM, no bar.
        let un_live_x = text_col(buf, unsel_y, w, "1h 5m").expect("the 1h 5m age cell");
        let un_next_x = text_col(buf, unsel_y, w, "2h").expect("the 2h countdown cell");
        for (x, what) in [(un_live_x, "liveness"), (un_next_x, "next")] {
            assert_eq!(
                cell_fg(buf, x, unsel_y),
                Some(Color::DarkGray),
                "the unselected {what} cell keeps the DarkGray mute: {:?}",
                row_text(buf, unsel_y, w)
            );
            assert!(cell_mod(buf, x, unsel_y).contains(Modifier::DIM));
            assert_eq!(
                cell_bg(buf, x, unsel_y),
                Some(Color::Reset),
                "an unselected row carries no bar"
            );
        }
        // The fresh age and the soon countdown are not receded: full weight, no mute.
        let fresh_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("ops.reindex"))
            .expect("the fresh service row renders");
        for needle in ["27s", "45s"] {
            let x = text_col(buf, fresh_y, w, needle).expect("the fresh cell");
            assert!(
                !cell_mod(buf, x, fresh_y).contains(Modifier::DIM)
                    && cell_fg(buf, x, fresh_y) != Some(Color::DarkGray),
                "the fresh {needle} cell recedes: {:?}",
                row_text(buf, fresh_y, w)
            );
        }

        // Under NO_COLOR the selection is REVERSED (no bar, no BOLD), so the recede is
        // selection-blind — the selected row's cells keep their DarkGray + DIM.
        let plain = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let buf = plain.backend().buffer();
        let sel_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("stäubchen"))
            .expect("the selected service row renders");
        let sel_live_x = text_col(buf, sel_y, w, "20m 43s").expect("the 20m 43s age cell");
        assert_eq!(
            cell_fg(buf, sel_live_x, sel_y),
            Some(Color::DarkGray),
            "NO_COLOR keeps the DarkGray recede on the selected row"
        );
        assert!(cell_mod(buf, sel_live_x, sel_y).contains(Modifier::DIM));
        assert!(
            cell_mod(buf, sel_live_x, sel_y).contains(Modifier::REVERSED),
            "the NO_COLOR selection still reverses the row"
        );
    }

    #[test]
    fn the_heartbeat_fires_once_per_bucket() {
        // AC #1/#5/#6: the sample clock is a pure, anchored function of `now`, so stepping
        // `now` in 100 ms increments across 3 s — taking a sample (advancing the bucket) on
        // each due tick — fires exactly one heartbeat/paint per wall-second, and once a bucket
        // fires the predicate is false for every later `now` inside it: the loop's read and the
        // draw's gate are one clock, never double-firing in a second. A `now` before the
        // anchor (clock jitter) saturates to bucket 0.
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        let mut sampled = 0u64;
        let mut fires = Vec::new();
        for step in 1..=30 {
            let now = anchor + Duration::from_millis(100 * step);
            if bucket_due(anchor, now, sampled, cad) {
                sampled = sample_bucket(anchor, now, cad);
                fires.push((step, sampled));
            }
            assert!(
                !bucket_due(anchor, now, sampled, cad),
                "due again at step {step}"
            );
        }
        assert_eq!(
            fires,
            [(10, 1), (20, 2), (30, 3)],
            "one fire per wall-second"
        );
        assert_eq!(
            sample_bucket(anchor + Duration::from_secs(1), anchor, cad),
            0
        );
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> String {
        (0..w)
            .map(|x| buf.cell((x, y)).map_or("", ratatui::buffer::Cell::symbol))
            .collect()
    }

    /// The `Table`'s column-header row: the first row of `render_list`'s flexing chunk, i.e.
    /// exactly `y == LIST_TITLE_ROWS` under the list's pinned title band (title · host-load
    /// strip · spacer, ADR-0080). Read **positionally** rather than
    /// by sniffing a row that spells `Service` and `Trigger`: `Trigger` is the **first** column
    /// the ladder sheds, so it is absent below the top rung (90 cols today —
    /// `visible_columns`), and a whole-buffer scan can match a peek rail or a body cell that
    /// carries the same word — the shape of false positive a retired width sweep once rode
    /// on. If the **list's** title band ever changes height again every caller fails
    /// loudly instead of silently matching a body row — which is exactly what it did when the
    /// strip took row 1.
    fn header_line(buf: &ratatui::buffer::Buffer, w: u16) -> String {
        row_text(buf, LIST_TITLE_ROWS, w)
    }

    /// The list's **body** rows for `m` at `w`×`h`, rendered at `now`: everything under the
    /// column-header row and above the pinned footer band, i.e. the rows that carry service
    /// cells. Scoping a content assertion to these is what keeps it honest — the column-header
    /// row and the peek rails sit outside the band, so a whole-buffer needle would report a
    /// name as un-clipped on a neighbouring surface's strength.
    fn body_rows(m: &DashboardModel, now: Instant, w: u16, h: u16) -> Vec<String> {
        let view = list_view(m, now, stock());
        let footer_h = list_footer_lines(&view.footer, w, h, Palette::Plain).len() as u16;
        let terminal = render_list_buf_at(m, now, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        (LIST_TITLE_ROWS + 1..h.saturating_sub(footer_h))
            .map(|y| row_text(buf, y, w))
            .collect()
    }

    /// The x-column where a given header label begins (its column is its byte offset for
    /// ASCII), read off the column-header row ([`header_line`]).
    fn header_x(buf: &ratatui::buffer::Buffer, w: u16, label: &str) -> Option<usize> {
        header_line(buf, w).find(label)
    }

    /// The text of the `label` column on the first row naming `service`, sliced off the **grid**
    /// at the column the header label itself starts at. `Last Activity` and `Next Run` both
    /// render a bare `format_elapsed` token, and a busy row's badge spells that same token shape
    /// in the `State` cell, so a whole-buffer `contains` cannot say which cell a token
    /// came from — the column can. The label's own width *is* the column width for both users
    /// (`"Last Activity"` = 13 = [`LIVENESS_COL_WIDTH`], `"Next Run"` = 8 = [`NEXT_COL_WIDTH`]),
    /// so nothing here has to restate a const. Reads per-cell symbols, not the joined row text:
    /// a wide CJK name in the `Service` cell would defeat char-index slicing.
    fn column_cell(
        buf: &ratatui::buffer::Buffer,
        w: u16,
        h: u16,
        label: &str,
        service: &str,
    ) -> Option<String> {
        let x = header_x(buf, w, label)? as u16;
        let width = label.chars().count() as u16;
        let y = (0..h).find(|&y| row_text(buf, y, w).contains(service))?;
        Some(column_slice(buf, w, x, width, y).trim().to_owned())
    }

    /// The **untrimmed** glyphs of a column span on one row — the padding included, which is
    /// exactly what an alignment guard has to read: over a span whose right edge is
    /// `x + width - 1`, "no trailing space" *is* "this cell flushes right". [`column_cell`] is
    /// this, trimmed, so the one place a column is sliced off the grid stays one place.
    fn column_slice(buf: &ratatui::buffer::Buffer, w: u16, x: u16, width: u16, y: u16) -> String {
        (x..(x + width).min(w))
            .map(|cx| glyph(buf, cx, y))
            .collect()
    }

    /// The `(x, width)` span a **reserved** column occupies on screen: the x its header label
    /// starts at ([`header_x`]) and its rendered [`reserved_col_width`] — taken from the
    /// `Column` vocabulary rather than from a label's char count, and *stretched* for `Trigger`
    /// above [`stretch_floor`] so the span is the cell the table actually laid out. `None` when
    /// the column is shed at this width (no header to find), and `None` for `Service`, which
    /// has no reserve of its own.
    fn column_span(buf: &ratatui::buffer::Buffer, w: u16, col: Column) -> Option<(u16, u16)> {
        Some((
            header_x(buf, w, col.label())? as u16,
            reserved_col_width(col, w)?,
        ))
    }

    fn header_row(m: &DashboardModel, w: u16) -> String {
        let terminal = render_list_buf(m, w, 24, Palette::Plain);
        header_line(terminal.backend().buffer(), w)
    }

    #[test]
    fn the_list_sheds_along_the_ladder() {
        // The shed ladder, and a drift guard (`Runs`/`Errors`/`Elapsed` stay absent — ADR-0030
        // removed those columns and this shed does not bring them back). **The** place the ladder's
        // numbers are written down: every rung is computed from the column widths +
        // `SERVICE_COL_WANT` via `column_reserve` (`shed_rung`), so widening any column makes this
        // test say the new number. 90 is where the five-column layout stops truncating a real
        // `package.leaf` name. Both sides of every boundary are checked as a pure set — the static
        // `Trigger` label goes first, then the `Next Run` countdown, and the `Last Activity` age
        // last — and then the header the table actually draws, at every width from 30 up: a
        // `Constraint::Length` cell clips with **no** ellipsis, so a too-narrow column fails
        // silently, and only the shed keeps the survivors at their named width instead of letting
        // ratatui crush all five together (which would cut `Last Activity` to `Last`).
        use Column::{Liveness, Next, Service, State, Trigger};
        assert_eq!(
            [shed_rung(0), shed_rung(1), shed_rung(2)],
            [90, 71, 60],
            "the rungs at which the full set, the set without `Trigger` and the set without \
             `Next Run` first leave a {SERVICE_COL_WANT}-cell name its budget",
        );
        assert_eq!(
            shed_rung(0),
            stretch_floor(),
            "the top rung is the stretch floor"
        );
        let ladder: [(u16, &[Column]); 8] = [
            (200, &[Service, State, Trigger, Liveness, Next]),
            (shed_rung(0), &[Service, State, Trigger, Liveness, Next]),
            (shed_rung(0) - 1, &[Service, State, Liveness, Next]),
            (shed_rung(1), &[Service, State, Liveness, Next]),
            (shed_rung(1) - 1, &[Service, State, Liveness]),
            (shed_rung(2), &[Service, State, Liveness]),
            (shed_rung(2) - 1, &[Service, State]),
            (30, &[Service, State]),
        ];
        for (w, want) in ladder {
            assert!(
                visible_columns(w).eq(want.iter().copied()),
                "the visible set at {w} cols is {want:?}, got {:?}",
                visible_columns(w).collect::<Vec<_>>(),
            );
        }
        // The service is `svc`, so no body text can spell a header label by accident.
        let m = one_service_model();
        for w in 30..=200u16 {
            let header = header_row(&m, w);
            for col in COLUMN_ORDER {
                let shown = visible_columns(w).any(|v| v == col);
                assert_eq!(
                    header.contains(col.label()),
                    shown,
                    "{:?} at {w} cols (visible: {shown}): {header:?}",
                    col.label(),
                );
            }
            // The two accumulators ADR-0030 deleted stay absent at every width. (The merged
            // header spells `Last Activity`, so a standalone `Activity` header shows only as
            // that substring; `Elapsed` is the clean drift witness.)
            for gone in ["Runs", "Errors", "Elapsed"] {
                assert!(!header.contains(gone), "{gone} is back at {w}: {header:?}");
            }
        }
        // No rung can drop the irreducible core — at *any* width, not just the ladder's.
        for w in 1..=200u16 {
            let cols: Vec<Column> = visible_columns(w).collect();
            assert_eq!(
                &cols[..2],
                &[Service, State],
                "the core at {w} cols: {cols:?}"
            );
        }
    }

    /// The `(service, age, countdown)` the [`duration_band_model`] fixture renders — the
    /// expected `Last Activity` / `Next Run` tokens, empty where the cell is blank. Spelled
    /// beside the fixture so a guard cannot drift from the model it drives.
    const DURATION_BANDS: [(&str, &str, &str); 5] = [
        ("secs", "12s", "2m 30s"),
        ("hourly", "1h 5m", "47m 12s"),
        ("yearly", "365d 23h", "365d 23h"),
        ("fresh", "now", "12s"),
        ("never", "", ""),
    ];

    /// A five-service list model whose two duration cells span every `format_elapsed` unit band
    /// — seconds, mixed, and the `365d 23h` ceiling that exactly saturates [`NEXT_COL_WIDTH`] —
    /// plus the two non-numeric cases: `fresh`, whose sub-second age reads the word `now`, and
    /// `never`, in flight with no output yet, so **both** its duration cells are blank. `never`
    /// doubles as the negative control for the columns that stay left: a `▶ Busy` composite in
    /// the `State` cell and a `Trigger` label too long for its 16-cell reserve. The rendered
    /// tokens are [`DURATION_BANDS`]; returned with the `now` they are measured against, so a
    /// render through [`render_list_buf_at`] is deterministic.
    fn duration_band_model() -> (DashboardModel, Instant) {
        use crate::model::{CardModel, DashboardModel};
        const YEAR_ISH: u64 = 365 * 86_400 + 23 * 3600;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("secs", "Every 30s", false),
                CardModel::seed("hourly", "Every 1h", false),
                CardModel::seed("yearly", "Daily at 09:15", false),
                CardModel::seed("fresh", "Every 15s", false),
                CardModel::seed("never", "Every 100ms~1500ms", false),
            ],
        );
        // Far enough past the seed instant that a 365-day-old anchor is still a real `Instant`.
        let now = m.started + Duration::from_hours(9600);
        let ago = |secs: u64| Some(now.checked_sub(Duration::from_secs(secs)).unwrap());
        let due = |secs: u64| Some(now + Duration::from_secs(secs));
        for (card, age, next) in [
            (0usize, ago(12), due(2 * 60 + 30)),
            (1, ago(3600 + 5 * 60), due(47 * 60 + 12)),
            (2, ago(YEAR_ISH), due(YEAR_ISH)),
            // A sub-second age reads `now`, the one non-numeric value in the column.
            (3, ago(0), due(12)),
        ] {
            m.cards[card].badge = Badge::Idle;
            m.cards[card].last_activity_at = age;
            m.cards[card].next_run_at = next;
        }
        // In flight with no output yet: no age to show, and a running card is not parked, so it
        // carries no countdown either — the `Next` cell is the complement of the `▶ Busy` badge.
        m.cards[4].badge = Badge::Busy;
        m.cards[4].in_flight_since = Some(now.checked_sub(Duration::from_secs(90)).unwrap());
        m.cards[4].last_activity_at = None;
        m.cards[4].next_run_at = None;
        (m, now)
    }

    #[test]
    fn the_duration_columns_flush_right_at_every_rung() {
        // Both duration columns flush **right**, so their magnitudes stack on one
        // screen column the way the run tree's `TOOK` rail already does. Driven on the real
        // render over a fixture spanning every unit band (`12s` … `365d 23h`), the word `now`,
        // and both blank cases. The predicate is derived, not hand-padded: each cell is read
        // *untrimmed* over the column's own `(x, width)` span (`column_span`, off the named
        // `*_COL_WIDTH` reserve), and "no trailing space" over that span is exactly "this cell
        // ends on the column's right boundary" — so every cell ending there *is* "each
        // column's cells end on one screen column".
        let (m, now) = duration_band_model();
        let h = 24u16;
        // Every band the ladder has for `Last Activity`, derived through `shed_rung`:
        // `shed_rung(0)` is the top rung (all five columns —
        // `the_list_sheds_along_the_ladder`); one cell below it
        // `Trigger` is shed and `Next Run` becomes the rightmost column, where it must still
        // flush right; one cell below `shed_rung(1)` `Next Run` goes too and `Last Activity`
        // is rightmost. Both `color` legs run the same assertions over the same geometry:
        // alignment is geometry, so `NO_COLOR` renders the identical cells.
        for w in [shed_rung(0), shed_rung(0) - 1, shed_rung(1) - 1] {
            for palette in [Palette::Plain, Palette::Ansi] {
                let terminal = render_list_buf_at(&m, now, w, h, palette);
                let buf = terminal.backend().buffer();
                let liveness = column_span(buf, w, Column::Liveness)
                    .unwrap_or_else(|| panic!("`Last Activity` renders at {w} cols"));
                let next = column_span(buf, w, Column::Next);
                assert_eq!(
                    next.is_some(),
                    w >= shed_rung(1),
                    "`Next Run` renders down to the second rung ({w} cols, palette {palette:?})",
                );

                for (name, age, countdown) in DURATION_BANDS {
                    let y = (0..h)
                        .find(|&y| row_text(buf, y, w).contains(name))
                        .unwrap_or_else(|| panic!("the {name} row renders at {w} cols"));
                    let cells = std::iter::once((Column::Liveness, liveness, age))
                        .chain(next.map(|span| (Column::Next, span, countdown)));
                    for (col, (x, width), want) in cells {
                        let slice = column_slice(buf, w, x, width, y);
                        if want.is_empty() {
                            // A blank cell right-flushes to the same spaces it painted before.
                            assert!(
                                slice.chars().all(|c| c == ' '),
                                "the {name} row's {} cell is blank at {w} cols (palette {palette:?}): \
                                 {slice:?}",
                                col.label(),
                            );
                            continue;
                        }
                        // The fixture provably spans the bands: a silently-empty column cannot
                        // pass the flush assertion vacuously.
                        assert_eq!(
                            slice.trim(),
                            want,
                            "the {name} row's {} cell at {w} cols (palette {palette:?}): {slice:?}",
                            col.label(),
                        );
                        assert_eq!(
                            slice.trim_end(),
                            slice.as_str(),
                            "the {name} row's {} cell flushes to its column's right edge \
                             (x {x}..{}) at {w} cols (palette {palette:?}): {slice:?}",
                            col.label(),
                            x + width,
                        );
                    }
                }

                // On the same frame: the columns that stay **left** are untouched. The
                // `▶ Busy` composite still starts at the `State` column's left edge (glyph
                // flush), and an over-long `Trigger` — where the ladder still keeps it, i.e.
                // only at the top rung — still starts at its own and elides with `…` through
                // `treeview::truncate_width`.
                let y = (0..h)
                    .find(|&y| row_text(buf, y, w).contains("never"))
                    .expect("the never row renders");
                let (sx, sw) = column_span(buf, w, Column::State).expect("`State` is never shed");
                let state = column_slice(buf, w, sx, sw, y);
                assert!(
                    state.starts_with("▶ Busy 1m 30s"),
                    "the busy badge composite stays flush left at {w} cols (palette {palette:?}): \
                     {state:?}",
                );
                let trigger_span = column_span(buf, w, Column::Trigger);
                assert_eq!(
                    trigger_span.is_some(),
                    w >= shed_rung(0),
                    "`Trigger` is the first column shed, so it renders only at the top rung \
                     ({w} cols, palette {palette:?})",
                );
                if let Some((tx, tw)) = trigger_span {
                    let trigger = column_slice(buf, w, tx, tw, y);
                    assert!(
                        trigger.starts_with("Every 100ms") && trigger.ends_with('…'),
                        "the over-long Trigger stays flush left and elides at {w} cols \
                         (palette {palette:?}): {trigger:?}",
                    );
                }
                // `Service` is content-fit, so it has no reserved span at all. Its cell starts
                // at x 0 and — the board being flat, which draws no group header and so reserves
                // no chevron column — so does its *content*: the row opens on its mark
                // (pre-existing geometry, nothing to do with alignment).
                assert!(
                    column_span(buf, w, Column::Service).is_none(),
                    "the content-fit `Service` column reserves no width",
                );
                let row = row_text(buf, y, w);
                let mark = glyph(buf, 0, y);
                assert!(
                    !mark.trim().is_empty(),
                    "a flat Service cell opens on its mark at column 0, {w} cols: {row:?}",
                );
            }
        }
    }

    #[test]
    fn the_list_header_is_unchanged_by_the_duration_flush() {
        // `"Last Activity"` (13) and `"Next Run"` (8) exactly saturate their columns
        // ([`every_fixed_column_holds_its_widest_cell`] pins the widths), so
        // routing the header through `column_alignment` cannot move a glyph — the on-screen
        // change is provably **body**-only. The two literals are captured from the render, never
        // hand-edited; the table **stretches** above the floor (ADR-0070 §6 as amended),
        // spending the right-hand dead space on `Service` and `Trigger` — so both rows end on
        // `"Next Run"`'s last cell instead of on a run of
        // blanks. 90 is the ladder's top rung, i.e. the stretch floor itself, where the slack is
        // zero; 120 is a roomy terminal, where `Trigger` has taken a quarter of it. 86 is
        // deliberately not used — `Trigger` is shed there.
        let (m, now) = duration_band_model();
        let ninety = "Service                  State                 Trigger            Last Activity   Next Run";
        let one_twenty = "Service                                         State                 Trigger                   Last Activity   Next Run";
        for (w, want) in [(90u16, ninety), (120u16, one_twenty)] {
            let terminal = render_list_buf_at(&m, now, w, 24, Palette::Plain);
            let buf = terminal.backend().buffer();
            assert_eq!(
                header_line(buf, w),
                want,
                "the column-header row is unchanged at {w} cols",
            );
            // …and why it is: each duration label fills its whole reserved span, so both edges
            // land on the same glyphs. The header nonetheless resolves its edge through the
            // same `column_alignment` call the body makes.
            for col in [Column::Liveness, Column::Next] {
                let (x, width) = column_span(buf, w, col).expect("the full set renders");
                assert_eq!(
                    column_slice(buf, w, x, width, LIST_TITLE_ROWS),
                    col.label(),
                    "the {} header saturates its {width}-cell column at {w} cols",
                    col.label(),
                );
            }
        }
    }

    #[test]
    fn the_run_header_lands_on_the_lists_columns_at_every_width() {
        // Parity: the run view's pinned list-row header renders through the
        // *same* `row_cell`, the same `Column`s and the same `column_constraint` widths, so it
        // sheds at the list's widths and its age/countdown cells land on the list body's screen
        // columns, padding included — above the floor too, where both resolve the widened
        // `Service`/`Trigger` through the one `column_render_width` family. ONE fixture
        // carrying a distinctive value in each shedding column, ONE predicate, asserted on both
        // rendered surfaces — not two hand-written expected strings.
        use crate::layout::{service_row, top_level_lead, NameStyle};
        use crate::model::{CardModel, DashboardModel};
        let h = 24u16;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("lunchbox.deploy", "interval·1h", false)],
        );
        let now = m.started + Duration::from_secs(3600);
        m.cards[0].badge = Badge::Idle;
        m.cards[0].last_activity_at =
            Some(now.checked_sub(Duration::from_secs(2 * 60 + 5)).unwrap()); // `2m 5s`
        m.cards[0].next_run_at = Some(now + Duration::from_secs(45 * 60 + 30)); // `45m 30s`

        // The row the run view pins: the shared `service_row` seam with an **empty** connector
        // (a header sits at column 0, not under a group). The row the *list* draws spends the
        // view-keyed `top_level_lead` first — nothing on this flat board.
        let header_row = service_row(&m, &m.cards[0], "", NameStyle::Qualified, now);
        let list_row = service_row(
            &m,
            &m.cards[0],
            top_level_lead(&m),
            NameStyle::Qualified,
            now,
        );
        let widths = [
            200u16,
            160,
            100,
            shed_rung(0),
            shed_rung(0) - 1,
            shed_rung(1),
            shed_rung(1) - 1,
            shed_rung(2),
            shed_rung(2) - 1,
            40,
        ];
        for w in widths {
            // The premise "the same screen columns" rides on: the content-fit `Service` column
            // resolves to the same width on both surfaces.
            assert_eq!(
                service_col_width(service_cell_content_width(&list_row), w),
                service_col_width(service_cell_content_width(&header_row), w),
                "the Service column differs between the surfaces at {w} cols",
            );
            let list = render_list_buf_at(&m, now, w, h, Palette::Plain);
            let list_buf = list.backend().buffer();
            let run = render_header_buf(&header_row, w, Palette::Plain);
            let run_buf = run.backend().buffer();
            let y = (LIST_TITLE_ROWS + 1..h)
                .find(|&y| row_text(list_buf, y, w).contains("lunchbox."))
                .expect("the list row renders");
            let (list_line, run_line) = (row_text(list_buf, y, w), row_text(run_buf, 0, w));
            // (needle, its column, whether the ladder keeps it) — the trigger goes first, then
            // the countdown, then the age; the name and the badge never go.
            for (needle, col, kept) in [
                ("interval·1h", Some(Column::Trigger), w >= shed_rung(0)),
                ("45m 30s", Some(Column::Next), w >= shed_rung(1)),
                ("2m 5s", Some(Column::Liveness), w >= shed_rung(2)),
                ("lunchbox.", None, true),
                ("● Idle", None, true),
            ] {
                assert_eq!(list_line.contains(needle), kept, "list {needle:?} at {w}");
                assert_eq!(run_line.contains(needle), kept, "run {needle:?} at {w}");
                let Some(col @ (Column::Liveness | Column::Next)) = col.filter(|_| kept) else {
                    continue;
                };
                let (x, width) = column_span(list_buf, w, col).expect("a visible column");
                let from_list = column_slice(list_buf, w, x, width, y);
                assert_eq!(
                    from_list.trim(),
                    needle,
                    "the list's {col:?} cell at {w} cols"
                );
                assert_eq!(
                    column_slice(run_buf, w, x, width, 0),
                    from_list,
                    "the run header's {col:?} cell leaves the list's span (x {x}..{}) at {w} cols",
                    x + width,
                );
            }
        }
    }

    #[test]
    fn the_column_widths_fit_then_fill_the_terminal() {
        use crate::tracetree::NodeStatus;
        // ADR-0070 §6 as amended, pure, swept over every width and five very different boards
        // (an empty frame, the floor, the assumed want, a long name, an absurd one):
        //
        // (a) from 30 up, the columns the table lays out fit the terminal — ratatui is never
        //     over-constrained, so it never shrinks a `Length` below its named width (without
        //     the shed, a 40-col terminal would clip the `State` badge). Read over
        //     `column_render_width`, so the `Trigger` stretch is charged too;
        // (b) at and above the stretch floor they sum to the width **exactly** — a range, not a
        //     handful of widths, to catch an off-by-one in the `slack / TRIGGER_SLACK_SHARE`
        //     rounding;
        // (c) `State`, `Last Activity` and `Next Run` are format-saturated (their widest value
        //     equals their header), so they keep their named reserve at every width;
        // (d) above the floor every column is a function of the terminal width **alone**, the
        //     `Trigger` share stays capped, and the two shares spend the whole slack — none of
        //     it leaks into the gutter, which `COLUMN_SPACING` shares with the `Queues` section;
        // (e) below it the slack is zero, `Trigger` is its bare reserve, and `Service` is the
        //     narrow clamp, spelled out here rather than delegated so an edit to the narrow branch
        //     fails instead of agreeing with itself. Below 30 the ladder is exhausted and the
        //     floor wins over `avail` ("identity last").
        //
        // The rendered fill is pinned by `the_list_header_is_unchanged_by_the_duration_flush`.
        assert_eq!(COLUMN_SPACING, 3, "the gutter is unchanged by the stretch");
        let floor = stretch_floor();
        for w in 20..=400u16 {
            let cols: Vec<Column> = visible_columns(w).collect();
            let gaps = COLUMN_SPACING * (cols.len() as u16 - 1);
            let reserve = column_reserve(cols.iter().copied());
            assert_eq!(
                reserve,
                cols.iter().copied().filter_map(column_width).sum::<u16>() + gaps,
                "the reserve at {w} is the named widths plus one gap per adjacent pair",
            );
            let avail = w.saturating_sub(reserve);
            for content in [0u16, SERVICE_COL_MIN, SERVICE_COL_WANT, 46, 200] {
                let at = format!("{w} cols, {content} cells of content");
                let width = |col: Column| column_render_width(col, content, w);
                let laid = cols.iter().map(|&c| width(c)).sum::<u16>() + gaps;
                if w >= 30 {
                    assert!(laid <= w, "{at}: {laid} over-constrains the table");
                }
                for col in [Column::State, Column::Liveness, Column::Next] {
                    assert_eq!(
                        Some(width(col)),
                        column_width(col),
                        "{at}: {col:?} stretched"
                    );
                }
                if w >= floor {
                    assert_eq!(laid, w, "{at}: the table lays out {laid}");
                    for col in COLUMN_ORDER {
                        let empty = column_render_width(col, 0, w);
                        assert_eq!(width(col), empty, "{at}: {col:?} moves with its content");
                    }
                } else {
                    let fit = content.clamp(SERVICE_COL_MIN, avail.max(SERVICE_COL_MIN));
                    assert_eq!(service_col_width(content, w), fit, "{at}: not content-fit");
                }
            }
            if w >= floor {
                let trigger_share = trigger_col_width(w) - TRIGGER_COL_WIDTH;
                let service_share = service_col_width(0, w) - SERVICE_COL_WANT;
                assert_eq!(
                    trigger_share + service_share,
                    list_slack(w),
                    "{w}: the slack"
                );
                assert!(trigger_share <= TRIGGER_STRETCH_MAX, "{w}: {trigger_share}");
            } else {
                assert_eq!(list_slack(w), 0, "no slack at {w} cols");
                for col in COLUMN_ORDER {
                    assert_eq!(
                        reserved_col_width(col, w),
                        column_width(col),
                        "{w}: {col:?}"
                    );
                }
            }
        }

        // The content the narrow regime sizes to: a **real** peek's long trace must not
        // inflate the column (its cell is emptied and overpainted), while a service row counts
        // its composed string, the reconcile marker already baked in.
        let row = |service: &str, kind: RowKind| Row {
            name_range: 0..service.len(),
            service: service.to_owned(),
            name: String::new(),
            trigger: String::new(),
            liveness: String::new(),
            liveness_stale: false,
            next: String::new(),
            next_far: false,
            kind,
        };
        let peek = row(
            "     a very long captured trace line that would blow the column wide open",
            RowKind::Peek {
                status: Some(NodeStatus::Ok),
            },
        );
        let orphan = row(
            "◇ 🪦lunchbox_report",
            RowKind::Service {
                badge: Badge::Idle,
                orphan: true,
                stale: false,
                elapsed: None,
                mark: Mark::Parked,
                mark_range: 0.."◇".len(),
            },
        );
        assert_eq!(service_cell_content_width(&peek), 0);
        assert_eq!(
            service_cell_content_width(&orphan),
            orphan.service.width() as u16
        );
    }

    #[test]
    fn below_the_floor_a_collapse_or_the_lens_moves_no_column() {
        // One below the stretch floor the `Service` column is content-fit, sized to the
        // FULLY-EXPANDED, unfiltered row set, so neither a collapse nor the busy lens can drop
        // the widest name from the measurement and pull every fixed column leftward on one
        // keypress — the shape a visible-only measurement would have. Each row renders a board
        // before and after, and every visible header must hold its x; its needle shows on
        // exactly one side, which keeps the equality non-vacuous. The lens boards put a short
        // `Busy` service beside a long, wide-unicode (CJK + emoji + diacritics) `Idle`
        // group-mate whose cell genuinely sizes the column (below the `avail` clamp), on both
        // board shapes. Above the floor the column is width-derived (the width sweep), and
        // `a_wide_board_holds_every_column_x_…` is that side's render guard.
        use crate::model::{CardModel, DashboardModel, UiIntent};
        let (w, h) = (stretch_floor() - 1, 24u16);
        let mut group = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("short", "manual", false),
                CardModel::seed(
                    "a_very_long_service_name_that_would_blow_the_service_column_wide_open",
                    "manual",
                    false,
                ),
                CardModel::seed("宽字符宽字符宽字符服务", "manual", false),
            ],
        );
        for card in &mut group.cards {
            card.group = "root.conf".to_owned();
        }
        // The board boots flat (ADR-0066 amendment), where there is nothing to fold; the tree
        // lands collapsed, so expanding it brings the long members on screen.
        group.apply_intent(UiIntent::ViewToggle);
        let mut expanded = group.clone();
        expanded.select_initial();
        expanded.apply_intent(UiIntent::ToggleCollapse);
        let lens_board = |grouped: bool| {
            let mut m = DashboardModel::seed(
                "root.conf",
                Instant::now(),
                vec![
                    CardModel::seed("lunchbox.vakt", "Manual", false),
                    CardModel::seed("lunchbox.kväll_📈_宽字", "Every 1h", false),
                ],
            );
            for c in &mut m.cards {
                c.group = "lunchbox".to_owned();
                c.badge = Badge::Idle;
            }
            m.cards[0].badge = Badge::Busy;
            if grouped {
                m.apply_intent(UiIntent::ViewToggle);
                m.apply_intent(UiIntent::GroupExpandAll);
            }
            let mut lensed = m.clone();
            lensed.apply_intent(UiIntent::FilterBusyToggle);
            (m, lensed)
        };
        let quiet = as_painted("kväll_📈_宽字");
        let (flat, flat_lensed) = lens_board(false);
        let (tree, tree_lensed) = lens_board(true);
        // (what, before, after, the needle only `before` or only `after` shows, it sizes Service)
        let cases = [
            ("collapse", &group, &expanded, "宽 字 符", false),
            ("flat lens", &flat, &flat_lensed, quiet.as_str(), true),
            ("grouped lens", &tree, &tree_lensed, quiet.as_str(), true),
        ];
        let columns: Vec<Column> = visible_columns(w).collect();
        let xs = |m: &DashboardModel| -> Vec<usize> {
            let terminal = render_list_buf(m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            columns
                .iter()
                .map(|col| header_x(buf, w, col.label()).expect("a visible header"))
                .collect()
        };
        let shows = |m: &DashboardModel, needle: &str| {
            body_rows(m, m.started, w, h)
                .iter()
                .any(|row| row.contains(needle))
        };
        for (what, before, after, needle, sizes) in cases {
            assert_ne!(
                shows(before, needle),
                shows(after, needle),
                "{what}: vacuous"
            );
            let at = xs(before);
            if sizes {
                let col_w = (at[1] - at[0]) as u16 - COLUMN_SPACING;
                assert!(
                    col_w < service_col_width(u16::MAX, w),
                    "{what}: the long name does not size the column ({col_w})",
                );
            }
            assert_eq!(xs(after), at, "{what} moved a column: {columns:?}");
        }
    }

    /// The rightmost non-blank column of row `y` scanning `[0, limit)` — a name ends where the
    /// blanks before the next (fixed) column begin, so this pins where the Service content stops.
    fn last_nonblank_before(buf: &ratatui::buffer::Buffer, y: u16, limit: usize) -> usize {
        (0..limit)
            .rev()
            .find(|&x| buf.cell((x as u16, y)).map(ratatui::buffer::Cell::symbol) != Some(" "))
            .expect("a non-blank cell before the limit")
    }

    #[test]
    fn state_hugs_the_widest_service_cell_below_the_floor() {
        // Parity of `service_col_width` against the rendered cell: one below the
        // stretch floor — the widest terminal on which `Service` is still content-fit, and so
        // the widest on which "hugs" is a claim at all — the `State` column begins exactly
        // `COLUMN_SPACING` cells past the widest rendered name, which renders whole: the
        // computed width equals the rendered content width, with no dead gap. The width counts
        // the deepest *indented* row, not the bare leaf label: a grouped member sits behind a
        // connector+mark prefix, so its cell is wider than its name.
        use crate::model::{CardModel, DashboardModel, UiIntent};
        let w = stretch_floor() - 1;
        let flat = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("db", "manual", false),
                CardModel::seed("lunchbox_nightly_report", "interval·1h", false),
                CardModel::seed("web", "daily·09:00", false),
            ],
        );
        let mut grouped = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("lunchbox_report_gen", "manual", false),
                CardModel::seed("sib", "manual", false),
            ],
        );
        for c in &mut grouped.cards {
            c.group = "lunchbox.conf".to_owned();
            c.badge = Badge::Idle;
        }
        grouped.select_initial();
        grouped.apply_intent(UiIntent::ToggleCollapse);
        for (m, name) in [
            (flat, "lunchbox_nightly_report"),
            (grouped, "lunchbox_report_gen"),
        ] {
            let h = 24u16;
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(name))
                .unwrap_or_else(|| panic!("{name} renders in full"));
            // Fixture health: the widest cell is genuinely *fitted*, not clamped to `avail` — a
            // clamped column would hug nothing and the equality below would pass for the wrong
            // reason.
            let widest = list_view(&m, m.started, stock())
                .rows
                .iter()
                .filter(|r| r.service.contains(name))
                .map(service_cell_content_width)
                .max()
                .expect("the row is in the view");
            let avail = w - column_reserve(visible_columns(w));
            assert!(widest < avail, "{name}: {widest} cells against {avail}");
            let state_x = header_x(buf, w, "State").expect("State header");
            assert_eq!(
                state_x,
                last_nonblank_before(buf, y, state_x) + 1 + COLUMN_SPACING as usize,
                "{name}: State does not begin exactly one gap past the widest name",
            );
        }
    }

    #[test]
    fn a_wide_board_holds_every_column_x_through_add_rename_filter_collapse_and_view() {
        // Rendered: the operator's half of the claim above. One adversarial grouped board
        // — a short `Busy` name, a 76-cell ASCII name past this terminal's `Service` budget,
        // and a CJK + emoji + diacritic name — rendered at a stretched width, then put through
        // every mutation that would reflow a content-fit column: a service **added**, one
        // **renamed** to something far longer, the busy lens (`b`), a group collapse, and the
        // `v` view toggle. Every header x is captured after each and must be unmoved.
        use crate::model::{Badge, CardModel, DashboardModel, UiIntent};
        /// One mutation of the board: two that change what the rows *say* — the axis a
        /// content-fit column follows — and three keypresses that change which rows show.
        enum Step {
            Add,
            Rename,
            Key(UiIntent),
        }
        const LONG: &str =
            "lunchbox_nightly_report_generator_for_the_whole_estate_and_then_a_little_more";
        const WIDE: &str = "reports_📈_début_för_långa_宽字符";
        let (w, h) = (160u16, 20u16);
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("vakt", "Manual", false),
                CardModel::seed(LONG, "Every 1h", false),
                CardModel::seed(WIDE, "Monthly at 09:15", false),
            ],
        );
        for c in &mut m.cards {
            c.group = "lunchbox".to_owned();
            c.badge = Badge::Idle;
        }
        m.cards[0].badge = Badge::Busy;
        m.apply_intent(UiIntent::ViewToggle); // the grouped tree
        m.apply_intent(UiIntent::GroupExpandAll);
        let now = m.started;

        let xs = |m: &DashboardModel| -> Vec<usize> {
            let terminal = render_list_buf_at(m, now, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            visible_columns(w)
                .map(|col| {
                    header_x(buf, w, col.label())
                        .unwrap_or_else(|| panic!("{} header at {w} cols", col.label()))
                })
                .collect()
        };
        // Fixture health: the longest name genuinely outgrows the column at this width, so a
        // content-fit `Service` would be pinned at its `avail` clamp and the equalities below
        // could not tell a width-pure column from a saturated one.
        let view = list_view(&m, now, stock());
        assert!(
            view.service_content_width > service_col_width(0, w),
            "the {}-cell board outgrows the {}-cell Service column at {w} cols",
            view.service_content_width,
            service_col_width(0, w),
        );

        let before = xs(&m);
        for (label, step) in [
            ("adding a service", Step::Add),
            ("renaming a service", Step::Rename),
            ("the busy lens", Step::Key(UiIntent::FilterBusyToggle)),
            ("a group collapse", Step::Key(UiIntent::ToggleCollapse)),
            ("the v view toggle", Step::Key(UiIntent::ViewToggle)),
        ] {
            match step {
                Step::Add => {
                    let mut extra = CardModel::seed(
                        "lunchbox_a_brand_new_and_conspicuously_long_service_name",
                        "Every 5m",
                        false,
                    );
                    extra.group = "lunchbox".to_owned();
                    extra.badge = Badge::Idle;
                    m.cards.push(extra);
                }
                Step::Rename => m.cards[0].name = format!("{WIDE}_{WIDE}"),
                Step::Key(intent) => {
                    m.select_initial();
                    m.apply_intent(intent);
                }
            }
            assert_eq!(xs(&m), before, "{label} moved a column at {w} cols");
        }
    }

    #[test]
    fn the_trigger_cell_elides_against_its_stretched_width() {
        // A cadence is echoed verbatim from config, so a jittered `every 100ms~1500ms`
        // builds an 18-cell label the app cannot bound — the only one in the vocabulary past
        // the bare `TRIGGER_COL_WIDTH` reserve. Painted through a bare `Constraint::Length` it
        // would clip to `Every 100ms~150` and say nothing; it must end in `…` instead (elision
        // inside a token is fine — the marker is what matters). The cell's eliding budget is
        // the column's **stretched** width: at the stretch floor, where `Trigger` is its bare
        // reserve, the cadence elides while the saturating `Monthly at 09:15` renders whole,
        // and at the first width whose share has caught up the cadence renders whole too. Both
        // halves read the column's own span off a real buffer, so the `Constraint` and the
        // elide budget are proven to agree rather than merely both being called.
        use crate::model::{CardModel, DashboardModel};
        const CADENCE: &str = "Every 100ms~1500ms";
        let now = Instant::now();
        let m = DashboardModel::seed(
            "jitter.conf",
            now,
            vec![
                CardModel::seed("weather.keep_alive", CADENCE, false),
                CardModel::seed("lunchbox.announcer", "Monthly at 09:15", false),
            ],
        );
        let want = CADENCE.width() as u16;
        assert!(
            want > TRIGGER_COL_WIDTH,
            "the fixture's cadence outgrows the bare reserve, so the floor half is not vacuous",
        );
        let grown = (stretch_floor()..=400)
            .find(|&w| trigger_col_width(w) >= want)
            .expect("the share catches an 18-cell cadence");

        let cell = |w: u16, needle: &str| -> String {
            let terminal = render_list_buf_at(&m, now, w, 12, Palette::Plain);
            let buf = terminal.backend().buffer();
            let (x, width) = column_span(buf, w, Column::Trigger).expect("the Trigger column");
            let y = (0..12u16)
                .find(|&y| row_text(buf, y, w).contains(needle))
                .unwrap_or_else(|| panic!("the {needle} row renders"));
            column_slice(buf, w, x, width, y)
        };

        let floor = stretch_floor();
        assert_eq!(
            cell(floor, "keep_alive"),
            "Every 100ms~150…",
            "the floor elides"
        );
        assert_eq!(
            cell(floor, "announcer"),
            "Monthly at 09:15",
            "the boundary is whole"
        );

        let stretched = cell(grown, "keep_alive");
        assert_eq!(
            stretched.chars().count(),
            trigger_col_width(grown) as usize,
            "the cell spans the whole stretched column at {grown} cols: {stretched:?}",
        );
        assert_eq!(
            stretched.trim_end(),
            CADENCE,
            "the grown column renders the cadence whole at {grown} cols: {stretched:?}",
        );
    }

    #[test]
    fn info_sections_are_boxed_panels_with_bold_uncoloured_headers() {
        // Each section renders as a bordered panel with its header riding the top
        // border (`┌ Overview ─┐`, the k9s/lazygit look), not a bare underlined word — every
        // box glyph renders and each of the five headers sits on a `┌` line. NO_COLOR degrades
        // cleanly: the header is bold and colour-**independent** (cyan stays reserved for
        // `Busy`), and a border glyph on its line is plain, so the panel needs no colour to
        // read as a group.
        use ratatui::backend::TestBackend;
        let lines = structured_trigger_info_lines(160, 40);
        let whole = lines.concat();
        for g in ["┌", "┐", "└", "┘", "─", "│"] {
            assert!(whole.contains(g), "the info panels draw no {g}: {lines:?}");
        }
        for header in INFO_SECTION_HEADERS {
            assert!(
                lines.iter().any(|l| l.contains(header) && l.contains('┌')),
                "the {header} header rides no panel top border: {lines:?}"
            );
        }
        let (w, h) = (100u16, 30u16);
        let mut m = one_service_model();
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started, stock()).expect("the info view is open");
        for palette in [Palette::Plain, Palette::Ansi] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_info(frame, &view, palette))
                .unwrap();
            let buf = terminal.backend().buffer();
            // The `O` of `Overview` in its top-border line, and a `─` of the fill after it.
            let (ox, dash, y) = (0..h)
                .find_map(|y| {
                    let ox = row_text(buf, y, w).find("Overview")? as u16;
                    let dash = (0..w).find(|&x| glyph(buf, x, y) == "─")?;
                    Some((ox, dash, y))
                })
                .expect("the Overview header renders in a top-border line");
            let cell = buf.cell((ox, y)).unwrap();
            assert_eq!(
                (cell.fg, cell.modifier.contains(Modifier::BOLD)),
                (Color::Reset, true),
                "{palette:?}: the section header is bold with no fg"
            );
            assert_eq!(
                cell_fg(buf, dash, y),
                Some(Color::Reset),
                "{palette:?}: the border"
            );
        }
    }

    #[test]
    fn the_info_state_row_wears_the_badge_accent() {
        // The State row's value and the badge glyph immediately before it carry the
        // status accent the badges use: a busy service reads `▶ Busy 8s (running)`, cyan
        // (== `badge_style(Busy)`) under colour, and under NO_COLOR bold with no fg — the busy
        // baseline the accent degrades to.
        use crate::event::ServiceEvent;
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 30u16);
        let mut m = one_service_model();
        let svc = m.cards[0].name.clone();
        m.apply(ServiceEvent::RunStarted { service: svc }, m.started);
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started + Duration::from_secs(8), stock())
            .expect("the info view is open");
        for (palette, fg) in [(Palette::Ansi, Color::Cyan), (Palette::Plain, Color::Reset)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_info(frame, &view, palette))
                .unwrap();
            let buf = terminal.backend().buffer();
            // The panel borders are multi-byte, so the glyph is found by cell, not byte offset.
            let (gx, y) = (0..h)
                .filter(|&y| row_text(buf, y, w).contains("Busy 8s (running)"))
                .find_map(|y| Some(((0..w).find(|&x| glyph(buf, x, y) == "▶")?, y)))
                .expect("the State row renders the busy glyph before its phrase");
            // The glyph sits immediately before the value: `▶`, a space, then `B`.
            assert_eq!(glyph(buf, gx + 2, y), "B", "the glyph precedes the value");
            for x in [gx, gx + 2] {
                let cell = buf.cell((x, y)).unwrap();
                assert_eq!(
                    (cell.fg, cell.modifier.contains(Modifier::BOLD)),
                    (fg, true),
                    "{palette:?}: the State cell at {x} lost the badge accent"
                );
            }
        }
    }

    /// Drives the real `info_view` for a service carrying a **structured** kanban trigger and
    /// one completed run, renders it, and returns the body lines — the fixture the panel, grid
    /// and two-up render tests share, so all of them read one realistic (URL + spaced list
    /// value) render, not a canned fixture per assertion.
    fn structured_trigger_info_lines(w: u16, h: u16) -> Vec<String> {
        use crate::event::ServiceEvent;
        use crate::model::UiIntent;
        use ratatui::backend::TestBackend;
        let mut m = one_service_model();
        // A realistic kanban trigger block: a URL board and a space-containing pick list, plus
        // a run so the Usage two-up carries real counters.
        m.cards[0].trigger_detail = "kanban · board https://kanban.test/b/abc · \
             pick_from Up for Grabs · every 30s"
            .to_owned();
        m.cards[0].trigger_fields = vec![
            ("board".into(), "https://kanban.test/b/abc".into()),
            ("pick_from".into(), "Up for Grabs".into()),
            ("every".into(), "30s".into()),
        ];
        let service = m.cards[0].name.clone();
        let elapsed = Duration::from_secs(4);
        let at = m.started + elapsed;
        m.apply(
            ServiceEvent::RunStarted {
                service: service.clone(),
            },
            m.started,
        );
        m.apply(ServiceEvent::RunOk { service, elapsed }, at);
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, at, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..h).map(|y| row_text(buf, y, w)).collect()
    }

    /// The (`label_start`, `value_start`) char columns of the info-view line whose label is
    /// `label`: find the label as a char run (the lines carry wide box glyphs, so byte offsets
    /// lie), then the first non-space after it is the value column. Shared by the panel-alignment
    /// tests.
    fn label_and_value_cols(lines: &[String], label: &str) -> (usize, usize) {
        let label_chars: Vec<char> = label.chars().collect();
        let line = lines
            .iter()
            .find(|l| {
                let c: Vec<char> = l.chars().collect();
                c.windows(label_chars.len()).any(|w| w == label_chars)
            })
            .unwrap_or_else(|| panic!("row {label} renders: {lines:?}"));
        let chars: Vec<char> = line.chars().collect();
        let start = (0..=chars.len().saturating_sub(label_chars.len()))
            .find(|&i| chars[i..i + label_chars.len()] == label_chars[..])
            .unwrap();
        let mut i = start + label_chars.len();
        while i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        (start, i)
    }

    #[test]
    fn info_view_values_align_per_panel_independently() {
        // Each panel pads its label column to its OWN widest label — a wider Trigger label
        // (`Pick from`, 9) does NOT push Overview's narrower values (widest `Next run`, 8)
        // right. Within Overview the value column is shared (State/Group/Next run); across panels
        // Overview's value *offset* from its label (8+3) is narrower than Trigger's (9+3) — proof
        // the alignment is per-panel, not one page-wide column (which would make the two
        // offsets equal).
        let (w, h) = (160u16, 40u16);
        let lines = structured_trigger_info_lines(w, h);
        // Within Overview, the three fields share one value column.
        let (_, state_v) = label_and_value_cols(&lines, "State");
        let (_, group_v) = label_and_value_cols(&lines, "Group");
        let (_, next_v) = label_and_value_cols(&lines, "Next run");
        assert_eq!(state_v, group_v, "Overview values share a value column");
        assert_eq!(state_v, next_v, "Overview values share a value column");
        // Across panels, the value offset from the label is independent per panel.
        let (state_l, state_v) = label_and_value_cols(&lines, "State");
        let (board_l, board_v) = label_and_value_cols(&lines, "Board");
        assert!(
            state_v - state_l < board_v - board_l,
            "Overview's value offset ({}) is narrower than Trigger's ({}) — per-panel alignment, \
             not one page-wide column",
            state_v - state_l,
            board_v - board_l
        );
    }

    /// `s` as the test backend paints it: a 2-cell glyph occupies two buffer cells, whose
    /// continuation reads back as a space, so `row_text` renders `每日` as `"每 日 "`.
    /// Modelling that here keeps the band assertions exact instead of ASCII-only — and it is
    /// what lets a **queue lane** line be compared to the string the layout composed, whatever
    /// wide glyph its lane name spells.
    fn as_painted(s: &str) -> String {
        use unicode_width::UnicodeWidthChar;
        let mut out = String::new();
        for ch in s.chars() {
            out.push(ch);
            if UnicodeWidthChar::width(ch) == Some(2) {
                out.push(' ');
            }
        }
        out
    }

    /// The info page for `one_service_model()`'s service, described with `sentence`, laid
    /// out at `w`×`h` and read back as screen rows. Driven through the **real**
    /// `info_view` + `render_info`, not a hand-built fixture, so the band is observed on
    /// the same path the app takes.
    fn described_info_lines(sentence: &str, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut m = one_service_model();
        m.cards[0].description = sentence.to_owned();
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..h).map(|y| row_text(buf, y, w)).collect()
    }

    #[test]
    fn the_about_band_takes_the_body_width_above_the_panel_grid() {
        // A described service opens with a full-width `About` band above the grid; an
        // undescribed one draws no band and loses no row to it. The band's top border is the
        // body's first row and the first grid header moves down by exactly the band's height
        // — proof it is a full-width band, not a row inside Overview.
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);
        let sentence = "mails the 每日 listing summary ✓ to the ops list";
        let with = described_info_lines(sentence, w, h);

        // Row 0 is the title, row 1 the blank spacer (TITLE_ROWS), so the body starts at 2.
        assert!(
            with[2].contains(ABOUT_HEADER) && with[2].contains('┌'),
            "the About header rides the band's top border on the first body row: {:?}",
            with[2]
        );
        assert!(
            with[3].contains(&as_painted(sentence)),
            "the sentence renders inside the band: {:?}",
            with[3]
        );
        assert!(
            with[4].contains('└'),
            "a one-row band closes on row 4: {:?}",
            with[4]
        );
        // The band spans the whole inset body: it is wider than either grid column, which a
        // two-column page proves by carrying a header past mid-width *below* the band.
        let band_top: Vec<char> = with[2].chars().collect();
        let band_width = band_top.iter().rposition(|&c| c == '┐').unwrap()
            - band_top.iter().position(|&c| c == '┌').unwrap();
        assert!(
            band_width as u16 > w / 2,
            "the band spans the body, not a grid column ({band_width} of {w})"
        );

        // Without a description the grid starts where the band's top border was, and the
        // page is otherwise unchanged below its own offset.
        let mut bare = one_service_model();
        bare.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&bare, bare.started, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        let without: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
        assert!(
            !without.concat().contains(ABOUT_HEADER),
            "no description ⇒ no band anywhere on the page: {without:?}"
        );
        assert!(
            without[2].contains("Overview"),
            "the grid keeps the body's first row when there is no band: {:?}",
            without[2]
        );
        // The band cost exactly its own height and nothing else: the grid's first row moved
        // down by 3 (border, sentence, border) and is otherwise identical.
        assert_eq!(
            with[5], without[2],
            "the grid is unshifted apart from the band"
        );
    }

    #[test]
    fn a_long_about_band_stays_inside_its_panel() {
        // A description longer than the band wraps to a second row and then elides; it
        // never overwrites a panel border and never widens the page. Adversarial input: CJK
        // and emoji (two cells each), a word longer than the narrow band, and enough text to
        // overrun two rows at both widths.
        // 178 characters (under the 200 cap) but 203 display cells — so it overruns two
        // rows of even a 100-cell page's band, and a `chars`-based wrap would not notice.
        let sentence = "📬 mails the 每日 listing summary to the \
                        ops-distribution-list-that-nobody-unsubscribed-from every morning at \
                        a quarter past the hour, and files 重要事項 for the 媒体運用チーム \
                        検索索引 再構築 監査記録 ✓";
        for (w, h) in [(100u16, 24u16), (40u16, 24u16)] {
            let lines = described_info_lines(sentence, w, h);
            let top = lines
                .iter()
                .position(|l| l.contains(ABOUT_HEADER) && l.contains('┌'))
                .unwrap_or_else(|| panic!("the band renders at {w}×{h}: {lines:?}"));
            let bottom = (top + 1..lines.len())
                .find(|&y| lines[y].contains('└'))
                .unwrap_or_else(|| panic!("the band closes at {w}×{h}: {lines:?}"));
            // Two content rows plus its two borders: the band never grows past its budget.
            assert_eq!(
                bottom - top + 1,
                crate::infoview::ABOUT_MAX_ROWS + 2,
                "the band is {} rows at {w}×{h}: {lines:?}",
                bottom - top + 1
            );
            // Every content row sits *inside* the band's borders — the sentence never
            // overwrites the frame.
            for line in &lines[top + 1..bottom] {
                let chars: Vec<char> = line.chars().collect();
                let first = chars.iter().position(|c| !c.is_whitespace()).unwrap();
                let last = chars.iter().rposition(|c| !c.is_whitespace()).unwrap();
                assert_eq!(
                    (chars[first], chars[last]),
                    ('│', '│'),
                    "a band row is bounded by its borders at {w}×{h}: {line:?}"
                );
            }
            // Text was lost, so the last content row ends in the ellipsis.
            let last_row = &lines[bottom - 1];
            assert!(
                last_row.trim_end_matches(['│', ' ']).ends_with('…'),
                "the overflowing band elides at {w}×{h}: {last_row:?}"
            );
            // The page is not widened: the one-column inset `render_info` keeps means
            // nothing is ever painted in screen column 0 or `w-1`.
            for line in &lines[top..=bottom] {
                let chars: Vec<char> = line.chars().collect();
                assert_eq!(chars[0], ' ', "column 0 stays clear at {w}×{h}: {line:?}");
                assert_eq!(
                    chars[w as usize - 1],
                    ' ',
                    "the last column stays clear at {w}×{h}: {line:?}"
                );
            }
        }
    }

    #[test]
    fn info_over_long_value_ellipsizes_without_collapsing_columns() {
        // An over-long (non-URL) trigger value is truncated INSIDE its panel — it never
        // forces the whole page to a single column. Drive an
        // absurdly long `match` list and render wide (160×30): the grid stays 2-col (a right-column
        // header past mid-width) and the value's line carries a `…` ellipsis that sits *before*
        // the panel's right border (the value is clipped, never overwriting the frame).
        use ratatui::backend::TestBackend;
        let (w, h) = (160u16, 30u16);
        let mut m = one_service_model();
        let long = "**/*.{md,rs,toml,txt,json,yaml,yml,lock,cfg,ini,sh,py,js,ts,go}/".repeat(4);
        m.cards[0].trigger_detail = format!("fswatch · match {long}");
        m.cards[0].trigger_fields = vec![("match".into(), long.clone())];
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        let lines: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
        // The grid stays 2-col: a right-column header (Trigger/Usage → right) renders past
        // mid-width — impossible in a single column, so the long value did not collapse the grid.
        let right_header = INFO_SECTION_HEADERS.iter().any(|hdr| {
            lines
                .iter()
                .any(|l| l.match_indices(hdr).any(|(x, _)| x > 80))
        });
        assert!(
            right_header,
            "the grid stays 2-col despite the long value: {lines:?}"
        );
        // The Match value's line is ellipsized, and the `…` sits before the panel's right border
        // — the value clips inside the panel, never overwriting the frame.
        let match_line = lines
            .iter()
            .find(|l| l.contains("Match"))
            .expect("the Match row renders");
        let chars: Vec<char> = match_line.chars().collect();
        let ell = chars
            .iter()
            .position(|&c| c == '…')
            .unwrap_or_else(|| panic!("the over-long value is ellipsized: {match_line:?}"));
        let last_border = chars
            .iter()
            .rposition(|&c| c == '│')
            .expect("the Match row keeps its panel right border");
        assert!(
            ell < last_border,
            "the ellipsis sits inside the panel, before the right border: {match_line:?}"
        );
        // The full untruncated value never renders — it was clipped, not wrapped or shown whole.
        assert!(
            !lines.iter().any(|l| l.contains(&long)),
            "the long value is clipped, not shown whole: {lines:?}"
        );
    }

    #[test]
    fn info_view_usage_counters_pair_two_up() {
        // Two-up: the four short Usage scalars lay two per line — `Runs`/`Tokens` on one
        // line and `Cost`/`Stats` on the next — so the section reads as a laid-out card.
        let (w, h) = (100u16, 40u16);
        let lines = structured_trigger_info_lines(w, h);
        let runs = lines
            .iter()
            .find(|l| l.contains("Runs"))
            .expect("a Runs line renders");
        assert!(
            runs.contains("Tokens"),
            "Runs and Tokens pair on one line: {runs:?}"
        );
        let cost = lines
            .iter()
            .find(|l| l.contains("Cost"))
            .expect("a Cost line renders");
        assert!(
            cost.contains("Stats"),
            "Cost and Stats pair on one line: {cost:?}"
        );
    }

    /// The five section headers, in display order — the drift-checked set the grid tests scan
    /// for (`Trigger` is its own section now, between `Overview` and `Activity`).
    const INFO_SECTION_HEADERS: [&str; 5] = ["Overview", "Trigger", "Activity", "Usage", "Health"];

    #[test]
    fn the_info_grid_lays_two_columns_wide_and_one_narrow() {
        // On a wide terminal the sections lay out in two columns with the FIXED assignment
        // (right: Trigger/Usage), so the `Trigger` header lands past mid-width — impossible in
        // a single column. A narrow terminal stacks every header in the left strip and none in
        // a second column. Either way the realistic values (the trimmed board tail, the spaced
        // `Up for Grabs` pick list) render intact, never clipped by a half-width column.
        // (w, header columns, a column the `Trigger` header must reach past, values)
        for (w, left_strip, trigger_past, values) in [
            (160u16, false, Some(80), &["…/b/abc"][..]),
            (80, true, None, &["…/b/abc", "Up for Grabs"][..]),
        ] {
            let rows = structured_trigger_info_lines(w, 30);
            for header in INFO_SECTION_HEADERS {
                let xs: Vec<usize> = rows
                    .iter()
                    .flat_map(|l| l.match_indices(header).map(|(x, _)| x))
                    .collect();
                assert!(!xs.is_empty(), "{w}: the {header} header renders: {rows:?}");
                if left_strip {
                    assert!(
                        xs.iter().any(|&x| x < 40),
                        "{w}: {header} not left: {rows:?}"
                    );
                    assert!(!xs.iter().any(|&x| x > 80), "{w}: {header} in a 2nd column");
                }
                if let (Some(past), "Trigger") = (trigger_past, header) {
                    assert!(
                        xs.iter().any(|&x| x > past),
                        "{w}: Trigger not right: {rows:?}"
                    );
                }
            }
            let whole = rows.concat();
            for value in values {
                assert!(whole.contains(value), "{w}: {value:?} clipped: {rows:?}");
            }
        }
    }

    #[test]
    fn selected_row_paints_the_background_bar_and_keeps_its_status_fg() {
        use crate::model::{CardModel, DashboardModel, UiIntent};

        // The cell where `service`'s name begins (a NON-state cell, so its bg reads the
        // whole-row bar and its fg reads the status tint). ASCII names → byte offset == col.
        fn name_cell(buf: &ratatui::buffer::Buffer, w: u16, h: u16, service: &str) -> (u16, u16) {
            (0..h)
                .find_map(|y| {
                    let line: String = (0..w).map(|x| glyph(buf, x, y)).collect();
                    line.find(service).map(|x| (x as u16, y))
                })
                .expect("the service name renders somewhere in the table")
        }

        // Three top-level services: `calm` idle, `crashy` crashed, `parked` stopped — the two
        // adversarial fgs (a red badge, a DarkGray whole-row tint) that must stay legible on
        // the bar. Badges set directly, as the group-crash render test does.
        fn model() -> DashboardModel {
            let mut m = DashboardModel::seed(
                "afkd.conf",
                Instant::now(),
                vec![
                    CardModel::seed("calm", "manual", false),
                    CardModel::seed("crashy", "manual", false),
                    CardModel::seed("parked", "manual", false),
                ],
            );
            m.cards[1].badge = Badge::Crashed;
            m.cards[2].badge = Badge::Stopped;
            m.select_initial(); // row 0 — `calm`
            m
        }

        let (w, h) = (100u16, 24u16);

        // Selection on `calm` (row 0). Under color the selected row's plain name cell carries
        // the `SELECTION_BG` bar; the unselected `crashy` row's same cell keeps the default bg
        // and is not dimmed (the board is back at full brightness). The crashed row is
        // neutral: its name cell keeps the `Reset` fg on both palettes, the red alarm confined
        // to its `✕` badge cell rather than flooded across the line.
        let m = model();
        let colored = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = colored.backend().buffer();
        let (sx, sy) = name_cell(buf, w, h, "calm");
        assert_eq!(
            cell_bg(buf, sx, sy),
            Some(SELECTION_BG),
            "the selected row carries the background bar"
        );
        assert!(
            cell_mod(buf, sx, sy).contains(Modifier::BOLD),
            "the selected row bolds as the palette-independent second cue"
        );
        let (ux, uy) = name_cell(buf, w, h, "crashy");
        assert_eq!(
            cell_bg(buf, ux, uy),
            Some(Color::Reset),
            "an unselected row carries no bar"
        );
        assert!(
            !cell_mod(buf, ux, uy).contains(Modifier::DIM),
            "an unselected row is no longer dimmed"
        );
        assert_eq!(
            cell_fg(buf, ux, uy),
            Some(Color::Reset),
            "the crashed row's name cell is neutral — no whole-row red"
        );
        let (gx, gy) = (0..h)
            .find_map(|y| (0..w).find(|&x| glyph(buf, x, y) == "✕").map(|x| (x, y)))
            .expect("the crash glyph renders");
        assert_eq!(
            cell_fg(buf, gx, gy),
            Some(Color::Red),
            "the alarm is the badge's"
        );

        // Under NO_COLOR the selected row reverses (no palette to fill); the unselected does
        // not — the affordance still reads with no color.
        let plain = render_list_buf(&m, w, h, Palette::Plain);
        let buf = plain.backend().buffer();
        let (sx, sy) = name_cell(buf, w, h, "calm");
        assert!(
            cell_mod(buf, sx, sy).contains(Modifier::REVERSED),
            "the NO_COLOR selected row reverses"
        );
        let (ux, uy) = name_cell(buf, w, h, "crashy");
        assert!(
            !cell_mod(buf, ux, uy).contains(Modifier::REVERSED),
            "an unselected NO_COLOR row does not reverse"
        );
        assert_eq!(
            cell_fg(buf, ux, uy),
            Some(Color::Reset),
            "NO_COLOR has no row hue"
        );

        // Move onto the **crashed** `crashy` row: its red `✕` badge cell keeps its fg on the
        // bar — the alarm stays legible under selection.
        let mut m = model();
        m.apply_intent(UiIntent::SelectDown); // row 1 — `crashy`
        let colored = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = colored.backend().buffer();
        let (gx, gy) = (0..h)
            .find_map(|y| (0..w).find(|&x| glyph(buf, x, y) == "✕").map(|x| (x, y)))
            .expect("the crash glyph renders");
        assert_eq!(
            cell_bg(buf, gx, gy),
            Some(SELECTION_BG),
            "the selected crashed row's badge cell sits on the bar"
        );
        assert_eq!(
            cell_fg(buf, gx, gy),
            Some(Color::Red),
            "the red crash alarm survives the selection bar"
        );
    }

    // ---- the outer frame is gone (no `Borders::ALL` around the whole UI) -----

    /// The box-drawing glyphs an outer `Borders::ALL` frame would draw.
    fn is_box_glyph(s: &str) -> bool {
        matches!(s, "┌" | "┐" | "└" | "┘" | "─" | "│")
    }

    /// The symbol at `(x, y)` in a render buffer (empty string off the grid).
    fn glyph(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> String {
        buf.cell((x, y)).map_or_default(|c| c.symbol().to_owned())
    }

    /// The foreground colour at `(x, y)` in a render buffer (`None` off the grid).
    fn cell_fg(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> Option<Color> {
        buf.cell((x, y)).map(|c| c.fg)
    }

    /// The `(x, y)` of the first painted cell where `needle` begins, scanned top-down in
    /// **screen columns** — a wide glyph left of it (a CJK name, a group icon) shifts a byte index
    /// but not a column one, so a style probe reads the cell it meant to.
    fn find_painted(
        buf: &ratatui::buffer::Buffer,
        w: u16,
        h: u16,
        needle: &str,
    ) -> Option<(u16, u16)> {
        (0..h).find_map(|y| {
            let cells: Vec<String> = (0..w).map(|x| glyph(buf, x, y)).collect();
            (0..cells.len())
                .find(|&x| {
                    let mut got = String::new();
                    for cell in &cells[x..] {
                        got.push_str(cell);
                        if got.len() >= needle.len() {
                            break;
                        }
                    }
                    got.starts_with(needle)
                })
                .map(|x| (x as u16, y))
        })
    }

    /// The background colour at `(x, y)` in a render buffer (`None` off the grid).
    fn cell_bg(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> Option<Color> {
        buf.cell((x, y)).map(|c| c.bg)
    }

    /// Whether any cell on the four terminal edges (row 0, last row, col 0, last col)
    /// holds a box-drawing glyph — i.e. an outer frame survives.
    fn edges_have_box_glyph(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> bool {
        (0..w).any(|x| is_box_glyph(&glyph(buf, x, 0)) || is_box_glyph(&glyph(buf, x, h - 1)))
            || (0..h)
                .any(|y| is_box_glyph(&glyph(buf, 0, y)) || is_box_glyph(&glyph(buf, w - 1, y)))
    }

    /// A one-service list model for the render tests (selection on row 0).
    fn one_service_model() -> DashboardModel {
        use crate::model::{CardModel, DashboardModel};
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        )
    }

    /// A three-service list model for the first-open filter render tests.
    fn multi_service_model() -> DashboardModel {
        use crate::model::{CardModel, DashboardModel};
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("alpha", "manual", false),
                CardModel::seed("bravo", "interval·1h", false),
                CardModel::seed("charlie", "daily·09:00", false),
            ],
        )
    }

    /// The entire render buffer flattened to a string, for substring scans.
    fn whole_buf(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| glyph(buf, x, y))
            .collect()
    }

    #[test]
    fn force_confirm_modal_states_the_blast_radius_and_the_leak_warning() {
        // Do not oversell it: the force-stop confirm modal must state BOTH
        // the blast-radius count AND, before `y`, what force does and does not do — it kills
        // the running work (the agent + its children die, so no orphaned side effect) but
        // abandons the wedged *thread*, which the service only reclaims once that thread
        // finishes on its own. A `y force`
        // key that over- or under-sells either half misleads the operator at the worst
        // moment. Asserted on the real render, so a future edit that drops
        // either honesty half fails.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (width, height) = (78u16, 24u16);
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("noodles_dev", "kanban", false)],
        );
        m.request_confirm(ConfirmVerb::Force, vec!["noodles_dev".into()]);
        assert!(m.is_confirming());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen = whole_buf(buf, width, height);
        // (1) the named target (the blast-radius count is the verb table's).
        assert!(
            screen.contains("noodles_dev"),
            "the modal names the stuck service: {screen}"
        );
        // (2) the target line carries its status diamond, from the same `card_mark` resolver
        // the tree/list use — so the modal reads identically to the tree (◆ for a running
        // clean service). Asserted same-row.
        let mark = card_mark(&m.cards[0]).glyph();
        let target_row = (0..height)
            .map(|y| row_text(buf, y, width))
            .find(|line| line.contains("noodles_dev"))
            .expect("the target name renders on some row");
        assert!(
            target_row.contains(mark),
            "the target line carries its status diamond {mark}: {target_row:?}"
        );
        // (2a) the work-killed half — force SIGKILLs the running child, no orphaned agent.
        // Anchored on the capital lead so a lowercase regression fails the render test.
        assert!(
            screen.contains("Force kills the running work") && screen.contains("abandons"),
            "the modal states the running work is killed: {screen}"
        );
        // (2b) the thread-abandon/reclaim honesty half — the wedged thread is still leaked,
        // and the service stays poisoned until it finishes on its own.
        assert!(
            screen.contains("The service reclaims once the abandoned thread finishes"),
            "the modal warns the thread is abandoned and names what lifts it: {screen}"
        );
        // (3) the confirm legend renders its keys the way the footers do: the `y` glyph
        // whitens *structurally*, with no `[ ]` around it, and under NO_COLOR it degrades to
        // the footers' BOLD marker. Neither the target nor the force copy carries a `y`, so
        // the sole `y` cell is the accept key.
        assert!(
            screen.contains("y force") && screen.contains("n cancel"),
            "the modal carries the y/n legend: {screen}"
        );
        for palette in [Palette::Ansi, Palette::Plain] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, palette, stock()))
                .unwrap();
            let buf = terminal.backend().buffer();
            let cells: Vec<(u16, u16)> = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .collect();
            assert!(
                cells
                    .iter()
                    .all(|&(x, y)| !matches!(glyph(buf, x, y).as_str(), "[" | "]")),
                "{palette:?}: a bracket renders in the confirm modal"
            );
            let keys: Vec<_> = cells
                .into_iter()
                .filter(|&(x, y)| glyph(buf, x, y) == "y")
                .collect();
            let [(x, y)] = keys[..] else {
                panic!("{palette:?}: the accept key is not the one `y` on screen: {keys:?}")
            };
            let cell = buf.cell((x, y)).unwrap();
            if palette.on() {
                assert_eq!(cell.fg, Color::White, "the accept key whitens under colour");
            } else {
                assert!(
                    cell.modifier.contains(Modifier::BOLD),
                    "the key is BOLD off colour"
                );
            }
        }
    }

    #[test]
    fn a_rebound_confirm_key_shows_in_the_modal() {
        // Modal surface: the confirm modal's accept/cancel glyphs come from the same
        // `confirm` scope `translate_confirm_key` dispatches on (the keymap dispatch tests
        // prove that half), so a rebind is advertised, not just obeyed. Driven through the real
        // render, and asserted for both verbs — force (`y force`) and run (`y run`).
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let keymap = Keymap::rebound(&[
            (Scope::Confirm, "accept", &["a"]),
            (Scope::Confirm, "cancel", &["v"]),
        ]);
        let (w, h) = (78u16, 24u16);
        let modal = |verb: ConfirmVerb| {
            let mut m = DashboardModel::seed(
                "afkd.conf",
                Instant::now(),
                vec![CardModel::seed("noodles_dev", "kanban", false)],
            );
            m.request_confirm(verb, vec!["noodles_dev".into()]);
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, Keys::from(&keymap)))
                .unwrap();
            whole_buf(terminal.backend().buffer(), w, h)
        };
        let force = modal(ConfirmVerb::Force);
        assert!(
            force.contains("a force") && force.contains("v cancel"),
            "the force modal advertises the bound keys: {force}"
        );
        assert!(
            !force.contains("y force") && !force.contains("n cancel"),
            "no stale glyph survives: {force}"
        );
        let run = modal(ConfirmVerb::Run { skipped: 0 });
        assert!(
            run.contains("a run") && run.contains("v cancel"),
            "the run modal advertises the bound keys: {run}"
        );
        // Modal half: under a total rebind neither hint set keeps a default glyph.
        let total = total_rebind();
        let keys = Keys::from(&total);
        assert_no_literal_key_survives(&confirm_hints(keys, "force"));
        assert_no_literal_key_survives(&confirm_hints(keys, "run"));
    }

    #[test]
    fn fanout_confirm_modals_state_verb_count_and_skipped() {
        // The four operator fan-out gates (`t`/`s`/`x`/`r` over >1 member) render through one
        // shared body, so they are asserted at parity over a *single* adversarial fixture —
        // a long snake_case name, a wide-CJK one, a name carrying combining marks, and one
        // absent from `model.cards` (the bare-name fallback) — rather than four hand-written
        // expected strings. Each verb must state its own word + the authoritative count, list
        // every target, and carry the `N skipped` line.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 24u16);
        let targets: Vec<String> = vec![
            "groom_backlog_and_reconcile_kanban".into(),
            "監視サービス".into(),
            "café_wörker".into(),
            "reindex".into(), // absent from model.cards: the bare-name fallback
        ];
        let seeded: Vec<CardModel> = targets[..3]
            .iter()
            .map(|n| CardModel::seed(n, "kanban", false))
            .collect();
        for (verb, title) in [
            (ConfirmVerb::Run { skipped: 2 }, "Run 4 services?"),
            (ConfirmVerb::Start { skipped: 2 }, "Start 4 services?"),
            (ConfirmVerb::Stop { skipped: 2 }, "Stop 4 services?"),
            (ConfirmVerb::Restart { skipped: 2 }, "Restart 4 services?"),
        ] {
            let mut m = DashboardModel::seed("afkd.conf", Instant::now(), seeded.clone());
            m.request_confirm(verb.clone(), targets.clone());
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
                .unwrap();
            let buf = terminal.backend().buffer();
            let screen = whole_buf(buf, w, h);
            assert!(
                screen.contains(title),
                "{verb:?}: the title names the verb and the authoritative count: {screen}"
            );
            // A double-width glyph occupies two cells, so a buffer dump reads a placeholder
            // space after it: match each name in its painted form, not the source string.
            let rows: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
            for name in &targets {
                let painted = as_painted(name);
                assert!(
                    rows.iter().any(|line| line.contains(&painted)),
                    "{verb:?}: the modal lists {name}: {screen}"
                );
            }
            assert!(
                screen.contains("2 skipped"),
                "{verb:?}: the modal shows the bare skipped line: {screen}"
            );
            // A seeded target carries its status diamond (the same `card_mark` resolver as the
            // tree); the unseeded `reindex` falls back to the bare name.
            let cjk_row = rows
                .iter()
                .find(|line| line.contains(&as_painted("監視サービス")))
                .expect("the wide-CJK target renders on some row");
            assert!(
                cjk_row.contains(card_mark(&m.cards[1]).glyph()),
                "{verb:?}: a seeded target carries its diamond: {cjk_row:?}"
            );
            let reindex_row = rows
                .iter()
                .find(|line| line.contains("reindex"))
                .expect("the unseeded target renders on some row");
            assert!(
                ![Mark::Parked, Mark::Executing, Mark::Stopped]
                    .map(Mark::glyph)
                    .iter()
                    .any(|d| reindex_row.contains(d)),
                "{verb:?}: a target absent from model.cards renders bare, no status glyph: {reindex_row:?}"
            );
        }
    }

    // ---- dialog surfaces: one gutter, one indent, one casing, one accept label ----

    /// A rendered popup read back off the buffer: the title on its top border, the number of
    /// blank interior rows against each border, and the content rows between them (each the
    /// interior slice, so a leading-space count *is* the rendered indent). One fixture-driven
    /// reader shared by every dialog assertion below — no test hand-writes an expected screen.
    struct PopupProbe {
        title: String,
        top_gutter: usize,
        bottom_gutter: usize,
        body: Vec<String>,
    }

    impl PopupProbe {
        /// The first content row, trailing padding trimmed.
        fn first_body(&self) -> &str {
            self.body.first().map_or("", String::as_str).trim_end()
        }

        /// The leading-space count of the one content row containing `needle` — the row's
        /// rendered indent, gutter included.
        fn indent_of(&self, needle: &str) -> usize {
            let row = self
                .body
                .iter()
                .find(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("no dialog row carries {needle:?}: {:#?}", self.body));
            row.len() - row.trim_start().len()
        }
    }

    /// Locates the single popup in `buf` and reads its frame back. `render_overlays` is a strict
    /// if/else-if chain — at most one popup is ever drawn — so this asserts that (exactly one
    /// `┌` row) rather than assuming it, and asserts both borders landed inside the buffer so a
    /// popup clamped by too small a fixture fails loudly instead of reporting a bogus gutter.
    fn popup_probe(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> PopupProbe {
        let rows: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
        let with = |g: char| -> Vec<usize> {
            rows.iter()
                .enumerate()
                .filter(|(_, r)| r.contains(g))
                .map(|(y, _)| y)
                .collect()
        };
        let (tops, bottoms) = (with('┌'), with('└'));
        assert_eq!(tops.len(), 1, "exactly one popup top border: {rows:#?}");
        assert_eq!(
            bottoms.len(),
            1,
            "exactly one popup bottom border: {rows:#?}"
        );
        let (top, bottom) = (tops[0], bottoms[0]);
        let border: Vec<char> = rows[top].chars().collect();
        let left = border.iter().position(|&c| c == '┌').unwrap();
        let right = border
            .iter()
            .position(|&c| c == '┐')
            .expect("the popup's top-right corner is inside the buffer");
        // The interior of a row: the cells between the two side borders, gutter included.
        let interior = |y: usize| -> String {
            rows[y]
                .chars()
                .skip(left + 1)
                .take(right - left - 1)
                .collect()
        };
        let inner: Vec<String> = (top + 1..bottom).map(interior).collect();
        let blank = |s: &String| s.chars().all(char::is_whitespace);
        let top_gutter = inner.iter().take_while(|r| blank(r)).count();
        let bottom_gutter = inner.iter().rev().take_while(|r| blank(r)).count();
        PopupProbe {
            title: border[left + 1..right]
                .iter()
                .collect::<String>()
                .trim_matches(|c: char| c == '─' || c == ' ')
                .to_owned(),
            top_gutter,
            bottom_gutter,
            body: inner[top_gutter..inner.len() - bottom_gutter].to_vec(),
        }
    }

    /// The adversarial fan-out fixture the dialog sweep renders against: a long `snake_case`
    /// name, a wide-CJK one, a name carrying combining marks, and one absent from
    /// `model.cards` (the bare-name fallback) — so a double-width glyph can never fake a blank
    /// cell in a gutter count.
    fn dialog_targets() -> Vec<String> {
        vec![
            "groom_backlog_and_reconcile_kanban".into(),
            "監視サービス".into(),
            "café_wörker".into(),
            "reindex".into(),
        ]
    }

    /// Every dialog surface, probed off the real `render_overlays`: `(what, probe)` for the
    /// disconnected notice, the `?` help overlay, the force-stop confirm, and each of the four
    /// fan-out verbs. The info-view section panels are **not** here by design — they are
    /// persistent data panels, not `render_popup` overlays, and carry no gutter on purpose
    /// (`docs/tui-style.md` §8).
    fn dialog_probes(w: u16, h: u16) -> Vec<(&'static str, PopupProbe)> {
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let targets = dialog_targets();
        let seeded: Vec<CardModel> = targets[..3]
            .iter()
            .map(|n| CardModel::seed(n, "kanban", false))
            .collect();
        let probe = |m: &DashboardModel| {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, m, Palette::Plain, stock()))
                .unwrap();
            popup_probe(terminal.backend().buffer(), w, h)
        };
        let base = || DashboardModel::seed("afkd.conf", Instant::now(), seeded.clone());
        let mut out = Vec::new();

        let mut disconnected = base();
        disconnected.mark_disconnected();
        out.push(("disconnected", probe(&disconnected)));

        let mut help = base();
        help.toggle_help();
        out.push(("help", probe(&help)));

        let mut force = base();
        force.request_confirm(ConfirmVerb::Force, targets.clone());
        out.push(("force", probe(&force)));

        for (what, verb) in [
            ("run", ConfirmVerb::Run { skipped: 2 }),
            ("start", ConfirmVerb::Start { skipped: 2 }),
            ("stop", ConfirmVerb::Stop { skipped: 2 }),
            ("restart", ConfirmVerb::Restart { skipped: 2 }),
        ] {
            let mut m = base();
            m.request_confirm(verb, targets.clone());
            out.push((what, probe(&m)));
        }
        out
    }

    #[test]
    fn every_popup_owns_exactly_one_gutter_row() {
        // The gutter belongs to `render_popup`'s `Padding` alone: every dialog shows exactly
        // one blank row inside each border, and its first content row is its own first datum —
        // so a call site that re-seeds its body with a `Line::from("")` (the reported fan-out
        // bug) or pads its tail fails here. The fixture is tall enough for the help overlay
        // (~21 hint rows + `render_popup`'s 4 chrome rows) with headroom, so `centered_rect`
        // never clamps a border out of the buffer.
        let (w, h) = (100u16, 44u16);
        let first_datum = |what: &str| -> String {
            match what {
                "disconnected" => DISCONNECTED_LINE.to_owned(),
                // The force modal opens on its blast-radius heading, the fan-outs on their
                // first target (painted: a wide glyph claims two cells).
                "force" => "Force-stop 4 stuck services?".to_owned(),
                _ => as_painted(&dialog_targets()[0]),
            }
        };
        for (what, probe) in dialog_probes(w, h) {
            assert_eq!(
                (probe.top_gutter, probe.bottom_gutter),
                (1, 1),
                "the {what} dialog must show exactly one blank row inside each border, not \
                 {:?}; the gutter is `render_popup`'s `Padding`, never a call site's blank \
                 line: {:#?}",
                (probe.top_gutter, probe.bottom_gutter),
                probe.body
            );
            if what == "help" {
                // The help overlay's rows are keymap-derived; the first is a real hint row,
                // which is all this assertion needs (its wording is `help.rs`'s contract).
                assert!(
                    !probe.first_body().trim().is_empty(),
                    "the help overlay's first content row carries a hint: {:#?}",
                    probe.body
                );
            } else {
                assert!(
                    probe.first_body().contains(&first_datum(what)),
                    "the {what} dialog's first content row is its own first datum, not a \
                     blank: {:?}",
                    probe.first_body()
                );
            }
        }
    }

    #[test]
    fn dialog_list_items_share_one_indent() {
        // A listed item's indent comes from `DIALOG_ITEM_INDENT` alone. Over a fan-out
        // past `NAME_CAP`, every target row and the `… and N more` tail start at the *same*
        // column — the tail hand-matches no literal — and both sit one indent right
        // of the flush `N skipped` note and the hint legend. A long group cannot list every
        // name in a centered popup, so the cap is in the content, not left to `Paragraph`
        // clipping: the first ten names render, the rest fold into the tail, and the title's
        // count stays authoritative over the whole eligible set.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 30u16);
        let names: Vec<String> = (0..12).map(|i| format!("svc_{i:02}")).collect();
        let cards: Vec<CardModel> = names
            .iter()
            .map(|n| CardModel::seed(n, "kanban", false))
            .collect();
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), cards);
        m.request_confirm(ConfirmVerb::Run { skipped: 3 }, names.clone());
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let screen = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            screen.contains("Run 12 services?"),
            "the title's count: {screen}"
        );
        assert!(
            !screen.contains("svc_10") && !screen.contains("svc_11"),
            "names past the cap are not listed: {screen}"
        );
        let probe = popup_probe(terminal.backend().buffer(), w, h);
        let first = probe.indent_of("svc_00");
        for name in names.iter().take(10) {
            assert_eq!(
                probe.indent_of(name),
                first,
                "every listed target shares one indent: {:#?}",
                probe.body
            );
        }
        assert_eq!(
            probe.indent_of("… and 2 more"),
            first,
            "the capped tail is a listed item, indented by the same helper: {:#?}",
            probe.body
        );
        let flush = probe.indent_of("3 skipped");
        assert_eq!(
            first - flush,
            DIALOG_ITEM_INDENT.len(),
            "a listed item sits exactly one `DIALOG_ITEM_INDENT` right of a flush note: {:#?}",
            probe.body
        );
        assert_eq!(
            probe.indent_of("cancel"),
            flush,
            "the hint legend is flush at the gutter, not indented: {:#?}",
            probe.body
        );
    }

    #[test]
    fn dialog_titles_are_sentence_case() {
        // One casing rule for every popup title, guarded by the sibling of the
        // Title-case label guard — and the force modal's title takes the hyphen (`Force-stop`,
        // the compound verb spelled as one word), as its body does in the verb table.
        let (w, h) = (100u16, 44u16);
        let probes = dialog_probes(w, h);
        let titles: Vec<&str> = probes.iter().map(|(_, p)| p.title.as_str()).collect();
        legend::assert_sentence_case_titles(&titles);
        let force_title = &probes
            .iter()
            .find(|(what, _)| *what == "force")
            .expect("the force dialog is probed")
            .1
            .title;
        assert_eq!(
            force_title, "Force-stop",
            "the force title takes the hyphen"
        );
    }

    #[test]
    fn confirm_accept_labels_are_the_bare_verb() {
        // One accept-label pattern across all five confirms — the bare verb, never
        // `<verb> all`. The scope is already stated by the title one row up and enumerated by
        // the list below. Derived from each modal's own title rather than five literals, so
        // the title and its hint agree by construction.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 44u16);
        let targets = dialog_targets();
        let seeded: Vec<CardModel> = targets[..3]
            .iter()
            .map(|n| CardModel::seed(n, "kanban", false))
            .collect();
        for verb in [
            ConfirmVerb::Force,
            ConfirmVerb::Run { skipped: 2 },
            ConfirmVerb::Start { skipped: 2 },
            ConfirmVerb::Stop { skipped: 2 },
            ConfirmVerb::Restart { skipped: 2 },
        ] {
            let mut m = DashboardModel::seed("afkd.conf", Instant::now(), seeded.clone());
            m.request_confirm(verb.clone(), targets.clone());
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
                .unwrap();
            let buf = terminal.backend().buffer();
            let screen = whole_buf(buf, w, h);
            // The title's first word *is* the verb (`Force-stop` compounds it; the fan-outs
            // spell it alone), so the hint label follows from the title, not from a literal.
            let title = popup_probe(buf, w, h).title;
            let expected = title
                .split_whitespace()
                .next()
                .and_then(|word| word.split('-').next())
                .expect("a dialog title names its verb")
                .to_lowercase();
            assert!(
                screen.contains(&format!("y {expected}")) && screen.contains("n cancel"),
                "{verb:?}: the legend reads the bare verb `y {expected}` + `n cancel`: {screen}"
            );
            assert!(
                !screen.contains(" all"),
                "{verb:?}: an accept label never carries a scope word: {screen}"
            );
        }
    }

    // ---- the backdrop recedes while a popup is up ---------------------------------

    /// The adversarial board the backdrop-recede tests dim: an **expanded** group carrying
    /// the wide-CJK `監視サービス`, the long `groom_backlog_and_reconcile_kanban` and the
    /// combining-mark `café_wörker`, plus a plain top-level `reindex` — over a **mix** of
    /// badges, so the backdrop holds real status hues, cells that are **already** `DIM` and a
    /// [`SELECTION_BG`] selection bar.
    /// The already-dim cells are what make the `|= DIM` union assertion non-trivial, and the
    /// bar is the one cell class where flattening the fg to `DarkGray` would have been wrong.
    fn recede_fixture() -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, group: &str, badge: Badge| {
            let mut c = CardModel::seed(name, "kanban", false);
            c.group = group.to_owned();
            c.badge = badge;
            c
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("watch.監視サービス", "watch", Badge::Busy),
                card(
                    "watch.groom_backlog_and_reconcile_kanban",
                    "watch",
                    Badge::Stopped,
                ),
                card("watch.café_wörker", "watch", Badge::Crashed),
                card("reindex", "", Badge::Idle),
            ],
        );
        // Groups collapse by default (ADR-0066), so expand: the point of the fixture is a
        // painted tree behind the popup, not one header row.
        m.apply_intent(UiIntent::GroupExpandAll);
        // Park the cursor on a member row so the selection bar is somewhere the popup does
        // not cover.
        m.select_index(1);
        m
    }

    /// The popup's rect in a buffer that also holds a **painted** backdrop. `┌` fixes the
    /// top-left (nothing else on the board paints one — the group tree draws `├ └ │ ─` only);
    /// the first `┐` to its right on that row fixes the right edge; the first `└` in that
    /// same column on a later row fixes the bottom, since every row strictly between carries
    /// the popup's own `│`, so the first hit is necessarily its corner.
    ///
    /// Deliberately **not** a refactor of [`popup_probe`]: that one runs over an empty
    /// backdrop and asserts `└` is globally unique, which is false over a painted list (a
    /// group's last member draws `└─`). Sharing would mean weakening a real guard for a card
    /// that is not about it.
    fn popup_rect(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> Rect {
        let corners: Vec<(u16, u16)> = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .filter(|&(x, y)| glyph(buf, x, y) == "┌")
            .collect();
        assert_eq!(
            corners.len(),
            1,
            "exactly one popup top-left corner: {corners:?}"
        );
        let (left, top) = corners[0];
        let right = (left + 1..w)
            .find(|&x| glyph(buf, x, top) == "┐")
            .expect("the popup's top-right corner is inside the buffer");
        let bottom = (top + 1..h)
            .find(|&y| glyph(buf, left, y) == "└")
            .expect("the popup's bottom-left corner is inside the buffer");
        Rect::new(left, top, right - left + 1, bottom - top + 1)
    }

    #[test]
    fn a_popup_recedes_the_backdrop_and_stays_bright_itself() {
        use ratatui::backend::TestBackend;
        // Tall enough for the tallest overlay (the help legend, 21 content rows + 4 chrome)
        // to center, wide enough for the long name to render unclipped.
        let (w, h) = (100u16, 30u16);

        // The three popups, each opened the way the app opens it. `color` is swept too, so the
        // "the dim is not gated on colour" decision is asserted rather than only documented.
        let cases: Vec<(&str, DashboardModel)> = {
            let mut disconnected = recede_fixture();
            disconnected.mark_disconnected();
            let mut force = recede_fixture();
            force.request_confirm(
                ConfirmVerb::Force,
                vec!["watch.監視サービス".into(), "watch.café_wörker".into()],
            );
            let mut help = recede_fixture();
            help.apply_intent(UiIntent::HelpToggle);
            vec![
                ("disconnected", disconnected),
                ("force", force),
                ("help", help),
            ]
        };

        for (what, m) in &cases {
            for palette in [Palette::Ansi, Palette::Plain] {
                let case = format!("{what}/palette={palette:?}");

                // One `list_view` value, rendered twice: draw A is the base alone, draw B is
                // the same base with the overlay over it. Identical inputs, so every
                // difference outside the popup is the recede and nothing else.
                let view = list_view(m, m.started, stock());
                // The **frame** buffer, not the backend's: the backend only ever receives the
                // render diff, which elides a wide glyph's continuation cell (the right half
                // of every `監視` cell). The recede either reached those cells or it did not,
                // and the frame buffer is where that is visible.
                let draw = |base: bool, overlay: bool| {
                    let mut state = TableState::default();
                    state.select(view.selected);
                    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
                    t.draw(|frame| {
                        if base {
                            render_list(frame, &view, &mut state, m.run_state, palette);
                        }
                        if overlay {
                            render_overlays(frame, m, palette, stock());
                        }
                    })
                    .unwrap()
                    .buffer
                    .clone()
                };
                let (abuf, bbuf) = (draw(true, false), draw(true, true));
                // Draw C is the popup alone on an empty backdrop — the parity reference for
                // the bare-frame check below.
                let cbuf = draw(false, true);
                let (abuf, bbuf, cbuf) = (&abuf, &bbuf, &cbuf);

                let rect = popup_rect(bbuf, w, h);
                assert_eq!(
                    rect,
                    popup_rect(cbuf, w, h),
                    "{case}: the popup centers identically with and without a backdrop"
                );
                let inside = |x: u16, y: u16| {
                    (rect.x..rect.right()).contains(&x) && (rect.y..rect.bottom()).contains(&y)
                };

                // Fixture health, read off the *undimmed* draw: the board behind the popup
                // really is loud, already-dim in places, hued, and carrying a selection bar.
                // Without these the differential below could pass over a blank screen.
                let (mut loud, mut already_dim, mut hued, mut on_bar) = (0, 0, 0, 0);
                for y in 0..h {
                    for x in (0..w).filter(|&x| !inside(x, y)) {
                        let cell = abuf.cell((x, y)).expect("an in-grid cell");
                        let dim = cell.modifier.contains(Modifier::DIM);
                        if !cell.symbol().trim().is_empty() && !dim {
                            loud += 1;
                        }
                        already_dim += usize::from(dim);
                        hued += usize::from(cell.fg != Color::Reset);
                        on_bar += usize::from(cell.bg == SELECTION_BG);
                    }
                }
                assert!(
                    loud > 0,
                    "{case}: the backdrop has full-weight content to recede"
                );
                assert!(
                    already_dim > 0,
                    "{case}: the backdrop already carries DIM cells, so the union is exercised"
                );
                if palette.on() {
                    assert!(hued > 0, "{case}: the backdrop carries status hues");
                    assert!(on_bar > 0, "{case}: the selection bar is behind the popup");
                }

                for y in 0..h {
                    for x in 0..w {
                        let at = format!("{case}: cell ({x},{y})");
                        let (ac, bc) = (
                            abuf.cell((x, y)).expect("an in-grid cell"),
                            bbuf.cell((x, y)).expect("an in-grid cell"),
                        );
                        if inside(x, y) {
                            // The popup renders exactly as it does on a bare frame —
                            // asserted against the real render, not a hand-written string.
                            let cc = cbuf.cell((x, y)).expect("an in-grid cell");
                            assert_eq!(
                                (bc.symbol(), bc.fg, bc.bg, bc.modifier),
                                (cc.symbol(), cc.fg, cc.bg, cc.modifier),
                                "{at} is inside the popup and must render as it does bare",
                            );
                            // The inside half, read literally: no popup body span sets
                            // `DIM`. A future popup that legitimately wants a dim span
                            // relaxes *this* line; the parity assertion above is the durable
                            // half.
                            assert!(
                                !bc.modifier.contains(Modifier::DIM),
                                "{at} is inside the popup and must not carry the recede",
                            );
                        } else {
                            // The outside half: the recede is `DIM` unioned in, and
                            // *nothing else moved*. A `DarkGray` flatten fails on `fg`; a
                            // `Clear`-before-`set_style` ordering bug fails on `symbol`.
                            assert_eq!(bc.symbol(), ac.symbol(), "{at}: symbol moved");
                            assert_eq!(bc.fg, ac.fg, "{at}: fg moved");
                            assert_eq!(bc.bg, ac.bg, "{at}: bg moved");
                            assert_eq!(
                                bc.modifier,
                                ac.modifier | Modifier::DIM,
                                "{at}: the backdrop recede is DIM unioned in, nothing more",
                            );
                        }
                    }
                }
            }
        }
    }

    // ---- the 24-bit arm paints every role -----------------------------------------

    /// The adversarial board the depth tests paint: an **expanded** group carrying the
    /// wide-CJK `監視サービス` (`▶ Busy` — the accent, on a plugin's `@afkd/linear.issue`
    /// trigger), the long `groom_backlog_and_reconcile_kanban` (`□ Stopped` — the faint
    /// recede), the combining-mark `café_wörker` (`✕ Crashed` — the alarm), a mid-transition
    /// `◌ Starting` sibling (the caution) and a `▷ Queued` one (the pre-run step, which is the
    /// accent's own hue at `ansi` and its own triple at 24-bit), over a plain top-level `● Idle`
    /// service. Between them every hue role but `Inherit` reaches a cell: the header's running
    /// dot is the `Ok` green, the footer's live keys are the bright, and the cursor puts the
    /// selection bar on a member row.
    ///
    /// Deliberately **not** [`recede_fixture`]: the popup tests' `popup_rect` geometry and
    /// row arithmetic are keyed to that board, and this one adds a row.
    fn depth_fixture() -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, group: &str, badge: Badge| {
            let mut c = CardModel::seed(name, "kanban", false);
            c.group = group.to_owned();
            c.badge = badge;
            c
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("watch.監視サービス", "watch", Badge::Busy),
                card(
                    "watch.groom_backlog_and_reconcile_kanban",
                    "watch",
                    Badge::Stopped,
                ),
                card("watch.café_wörker", "watch", Badge::Crashed),
                card("watch.arming_probe", "watch", Badge::Starting),
                card("watch.待機_worker", "watch", Badge::Queued),
                card("reindex", "", Badge::Idle),
            ],
        );
        // A plugin's trigger label, as the wire sends it: the night look's two-tone trigger.
        if let Some(busy) = m.cards.iter_mut().find(|c| c.name == "watch.監視サービス") {
            busy.trigger_label = "@afkd/linear.issue".to_owned();
        }
        m.apply_intent(UiIntent::GroupExpandAll);
        // Named, not positional: the selection bar has to land on a **member** row for the
        // `Selection` role to be painted at all, and this board is re-sorted by its rows.
        m.select_index(row_index_of(&m, "監視サービス"));
        m
    }

    /// The visible-row index of the first row whose service cell contains `needle` — how the
    /// cursor is parked on a *named* row rather than on a positional guess.
    fn row_index_of(m: &DashboardModel, needle: &str) -> usize {
        list_view(m, m.started, stock())
            .rows
            .iter()
            .position(|r| r.service.contains(needle))
            .unwrap_or_else(|| panic!("a row for {needle} renders"))
    }

    /// Every distinct `Color::Rgb` a buffer paints, on either axis. The role sweep reads the
    /// union of these across the surfaces.
    fn rgb_hues(buf: &ratatui::buffer::Buffer) -> std::collections::BTreeSet<(u8, u8, u8)> {
        let mut seen = std::collections::BTreeSet::new();
        for cell in buf.content() {
            for c in [cell.fg, cell.bg] {
                if let Color::Rgb(r, g, b) = c {
                    seen.insert((r, g, b));
                }
            }
        }
        seen
    }

    /// Every surface the shell draws, at `palette`, through the production draw tail: the
    /// list with its footer, the help overlay, the confirm modal, the host-load strip on round
    /// chips, the `Queues` section, the info page and both run-view panes, each the finished
    /// frame. `now` stamps the run view's header, so two calls paint the same ages.
    fn every_surface(palette: Palette, now: Instant) -> Vec<ratatui::buffer::Buffer> {
        use ratatui::backend::TestBackend;
        // Wide and tall enough for the long name to render unclipped and for the tallest
        // overlay (the help legend) to centre.
        let (width, height) = (110u16, 32u16);
        let mut frames = Vec::new();

        // --- list + footer, help overlay, confirm modal, queues --------------------------
        let list_cases: Vec<DashboardModel> = {
            let plain = depth_fixture();
            let mut help = depth_fixture();
            help.apply_intent(UiIntent::HelpToggle);
            let mut confirm = depth_fixture();
            confirm.request_confirm(
                ConfirmVerb::Force,
                vec!["watch.監視サービス".into(), "watch.café_wörker".into()],
            );
            // The host-load strip on its chips, which `depth_fixture` draws no reading for.
            let mut strip = depth_fixture();
            seed_load_history(&mut strip);
            strip.set_list_content_width(usize::from(width));
            strip.set_round_caps(true);
            // The `Queues` section, which `depth_fixture` sets no lane on at all.
            vec![plain, help, confirm, strip, stamped_queue_board(width)]
        };
        for m in &list_cases {
            let m = &stamped_depth(m, palette);
            let view = list_view(m, m.started, stock());
            let mut state = TableState::default();
            state.select(view.selected);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let frame = terminal
                .draw(|frame| {
                    render_list(frame, &view, &mut state, m.run_state, palette);
                    finish_frame(frame, m, palette, stock());
                })
                .unwrap();
            frames.push(frame.buffer.clone());
        }

        // --- info page ------------------------------------------------------------------
        {
            let mut m = depth_fixture();
            m.select_index(row_index_of(&m, "監視サービス"));
            m.apply_intent(UiIntent::InfoToggle);
            let view = info_view(&m, m.started + Duration::from_secs(8), stock())
                .expect("the info view is open");
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let frame = terminal
                .draw(|frame| {
                    render_info(frame, &view, palette);
                    finish_frame(frame, &m, palette, stock());
                })
                .unwrap();
            frames.push(frame.buffer.clone());
        }

        // --- the run view: the tree pane and the log pane, each under its own header ------
        for focus in [Pane::Tree, Pane::Log] {
            let mut m = split_fixture(focus);
            let footer = run_footer_of(&m);
            let geom = split_geom(&m, width, height);
            m.set_tree_viewport(geom.tree_body_h);
            m.set_log_viewport(geom.log_body_h);
            m.set_log_content_width(geom.log_content_w);
            let tree = treeview::tree_view(&m, geom.tree_body_h, tree_stamp(), geom.tree_content_w)
                .expect("a tree view");
            let log = log_view(&m, geom.log_body_h, geom.log_content_w).expect("a log view");
            let card = m.tree_card().expect("the run service");
            let header = layout::service_row(&m, card, "", layout::NameStyle::Qualified, now);
            let cols: Vec<Column> = visible_columns(width).collect();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let frame = terminal
                .draw(|frame| {
                    render_split(frame, &header, &cols, &tree, &log, &footer, focus, palette);
                    finish_frame(frame, &m, palette, stock());
                })
                .unwrap();
            frames.push(frame.buffer.clone());
        }
        frames
    }

    #[test]
    fn every_24_bit_role_reaches_a_cell() {
        // Between them the surfaces paint every role each 24-bit arm spells, so no role is a
        // spelling nothing paints. The arms no longer differ only in hue: the night look moves
        // weights and draws rules the 16-colour render does not, which
        // `the_night_cues_stay_off_the_16_colour_and_plain_boards` holds apart.
        for palette in [Palette::Night, Palette::Day] {
            let seen: std::collections::BTreeSet<(u8, u8, u8)> =
                every_surface(palette, Instant::now())
                    .iter()
                    .flat_map(rgb_hues)
                    .collect();
            // Every hue role but `Inherit` (the terminal's own fg, which the ground then paints
            // as text), and every 24-bit-only role.
            let hues = [
                Hue::Accent,
                Hue::PreRun,
                Hue::Caution,
                Hue::Alarm,
                Hue::Ok,
                Hue::Secondary,
                Hue::Faint,
                Hue::Bright,
                Hue::Selection,
            ]
            .map(|role| (format!("{role:?}"), palette.hue(role)));
            let tones = [
                Tone::Text,
                Tone::Muted,
                Tone::Rule,
                Tone::Plugin,
                Tone::Mark,
                Tone::Free,
                Tone::Chip,
            ]
            .map(|role| (format!("Tone::{role:?}"), palette.tone_hue(role)));
            for (role, colour) in hues.into_iter().chain(tones) {
                let Some(Color::Rgb(r, g, b)) = colour else {
                    panic!("{role} has a 24-bit spelling at {palette:?}");
                };
                assert!(
                    seen.contains(&(r, g, b)),
                    "{role} (#{r:02x}{g:02x}{b:02x}) is painted by no surface at {palette:?}; \
                     painted: {seen:?}"
                );
            }
            // And `Inherit` really is the untinted `Reset` in the RGB arm, not a triple.
            assert_eq!(
                palette.hue(Hue::Inherit),
                Some(Color::Reset),
                "{palette:?} inherits"
            );
        }
    }

    /// The day board is the night board in other triples: over every surface, each cell keeps
    /// its symbol and modifiers, and its fg and bg are the same role's day spelling. The one
    /// exception is the bold rule, a bold cell in the night text tone, which wears day
    /// `Bright`; at least one cell takes it.
    #[test]
    fn the_day_board_wears_the_night_roles_in_its_own_triples() {
        let hues = [
            Hue::Accent,
            Hue::PreRun,
            Hue::Caution,
            Hue::Alarm,
            Hue::Ok,
            Hue::Secondary,
            Hue::Faint,
            Hue::Bright,
            Hue::Selection,
            Hue::Inherit,
        ]
        .map(|role| (Palette::Night.hue(role), Palette::Day.hue(role)));
        let tones = [
            Tone::Text,
            Tone::Muted,
            Tone::Rule,
            Tone::Plugin,
            Tone::Mark,
            Tone::Free,
            Tone::Chip,
        ]
        .map(|role| (Palette::Night.tone_hue(role), Palette::Day.tone_hue(role)));
        let pairs: Vec<(Color, Color)> = hues
            .into_iter()
            .chain(tones)
            .map(|(night, day)| (night.unwrap(), day.unwrap()))
            .collect();
        let day_of = |night: Color| {
            let (_, day) = pairs
                .iter()
                .find(|(n, _)| *n == night)
                .unwrap_or_else(|| panic!("{night:?} is a night colour no role spells"));
            *day
        };
        let night_text = Palette::Night.tone_hue(Tone::Text).unwrap();
        let day_bright = Palette::Day.hue(Hue::Bright).unwrap();
        let now = Instant::now();
        let mut bold_text = 0;
        for (i, (night, day)) in every_surface(Palette::Night, now)
            .iter()
            .zip(every_surface(Palette::Day, now))
            .enumerate()
        {
            assert_eq!(night.area, day.area, "surface {i}: the same grid");
            for (at, (n, d)) in night.content.iter().zip(&day.content).enumerate() {
                let ctx = format!("surface {i}, cell {at} {:?}", n.symbol());
                assert_eq!(
                    (n.symbol(), n.modifier),
                    (d.symbol(), d.modifier),
                    "{ctx}: the same glyph and weight"
                );
                assert_eq!(d.bg, day_of(n.bg), "{ctx}: the bg's role");
                let want = if n.fg == night_text && n.modifier.contains(Modifier::BOLD) {
                    bold_text += 1;
                    day_bright
                } else {
                    day_of(n.fg)
                };
                assert_eq!(d.fg, want, "{ctx}: the fg's role");
            }
        }
        assert!(bold_text > 0, "some bold text took the day's bright");
    }

    // ---- the night board ----------------------------------------------------------

    /// The adversarial board the night tests paint, flat, one service per role the night look
    /// paints: a busy service on a plugin's `@afkd/linear.issue` trigger (the cursor's row,
    /// so the selection bar is on it) and one that failed since it armed, a queued one with a
    /// long name, a checking one with a combining mark, an idle wide-CJK one on `Every 1h`
    /// with a fresh `Last Activity` and a soon `Next Run`, an idle one with a stale age and a
    /// far countdown, a starting and a stopping one, a crashed one and a stopped one (two
    /// down), an idle `Manual` one, and two lanes: `ops.gpu` holding, free and waiting, `ops.io`
    /// all zero. The session has spent `$3.41`.
    fn night_board() -> DashboardModel {
        use crate::model::{testkit, CardModel};
        let now = Instant::now();
        let ago = |secs: u64| now.checked_sub(Duration::from_secs(secs)).unwrap();
        let card = |name: &str, trigger: &str, badge: Badge| {
            let mut c = CardModel::seed(name, trigger, false);
            c.badge = badge;
            c
        };
        let on_lane = |mut c: CardModel, lane: &str, capacity: u32| {
            c.queue = lane.to_owned();
            c.queue_capacity = Some(capacity);
            c
        };
        let mut intake = on_lane(
            card("linear-intake", "@afkd/linear.issue", Badge::Busy),
            "ops.gpu",
            3,
        );
        intake.in_flight_since = Some(ago(12));
        intake.cost_total = 3.41;
        let mut report = on_lane(
            card("nightly-report", "Daily at 02:00", Badge::Busy),
            "ops.gpu",
            3,
        );
        report.in_flight_since = Some(ago(40));
        report.faulted_since_arm = true;
        let groom = on_lane(
            card(
                "groom_backlog_and_reconcile_kanban",
                "Every 5m",
                Badge::Queued,
            ),
            "ops.gpu",
            3,
        );
        let mut fresh = card("監視サービス", "Every 1h", Badge::Idle);
        fresh.last_activity_at = Some(ago(40));
        fresh.next_run_at = Some(now + Duration::from_mins(5));
        let mut stale = card("reindex", "Daily at 03:00", Badge::Idle);
        stale.last_activity_at = Some(ago(7_200));
        stale.next_run_at = Some(now + Duration::from_hours(24));
        let cards = vec![
            intake,
            report,
            groom,
            card("cafe\u{301}_wo\u{308}rker", "Every 30s", Badge::Checking),
            fresh,
            stale,
            card("arming_probe", "Manual", Badge::Starting),
            card("draining_daemon", "Every 10m", Badge::Stopping),
            card("夜間_backup", "Daily at 04:00", Badge::Crashed),
            card("bravo-stopped", "Every 1h", Badge::Stopped),
            card("crab-lint", "Manual", Badge::Idle),
            on_lane(card("shipping-sync", "Every 1m", Badge::Idle), "ops.io", 1),
        ];
        let mut m = DashboardModel::seed("afkd.conf", now, cards);
        testkit::set_lane(&mut m, "ops.gpu", 3, 2, 1);
        testkit::set_lane(&mut m, "ops.io", 1, 0, 0);
        m.set_list_content_width(110);
        m.select_index(row_index_of(&m, "linear-intake"));
        m
    }

    /// Row `y`'s symbols from column `x` on, each wide glyph once: the column it covers is
    /// skipped, whatever ratatui left in it.
    fn spelled_from(buf: &ratatui::buffer::Buffer, y: u16, x: u16, w: u16) -> String {
        let mut text = String::new();
        let mut at = x;
        while at < w {
            let symbol = glyph(buf, at, y);
            at += (symbol.width() as u16).max(1);
            text.push_str(&symbol);
        }
        text
    }

    /// The first screen column of row `y` where the cells spell `needle`, read cell by cell so
    /// a wide glyph earlier on the row cannot shift it. `rightmost` takes the last match
    /// instead, for a duration cell flushed right.
    fn needle_col(
        buf: &ratatui::buffer::Buffer,
        y: u16,
        w: u16,
        needle: &str,
        rightmost: bool,
    ) -> u16 {
        let hit = |&x: &u16| spelled_from(buf, y, x, w).starts_with(needle);
        let found = if rightmost {
            (0..w).rev().find(hit)
        } else {
            (0..w).find(hit)
        };
        found.unwrap_or_else(|| {
            panic!(
                "{needle:?} is not on row {y}: {:?}",
                spelled_from(buf, y, 0, w)
            )
        })
    }

    /// The first screen row that spells `needle`.
    fn needle_row(buf: &ratatui::buffer::Buffer, w: u16, h: u16, needle: &str) -> u16 {
        (0..h)
            .find(|&y| spelled_from(buf, y, 0, w).contains(needle))
            .unwrap_or_else(|| panic!("no row holds {needle:?}"))
    }

    /// Asserts the `n` one-cell glyphs from `(x, y)` paint `fg` and carry exactly the
    /// modifiers in `must` among `BOLD` and `DIM`.
    fn assert_cells(
        buf: &ratatui::buffer::Buffer,
        (x, y): (u16, u16),
        n: usize,
        fg: Color,
        must: Modifier,
        what: &str,
    ) {
        for dx in 0..n as u16 {
            let cell = buf.cell((x + dx, y)).expect("an in-grid cell");
            assert_eq!(
                (cell.fg, cell.modifier & (Modifier::BOLD | Modifier::DIM)),
                (fg, must),
                "{what}: the cell {:?} at ({}, {y})",
                cell.symbol(),
                x + dx
            );
        }
    }

    #[test]
    fn the_night_header_reds_a_down_count_only_when_a_down_service_faulted() {
        // `N down` counts every service that is not up, but is the alarm red only when one of
        // them crashed or failed since its arm. Services stopped on purpose leave it faint,
        // the faint a stopped row's name recedes in, so a clean stop never reads as a fault.
        let (width, height) = (110u16, 12u16);
        let (none, bold) = (Modifier::empty(), Modifier::BOLD);
        let faint = Color::Rgb(0x56, 0x5f, 0x89);
        let alarm = Color::Rgb(0xf7, 0x76, 0x8e);
        let stopped = || {
            let card = |name: &str| {
                let mut c = crate::model::CardModel::seed(name, "Every 1h", false);
                c.badge = Badge::Stopped;
                c
            };
            let cards = vec![card("alpha-off"), card("bravo-off"), card("charlie-off")];
            DashboardModel::seed("afkd.conf", Instant::now(), cards)
        };
        let down_cells = |board: &DashboardModel| {
            let terminal = render_list_buf(board, width, height, Palette::Night);
            let buf = terminal.backend().buffer().clone();
            let at = needle_col(&buf, 0, width, "3 down", false);
            (buf, at)
        };

        // Three cleanly stopped: faint and not bold, and the very faint of a stopped name.
        let (buf, at) = down_cells(&stopped());
        assert_cells(
            &buf,
            (at, 0),
            6,
            faint,
            none,
            "three stopped: the down count",
        );
        let line = needle_row(&buf, width, height, "bravo-off");
        let name = needle_col(&buf, line, width, "bravo-off", false);
        assert_cells(&buf, (name, line), 9, faint, none, "a stopped row's name");

        // Two stopped and one crashed: red and bold.
        let mut crashed = stopped();
        crashed.cards[2].badge = Badge::Crashed;
        let (buf, at) = down_cells(&crashed);
        assert_cells(&buf, (at, 0), 6, alarm, bold, "two stopped, one crashed");

        // Three stopped, one after failed runs: red and bold.
        let mut failed = stopped();
        failed.cards[1].faulted_since_arm = true;
        let (buf, at) = down_cells(&failed);
        assert_cells(
            &buf,
            (at, 0),
            6,
            alarm,
            bold,
            "one stopped after failed runs",
        );
    }

    #[test]
    fn the_night_board_paints_every_role() {
        // The night look, read off the buffer of a 24-bit render of the night board, cell by
        // cell and by screen column: each badge's glyph and word, the ground, the bar, each
        // row's text mark, the header's runs, the column headers, the `Last Activity` and
        // `Next Run` tones, the two-tone plugin trigger, the two rules, the blank line above
        // the `Queues`, and each lane's lead, runs and counts.
        let (w, h) = (110u16, 32u16);
        let (none, bold) = (Modifier::empty(), Modifier::BOLD);
        let text = Color::Rgb(0xc0, 0xca, 0xf5);
        let secondary = Color::Rgb(0xa9, 0xb1, 0xd6);
        let muted = Color::Rgb(0x73, 0x7a, 0xa2);
        let faint = Color::Rgb(0x56, 0x5f, 0x89);
        let rule = Color::Rgb(0x29, 0x2e, 0x42);
        let bar = Color::Rgb(0x23, 0x2a, 0x45);
        let accent = Color::Rgb(0x7a, 0xa2, 0xf7);
        let pre_run = Color::Rgb(0xbb, 0x9a, 0xf7);
        let ok = Color::Rgb(0x9e, 0xce, 0x6a);
        let caution = Color::Rgb(0xe0, 0xaf, 0x68);
        let alarm = Color::Rgb(0xf7, 0x76, 0x8e);
        let plugin = Color::Rgb(0x7d, 0xcf, 0xff);
        let mark = Color::Rgb(0x3d, 0x59, 0xa1);
        let free = Color::Rgb(0x3b, 0x42, 0x61);

        let board = night_board();
        let view = list_view(
            &stamped_depth(&board, Palette::Night),
            board.started,
            stock(),
        );
        let terminal = render_list_buf(&board, w, h, Palette::Night);
        let buf = terminal.backend().buffer();
        let row = |needle: &str| needle_row(buf, w, h, needle);
        let col = |y: u16, needle: &str| needle_col(buf, y, w, needle, false);

        // 1. Each badge: (row needle, glyph, glyph fg, word, word fg, weight). The selected
        // busy row is bold anyway, so its weight is the badge's and the row's at once.
        let badges = [
            ("linear-intake", "▶", accent, "Busy", accent, bold),
            ("groom_backlog", "▷", pre_run, "Queued", pre_run, none),
            ("rker", "◎", pre_run, "Checking", pre_run, none),
            ("監視", "●", ok, "Idle", secondary, none),
            ("arming_probe", "◌", caution, "Starting", caution, none),
            ("draining_daemon", "■", caution, "Stopping", caution, none),
            ("夜間_backup", "✕", alarm, "Crashed", alarm, bold),
            ("bravo-stopped", "□", faint, "Stopped", faint, none),
        ];
        for (needle, glyph, glyph_fg, word, word_fg, weight) in badges {
            let y = row(needle);
            let what = format!("the {word} badge");
            assert_cells(buf, (col(y, glyph), y), 1, glyph_fg, weight, &what);
            assert_cells(buf, (col(y, word), y), word.len(), word_fg, weight, &what);
        }
        // A name takes the ground, on the bar too, and a stopped name recedes to faint.
        let y = row("arming_probe");
        assert_cells(buf, (col(y, "arming_probe"), y), 12, text, none, "a name");
        let y = row("linear-intake");
        let x = col(y, "linear-intake");
        assert_cells(buf, (x, y), 13, text, bold, "the selected name");
        assert_eq!(buf.cell((x, y)).unwrap().bg, bar, "the selection bar");
        let y = row("bravo-stopped");
        assert_cells(
            buf,
            (col(y, "bravo-stopped"), y),
            13,
            faint,
            none,
            "a stopped name",
        );

        // 2. Each row's mark: (row needle, mark, fg, weight). Shape carries activity and hue
        // health; a mark is one cell, so the name starts two columns after it.
        let marks = [
            ("linear-intake", "◆", accent, bold),
            ("nightly-report", "◆", alarm, none),
            ("groom_backlog", "◇", mark, none),
            ("caf", "◇", mark, none),
            ("監視", "◇", mark, none),
            ("reindex", "◇", mark, none),
            ("arming_probe", "◆", accent, none),
            ("draining_daemon", "◆", accent, none),
            ("夜間_backup", "◇", alarm, none),
            ("bravo-stopped", "▫", faint, none),
            ("crab-lint", "◇", mark, none),
        ];
        for (needle, glyph_want, fg, weight) in marks {
            let y = row(needle);
            let what = format!("{needle}'s mark");
            assert_eq!(glyph(buf, 0, y), glyph_want, "{what}");
            assert_cells(buf, (0, y), 1, fg, weight, &what);
            assert_eq!(col(y, needle), 2, "{needle}: the name column");
        }
        // 3. The header: the dot and the up count green, the down count bold red, the cost
        // amber, every `·` faint, and the rest the ground. The `2 down` is still red though
        // `bravo-stopped` is a clean stop: the board holds a crashed `夜間_backup` too.
        let total = board.cards.len();
        let alive = board
            .cards
            .iter()
            .filter(|card| card.badge.is_alive())
            .count();
        assert_eq!(total - alive, 2, "the board has two services down");
        assert_cells(buf, (col(0, "●"), 0), 1, ok, none, "the running dot");
        let up = format!("{alive} up");
        assert_cells(buf, (col(0, &up), 0), up.len(), ok, none, "the up count");
        assert_cells(buf, (col(0, "2 down"), 0), 6, alarm, bold, "the down count");
        assert_cells(buf, (col(0, "$3.41"), 0), 5, caution, none, "the cost");
        assert_cells(buf, (col(0, "afkd"), 0), 4, text, none, "the title");
        let seps: Vec<u16> = (0..w).filter(|&x| glyph(buf, x, 0) == "·").collect();
        assert!(
            seps.len() >= 4,
            "the prefix, the tally and the telemetry seps: {seps:?}"
        );
        for x in seps {
            assert_cells(buf, (x, 0), 1, faint, none, "a header `·`");
        }
        // All alive, the down count is a faint zero.
        let mut calm = board.clone();
        for card in &mut calm.cards {
            if !card.badge.is_alive() {
                card.badge = Badge::Idle;
            }
        }
        let calm_terminal = render_list_buf(&calm, w, h, Palette::Night);
        let calm_buf = calm_terminal.backend().buffer();
        let x = needle_col(calm_buf, 0, w, "0 down", false);
        assert_cells(calm_buf, (x, 0), 6, faint, none, "the zero down count");

        // 4. The column headers muted and not bold; a fresh age and a soon countdown muted,
        // a stale age and a far countdown faint.
        let header_y = LIST_TITLE_ROWS;
        let labelled: Vec<u16> = (0..w)
            .filter(|&x| !glyph(buf, x, header_y).trim().is_empty())
            .collect();
        assert!(
            row_text(buf, header_y, w).contains("Next Run"),
            "the header row holds every column"
        );
        for x in labelled {
            assert_cells(buf, (x, header_y), 1, muted, none, "a column header");
        }
        let cells_of = |name: &str| {
            let found = view
                .rows
                .iter()
                .find(|row| row.name == name)
                .expect("the row");
            (
                found.liveness.clone(),
                found.liveness_stale,
                found.next.clone(),
                found.next_far,
            )
        };
        for (name, needle, want_stale, fg) in [
            ("監視サービス", "監視", false, muted),
            ("reindex", "reindex", true, faint),
        ] {
            let (last, stale, next, far) = cells_of(name);
            assert_eq!(
                (stale, far),
                (want_stale, want_stale),
                "{name}: the fixture"
            );
            assert!(
                !last.is_empty() && !next.is_empty(),
                "{name}: both cells draw"
            );
            let y = row(needle);
            for cell in [&last, &next] {
                let x = needle_col(buf, y, w, cell, true);
                let what = format!("{name}'s {cell:?}");
                assert_cells(buf, (x, y), cell.chars().count(), fg, none, &what);
            }
        }

        // 5. A plugin trigger in two tones, any other trigger secondary.
        let y = row("linear-intake");
        assert_cells(
            buf,
            (col(y, "@afkd/"), y),
            6,
            faint,
            bold,
            "the plugin scope",
        );
        assert_cells(
            buf,
            (col(y, "linear.issue"), y),
            12,
            plugin,
            bold,
            "the plugin name",
        );
        let y = row("監視");
        assert_cells(
            buf,
            (col(y, "Every 1h"), y),
            8,
            secondary,
            none,
            "a schedule trigger",
        );

        // 6. A `─` rule under the strip and one above the footer, each the full width, and
        // one blank row between the services and the `Queues`.
        let footer_h = list_footer_lines(&view.footer, w, h - 1, Palette::Night).len() as u16;
        for y in [2, h - 1 - footer_h] {
            for x in 0..w {
                assert_eq!(glyph(buf, x, y), "─", "row {y} is a rule at column {x}");
            }
            assert_cells(buf, (0, y), usize::from(w), rule, none, "a rule");
        }
        let rules = (0..h)
            .filter(|&y| (0..w).all(|x| glyph(buf, x, y) == "─"))
            .count();
        assert_eq!(rules, 2, "exactly the two rules");
        let queues = view
            .rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::QueuesHeader))
            .expect("the `Queues` section");
        assert!(
            matches!(view.rows[queues - 1].kind, RowKind::Spacer)
                && matches!(view.rows[queues - 2].kind, RowKind::Service { .. }),
            "one spacer between the services and the section"
        );
        let spacer_y = LIST_TITLE_ROWS + 1 + queues as u16 - 1;
        assert!(
            row_text(buf, spacer_y, w).trim().is_empty(),
            "the spacer row is blank"
        );
        assert!(
            !row_text(buf, spacer_y - 1, w).trim().is_empty(),
            "a service sits right above it"
        );
        // The section's header wears the column headers' style.
        let y = spacer_y + 1;
        let labelled: Vec<u16> = (0..w)
            .filter(|&x| !glyph(buf, x, y).trim().is_empty())
            .collect();
        assert!(!labelled.is_empty(), "the `Queues` header draws");
        for x in labelled {
            assert_cells(buf, (x, y), 1, muted, none, "the `Queues` header");
        }

        // 7. A lane's faint `≡` lead, its held `◆` run in the accent, its free `▯` run dark,
        // its faint fence and its waiting `◇` purple, and a `Held` or `Waiting` count above 0
        // in its run's hue; a lane no run holds recedes to faint as a stopped row does, its
        // name and its zeros with it, and only its free run keeps its own tone.
        let y = row("≡ ops.gpu");
        assert_eq!(col(y, "≡ ops.gpu"), 0, "the lane leads its line");
        assert_cells(buf, (0, y), 1, faint, none, "the lane lead");
        assert_cells(buf, (col(y, "◆◆▯"), y), 2, accent, bold, "the held run");
        assert_cells(buf, (col(y, "▯"), y), 1, free, none, "the free run");
        assert_cells(buf, (col(y, "╎"), y), 1, faint, none, "the fence");
        assert_cells(buf, (col(y, "◇"), y), 1, pre_run, none, "the waiting run");
        let count_col = |y: u16, name: &str, pick: fn(&UsageRanges) -> Range<usize>| {
            let lane = view
                .rows
                .iter()
                .find(|row| row.name == name && matches!(row.kind, RowKind::Queue { .. }))
                .expect("the lane row");
            let range = pick(lane_usage(lane));
            let x = lane.service[..range.start].width() as u16;
            assert_eq!(
                spelled_from(buf, y, x, w).split_whitespace().next(),
                Some(&lane.service[range]),
                "{name}: the count's column"
            );
            x
        };
        let held_x = count_col(y, "ops.gpu", |usage| usage.held_count.clone());
        assert_cells(buf, (held_x, y), 1, accent, none, "the `Held` count");
        let waiting_x = count_col(y, "ops.gpu", |usage| usage.waiting_count.clone());
        assert_cells(buf, (waiting_x, y), 1, pre_run, none, "the `Waiting` count");
        let y = row("≡ ops.io");
        assert_cells(
            buf,
            (col(y, "ops.io"), y),
            6,
            faint,
            none,
            "an idle lane's name",
        );
        assert_cells(
            buf,
            (col(y, "▯"), y),
            1,
            free,
            none,
            "an idle lane's free run",
        );
        for pick in [
            |usage: &UsageRanges| usage.held_count.clone(),
            |usage: &UsageRanges| usage.waiting_count.clone(),
        ] {
            let x = count_col(y, "ops.io", pick);
            assert_cells(buf, (x, y), 1, faint, none, "a zero count");
        }
    }

    #[test]
    fn the_legend_explains_the_marks_in_the_list_looks() {
        // The `?` legend's executing and failed notes, read off a render of the night board
        // with the overlay open, wear the glyph, the hue and the weight the list paints for the
        // same marks, at every colour depth. The list's own render is the expectation, so no
        // hue or glyph is spelled a second time here.
        use crate::layout::{card_mark, list_view};
        use ratatui::backend::TestBackend;
        let (w, h) = (110u16, 40u16);
        let board = night_board();
        let notes = [
            ("arming_probe", Mark::Executing, "Executing now"),
            ("夜間_backup", Mark::Troubled, "Failed runs or crashed"),
        ];

        // 1. The board draws both marks, each on a row the cursor is not on, so neither
        // wears the bar or the selection's bold.
        for (name, mark, _) in notes {
            let card = board
                .cards
                .iter()
                .find(|card| card.name == name)
                .expect("a night-board card");
            assert_eq!(card_mark(card), mark, "{name}'s mark");
        }

        let look = |buf: &ratatui::buffer::Buffer, x: u16, y: u16| {
            let cell = buf.cell((x, y)).expect("an in-grid cell");
            (
                cell.symbol().to_owned(),
                cell.fg,
                cell.modifier & (Modifier::BOLD | Modifier::DIM),
            )
        };
        for palette in [Palette::Night, Palette::Ansi, Palette::Plain] {
            // 2. The list's look of each mark: its glyph, fg and weight in the mark column.
            let list = render_list_buf(&board, w, h, palette);
            let list_buf = list.backend().buffer();
            let looks = notes.map(|(name, ..)| {
                let y = needle_row(list_buf, w, h, name);
                look(list_buf, 0, y)
            });

            // 3. The same board with `?` open, drawn as a frame is drawn: the list, then the
            // finisher that lays the overlay and, at 24-bit, the night ground.
            let mut help_open = stamped_depth(&board, palette);
            help_open.apply_intent(UiIntent::HelpToggle);
            let view = list_view(&help_open, help_open.started, stock());
            let mut state = TableState::default();
            state.select(view.selected);
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| {
                    render_list(frame, &view, &mut state, help_open.run_state, palette);
                    finish_frame(frame, &help_open, palette, stock());
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            // The note's glyph sits inside the border and the two-column gutter.
            let glyph_x = popup_rect(buf, w, h).x + 3;
            for ((name, _, label), want) in notes.into_iter().zip(looks.clone()) {
                let y = needle_row(buf, w, h, label);
                let note = look(buf, glyph_x, y);
                assert_eq!(
                    note, want,
                    "{palette:?}: the {label:?} note reads {name}'s mark"
                );
            }
            if palette.truecolor() {
                let ground = Color::Rgb(0xc0, 0xca, 0xf5);
                for (label, (_, fg, _)) in notes.map(|(_, _, label)| label).into_iter().zip(looks) {
                    assert_ne!(fg, ground, "the {label:?} note is hued");
                }
            }
        }
    }

    #[test]
    fn the_16_colour_and_plain_boards_draw_the_text_marks_without_the_night_cues() {
        // The night board at 16 colours and under `NO_COLOR` keeps the look it had: no rule
        // anywhere and row 2 blank, no `0 down`, the header's tally unhued, the column headers
        // bold with no fg, the triggers and the times unhued, and no 24-bit colour on any
        // cell. The row marks are the 24-bit board's one-cell text marks: at 16
        // colours in the nearest named colour of their 24-bit hue, the accent for a clean mark,
        // the alarm for a troubled one and faint for an off one; a troubled mark bold and an
        // off one dim at both depths, so `NO_COLOR` still tells them apart. A stopped service
        // that failed wears the troubled mark, bold and not dimmed by its receding row. A lane
        // leads with the 24-bit board's `≡`.
        let (w, h) = (110u16, 32u16);
        // The strip rides along on a terminal that draws the chip caps, which the night look
        // alone may read.
        let mut board = night_board();
        let window = seed_load_history(&mut board);
        board.set_list_content_width(usize::from(w));
        board.set_round_caps(true);
        let mut calm = board.clone();
        for card in &mut calm.cards {
            if !card.badge.is_alive() {
                card.badge = Badge::Idle;
            }
        }
        let mut stopped_failed = board.clone();
        stopped_failed
            .cards
            .iter_mut()
            .find(|card| card.name == "bravo-stopped")
            .expect("the stopped card")
            .faulted_since_arm = true;
        let (bold, dim, none) = (Modifier::BOLD, Modifier::DIM, Modifier::empty());
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf(&board, w, h, palette);
            let buf = terminal.backend().buffer();
            let at = format!("{palette:?}");
            let row = |needle: &str| needle_row(buf, w, h, needle);
            let col = |y: u16, needle: &str| needle_col(buf, y, w, needle, false);
            assert!(
                row_text(buf, 2, w).trim().is_empty(),
                "{at}: row 2 stays blank"
            );
            // The strip is the bars alone, as planned bare, on no background.
            let bare = layout::plan_load_strip(&window, usize::from(w), layout::LoadChips::Bare)
                .expect("the trend rung");
            let bare: String = bare.spans.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(
                row_text(buf, 1, w).trim_end(),
                bare,
                "{at}: the strip is bare"
            );
            assert!(
                (0..w).all(|x| cell_bg(buf, x, 1) == Some(Color::Reset)),
                "{at}: the strip sets no background"
            );
            assert!(
                (0..h).all(|y| (0..w).any(|x| glyph(buf, x, y) != "─")),
                "{at}: no rule row"
            );
            assert_cells(
                buf,
                (col(0, "2 down"), 0),
                6,
                Color::Reset,
                Modifier::empty(),
                &at,
            );
            let calm_terminal = render_list_buf(&calm, w, h, palette);
            assert!(
                !row_text(calm_terminal.backend().buffer(), 0, w).contains("down"),
                "{at}: an all-alive tally reads a calm `N up`"
            );
            let header_y = LIST_TITLE_ROWS;
            for x in (0..w).filter(|&x| !glyph(buf, x, header_y).trim().is_empty()) {
                assert_cells(buf, (x, header_y), 1, Color::Reset, Modifier::BOLD, &at);
            }
            // The selected row is bold on its bar, and `REVERSED` alone under `NO_COLOR`.
            let row_weight = if palette.on() {
                Modifier::BOLD
            } else {
                Modifier::empty()
            };
            let y = row("linear-intake");
            let trigger = col(y, "@afkd/linear.issue");
            assert_cells(buf, (trigger, y), 18, Color::Reset, row_weight, &at);
            let y = row("監視");
            assert_cells(
                buf,
                (col(y, "Every 1h"), y),
                8,
                Color::Reset,
                Modifier::empty(),
                &at,
            );
            let x = needle_col(buf, y, w, "40s", true);
            assert_cells(buf, (x, y), 3, Color::Reset, Modifier::empty(), &at);
            let queues_y = (0..h)
                .find(|&y| row_text(buf, y, w).starts_with("Queue "))
                .expect("the `Queues` header line");
            for x in (0..w).filter(|&x| !glyph(buf, x, queues_y).trim().is_empty()) {
                assert_cells(buf, (x, queues_y), 1, Color::Reset, Modifier::BOLD, &at);
            }
            // (needle, glyph, its 16-colour fg, its weight). The selected row is the bar's.
            let hue = |c: Color| if palette.on() { c } else { Color::Reset };
            let y = row("linear-intake");
            assert_eq!(glyph(buf, 0, y), "◆", "{at}: linear-intake's mark");
            assert_eq!(col(y, "linear-intake"), 2, "{at}: linear-intake's name");
            let marks = [
                ("nightly-report", "◆", hue(Color::Red), bold),
                ("groom_backlog", "◇", hue(Color::Cyan), none),
                ("監視", "◇", hue(Color::Cyan), none),
                ("arming_probe", "◆", hue(Color::Cyan), none),
                ("夜間_backup", "◇", hue(Color::Red), bold),
                ("bravo-stopped", "▫", hue(Color::DarkGray), dim),
                ("crab-lint", "◇", hue(Color::Cyan), none),
            ];
            for (needle, glyph_want, fg, weight) in marks {
                let y = row(needle);
                let what = format!("{at}: {needle}'s mark");
                assert_eq!(glyph(buf, 0, y), glyph_want, "{what}");
                assert_cells(buf, (0, y), 1, fg, weight, &what);
                assert_eq!(col(y, needle), 2, "{at}: {needle}'s name column");
            }
            let failed = render_list_buf(&stopped_failed, w, h, palette);
            let failed_buf = failed.backend().buffer();
            let y = needle_row(failed_buf, w, h, "bravo-stopped");
            assert_eq!(
                glyph(failed_buf, 0, y),
                "◇",
                "{at}: a stopped service that failed"
            );
            assert_cells(
                failed_buf,
                (0, y),
                1,
                hue(Color::Red),
                bold,
                &format!("{at}: a stopped service that failed is bold, not dim"),
            );
            let y = row("ops.io");
            assert_eq!(
                glyph(buf, 0, y),
                "≡",
                "{at}: a lane leads with the text lead"
            );
            assert!(
                spelled_from(buf, y, 0, w).starts_with("≡ ops.io"),
                "{at}: the lane's name sits two cells in"
            );
            for cell in buf.content() {
                assert!(
                    !matches!(cell.fg, Color::Rgb(..)) && !matches!(cell.bg, Color::Rgb(..)),
                    "{at}: {:?} carries a 24-bit colour",
                    cell.symbol()
                );
            }
        }
    }

    /// The DA1 reply xterm sends, as a VT220 with colour.
    const DA1_REPLY: &[u8] = b"\x1b[?62;22c";

    /// The query writes exactly `ESC ] 11 ; ? ESC \` then `ESC [ c`, reads a reply that arrives
    /// in two pieces whole, ST- or BEL-ended, and the DA1 reply after it, and stops there: the
    /// terminal owes nothing more, and a key typed after it is still there for the event reader.
    #[test]
    fn query_background_reads_a_split_reply_and_leaves_what_follows() {
        use std::os::unix::net::UnixStream;
        for end in [&b"\x1b\\"[..], b"\x07"] {
            let (ours, mut terminal) = UnixStream::pair().unwrap();
            let reply = [&b"\x1b]11;rgb:ffff/ffff/ffff"[..], end].concat();
            let answer = reply.clone();
            let peer = std::thread::spawn(move || {
                let mut asked = vec![0u8; BACKGROUND_QUERY.len() + DEVICE_ATTRIBUTES_QUERY.len()];
                terminal.read_exact(&mut asked).unwrap();
                let (head, tail) = answer.split_at(9);
                terminal.write_all(head).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                terminal.write_all(tail).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                terminal.write_all(&[DA1_REPLY, b"j"].concat()).unwrap();
                (asked, terminal)
            });
            let (got, owed) = query_background(&ours, &ours, Duration::from_secs(5));
            let (asked, _terminal) = peer.join().unwrap();
            assert_eq!(
                asked,
                [BACKGROUND_QUERY, DEVICE_ATTRIBUTES_QUERY].concat(),
                "the OSC 11 query, then DA1"
            );
            assert_eq!(
                got,
                Some([&reply[..], DA1_REPLY].concat()),
                "the whole reply, {end:?}-ended, then DA1"
            );
            assert!(owed.is_done(), "nothing is owed after DA1");
            assert_eq!(
                Palette::Night.for_background(|| got),
                Palette::Day,
                "the palette reads the reply past the DA1 after it"
            );
            let mut next = [0u8];
            (&ours).read_exact(&mut next).unwrap();
            assert_eq!(&next, b"j", "the key after the replies is left unread");
        }
    }

    /// A terminal that never answers costs the wait and no more, gives no reply, and still
    /// owes both.
    #[test]
    fn query_background_gives_up_on_a_silent_terminal() {
        use std::os::unix::net::UnixStream;
        let (ours, _terminal) = UnixStream::pair().unwrap();
        let asked = Instant::now();
        let (got, owed) = query_background(&ours, &ours, BACKGROUND_WAIT);
        let took = asked.elapsed();
        assert_eq!(got, None, "no reply");
        assert_eq!(owed, Owed::new(), "both replies still owed");
        assert!(
            (BACKGROUND_WAIT..Duration::from_secs(2)).contains(&took),
            "waited {took:?}"
        );
    }

    /// A terminal without OSC 11 answers DA1 alone, which ends the wait at once and leaves the
    /// 16-colour render.
    #[test]
    fn query_background_returns_on_device_attributes_alone() {
        use std::os::unix::net::UnixStream;
        let (ours, mut terminal) = UnixStream::pair().unwrap();
        terminal.write_all(DA1_REPLY).unwrap();
        let asked = Instant::now();
        let (got, owed) = query_background(&ours, &ours, Duration::from_secs(5));
        let took = asked.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "returned at DA1, after {took:?}"
        );
        assert!(owed.is_done(), "nothing owed after DA1");
        assert_eq!(got.as_deref(), Some(DA1_REPLY), "the DA1 reply read");
        assert_eq!(
            Palette::Night.for_background(|| got),
            Palette::Ansi,
            "no background reply paints 16 colours"
        );
    }

    /// The key events crossterm 0.29 makes of `bytes` read in one chunk, for the bytes an OSC
    /// 11 reply is made of (`event/sys/unix/parse.rs`, `parse_event`): `ESC` and the byte after
    /// it are one key with ALT, a lone `ESC` that ends the chunk is `Esc`, BEL is Ctrl+`g`, an
    /// uppercase letter carries SHIFT, and any other printable is a plain char. The e2e in
    /// `crates/cli/tests/e2e_top.rs` runs the real parser.
    fn crossterm_keys(bytes: &[u8]) -> Vec<Event> {
        let char_key = |b: u8, extra: KeyModifiers| {
            let c = char::from(b);
            let shift = if c.is_ascii_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            Event::Key(KeyEvent::new(KeyCode::Char(c), shift | extra))
        };
        let mut keys = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            keys.push(match (bytes[i], bytes.get(i + 1)) {
                (reply::ESC, Some(&next)) => {
                    i += 1;
                    char_key(next, KeyModifiers::ALT)
                }
                (reply::ESC, None) => Event::Key(code(KeyCode::Esc)),
                (reply::BEL, _) => Event::Key(ctrl('g')),
                (b, _) => char_key(b, KeyModifiers::NONE),
            });
            i += 1;
        }
        keys
    }

    /// What the overview makes of `event` once the terminal still owes `owed`: the event path
    /// of [`Shell::poll_control`] after its read.
    fn overview_control(owed: &mut Owed, event: &Event) -> Control {
        if swallows_reply(owed, event) {
            Control::Continue
        } else {
            event_in("list", event)
        }
    }

    /// A background reply split across the query's wait: the query reads its head and gives
    /// up, the 16-colour render stands, and every key crossterm makes of the rest is dropped,
    /// where the overview alone would restart, jump, toggle the busy lens and open the filter.
    /// A key typed after it, and one that breaks a reply off, work as usual, and a reply that
    /// comes later still is dropped too.
    #[test]
    fn a_reply_split_across_the_wait_never_reaches_the_keymap() {
        use std::os::unix::net::UnixStream;
        let white = |end: &[u8]| [&b"\x1b]11;rgb:ffff/ffff/ffff"[..], end].concat();
        let st = white(b"\x1b\\");
        let cases: [(&str, Vec<u8>, usize); 6] = [
            ("mid-body, ST-ended", st.clone(), 12),
            ("mid-body, BEL-ended", white(b"\x07"), 12),
            ("inside the introducer", st.clone(), 3),
            ("nothing on time", st.clone(), 0),
            (
                "nothing on time, uppercase hex",
                b"\x1b]11;rgb:FFFF/FFFF/FFFF\x1b\\".to_vec(),
                0,
            ),
            // The ST's `ESC` ends a read alone and comes as `Esc`, its `\` as a plain key.
            ("ST split across reads", st.clone(), 0),
        ];
        for (at, reply, on_time) in cases {
            let (ours, mut terminal) = UnixStream::pair().unwrap();
            let (head, rest) = reply.split_at(on_time);
            terminal.write_all(head).unwrap();
            let (got, mut owed) = query_background(&ours, &ours, BACKGROUND_WAIT);
            assert_eq!(
                got.as_deref(),
                (!head.is_empty()).then_some(head),
                "{at}: the head read"
            );
            assert_eq!(
                Palette::Night.for_background(|| got),
                Palette::Ansi,
                "{at}: an unterminated reply paints 16 colours"
            );
            let keys = if at == "ST split across reads" {
                let (body, st) = rest.split_at(rest.len() - 2);
                [
                    crossterm_keys(body),
                    crossterm_keys(&st[..1]),
                    crossterm_keys(&st[1..]),
                ]
                .concat()
            } else {
                crossterm_keys(rest)
            };
            assert!(
                keys.iter()
                    .any(|k| event_in("list", k) != Control::Continue),
                "{at}: the overview alone acts on the late reply"
            );
            for k in &keys {
                assert_eq!(
                    overview_control(&mut owed, k),
                    Control::Continue,
                    "{at}: {k:?} of the late reply reaches the keymap"
                );
            }
            assert_eq!(
                overview_control(&mut owed, &Event::Key(key('r'))),
                Control::RestartSelected,
                "{at}: an `r` typed after the reply restarts"
            );
            assert_eq!(
                overview_control(&mut owed, &Event::Key(key('j'))),
                event_in("list", &Event::Key(key('j'))),
                "{at}: a `j` typed after the reply moves as usual"
            );
        }

        // A key that breaks a reply off works, and a whole reply after it is still dropped.
        let (ours, mut terminal) = UnixStream::pair().unwrap();
        terminal.write_all(&st[..12]).unwrap();
        let (_, mut owed) = query_background(&ours, &ours, BACKGROUND_WAIT);
        let down = Event::Key(code(KeyCode::Down));
        assert_eq!(
            overview_control(&mut owed, &down),
            event_in("list", &down),
            "an arrow mid-reply moves as usual"
        );
        for k in &crossterm_keys(&st) {
            assert_eq!(
                overview_control(&mut owed, k),
                Control::Continue,
                "{k:?} of a reply after the break reaches the keymap"
            );
        }
    }

    #[test]
    fn no_color_flattens_every_requested_palette() {
        use ratatui::backend::TestBackend;
        let (w, h) = (110u16, 32u16);

        // The pure leg: `NO_COLOR` outranks the depth, whatever the terminal advertised. This
        // is the precedence `NO_COLOR` → `COLORTERM` → `ansi`, asserted at the one place that
        // enforces it. The variable follows the no-color.org convention: unset or empty
        // leaves the requested palette, any non-empty value flattens it.
        let no_color = Some(OsStr::new("1"));
        for requested in [Palette::Plain, Palette::Ansi, Palette::Night, Palette::Day] {
            for (var, want) in [
                (None, requested),
                (Some(""), requested),
                (Some("1"), Palette::Plain),
                (Some("anything"), Palette::Plain),
            ] {
                assert_eq!(
                    session_depth(requested, var.map(OsStr::new)),
                    want,
                    "NO_COLOR={var:?} over a requested {requested:?}"
                );
            }
        }

        // The buffer leg, over the adversarial board: a session that asked for `truecolor`
        // and a session that asked for `ansi` paint the **same** grid once `NO_COLOR` has
        // flattened both — cell for cell, hues included. So the operator's config cannot
        // reintroduce a colour the environment refused.
        let m = depth_fixture();
        let view = list_view(&m, m.started, stock());
        let draw = |requested: Palette| {
            let palette = session_depth(requested, no_color);
            let mut state = TableState::default();
            state.select(view.selected);
            Terminal::new(TestBackend::new(w, h))
                .unwrap()
                .draw(|frame| {
                    render_list(frame, &view, &mut state, m.run_state, palette);
                    finish_frame(frame, &m, palette, stock());
                })
                .unwrap()
                .buffer
                .clone()
        };
        let from_ansi = draw(Palette::Ansi);
        let from_rgb = draw(Palette::Night);
        for (requested, from) in [
            (Palette::Night, &from_rgb),
            (Palette::Day, &draw(Palette::Day)),
        ] {
            assert_eq!(from_ansi.area, from.area, "{requested:?}: the same grid");
            for (i, (a, r)) in from_ansi
                .content()
                .iter()
                .zip(from.content().iter())
                .enumerate()
            {
                assert_eq!(
                    (r.symbol(), r.fg, r.bg, r.modifier),
                    (a.symbol(), a.fg, a.bg, a.modifier),
                    "cell #{i}: the {requested:?} palette changed the NO_COLOR render"
                );
            }
        }
        // And that shared render is the plain one: no background anywhere, and the only foreground
        // any cell carries is the receded-cell mute — the one hue afkd paints under
        // `NO_COLOR` too, by the decision [`recede_style`] records. Nothing 24-bit reaches
        // the grid, whatever was requested.
        let mute = Palette::Plain.always_hue(Hue::Faint);
        for (i, cell) in from_rgb.content().iter().enumerate() {
            assert!(
                cell.fg == Color::Reset || cell.fg == mute,
                "cell #{i} carries {:?} under NO_COLOR — only the receded mute may",
                cell.fg
            );
            assert_eq!(
                cell.bg,
                Color::Reset,
                "cell #{i} sets a background under NO_COLOR"
            );
        }
    }

    #[test]
    fn no_color_literal_survives_outside_the_palette() {
        // Every hue the shell picks is spelled once, in `crate::palette` — the tree
        // connector's `Reset` included, which comes back as `Hue::Inherit`. Scanned over the
        // module's own source, cut at the test marker (the tests still name `Color::` freely
        // — that is exactly how the ANSI arm is held byte-identical) and with comment lines
        // dropped, since the prose names `Color::` values where it explains them.
        const SRC: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/shell.rs"));
        const MARKER: &str = "#[cfg(test)]\nmod tests {";
        let (production, _) = SRC
            .split_once(MARKER)
            .expect("the test module marker still starts the colocated tests");
        // Anti-vacuity: a moved or reworded marker must not silently empty the scan.
        let lines: Vec<&str> = production.lines().collect();
        let code = lines
            .iter()
            .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with("//"))
            .count();
        assert!(
            code > 1_500,
            "the scanned slice is the whole production half, not a stub: {code} code lines"
        );
        let offenders: Vec<(usize, &str)> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| !line.trim_start().starts_with("//"))
            .filter(|(_, line)| line.contains("Color::"))
            .map(|(i, line)| (i + 1, line.trim()))
            .collect();
        assert!(
            offenders.is_empty(),
            "every hue is spelled in `crate::palette`, not here: {offenders:?}"
        );
        // The positive control: the scan *can* see a `Color::` (the tests below are full of
        // them), so an empty result is a real absence and not a broken predicate.
        assert!(
            SRC.contains("Color::"),
            "the file names `Color::` somewhere, so the scan is not vacuous"
        );
    }

    #[test]
    fn dismissing_a_popup_restores_the_backdrop_next_paint() {
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 30u16);
        // One persistent terminal and one persistent `TableState`, mirroring the drive loop's
        // cross-frame render state — the setup a residue bug needs to show itself.
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut state = TableState::default();
        let paint =
            |m: &DashboardModel, terminal: &mut Terminal<TestBackend>, state: &mut TableState| {
                let view = list_view(m, m.started, stock());
                state.select(view.selected);
                terminal
                    .draw(|frame| {
                        render_list(frame, &view, state, m.run_state, Palette::Ansi);
                        render_overlays(frame, m, Palette::Ansi, stock());
                    })
                    .unwrap();
            };

        let mut m = recede_fixture();
        m.apply_intent(UiIntent::HelpToggle);
        assert!(
            m.is_help_open(),
            "frame 1 is drawn with the help overlay up"
        );
        paint(&m, &mut terminal, &mut state);

        m.apply_intent(UiIntent::HelpToggle);
        assert!(!m.is_help_open(), "frame 2 is drawn with it dismissed");
        paint(&m, &mut terminal, &mut state);
        let after = terminal.backend().buffer().clone();

        // The same model painted on a terminal that never had a popup up. Cell-for-cell
        // equality covers both halves at once: no `DIM` residue anywhere, and no popup
        // glyph left on the rows it covered. Compared over the **backend** buffer, which is
        // the one carrying state across frames — the frame buffer is reset before every draw,
        // so residue can only show itself here.
        let mut fresh = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut fresh_state = TableState::default();
        paint(&m, &mut fresh, &mut fresh_state);
        let fresh_buf = fresh.backend().buffer();

        for y in 0..h {
            // ratatui never re-emits the covered half of a double-width glyph (`監視サービス`
            // here), so in the backend model that cell keeps whatever last stood there — a
            // real terminal overwrites it when the wide glyph is drawn. Pre-existing and
            // invisible; skipped rather than asserted on.
            let mut skip = 0u16;
            for x in 0..w {
                let cell = fresh_buf.cell((x, y)).expect("an in-grid cell");
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                skip = cell.symbol().width().saturating_sub(1) as u16;
                assert_eq!(
                    after.cell((x, y)),
                    Some(cell),
                    "cell ({x},{y}): dismissing a popup restores the backdrop residue-free",
                );
            }
        }
    }

    /// A realistic 32-second host-load window for the strip tests (ADR-0080), oldest → newest:
    /// a box that pulled a large clone and settled, ending on a busy-but-not-pegged reading —
    /// 9.7G of 16G resident, the receive rate decayed from 4 MiB/s to 1.2M/s and the transmit
    /// rate flat at the ack rate. Real magnitudes rather than round placeholders, and a real
    /// *history*: the strip's lanes are drawn from the model's own ring, so a fixture of one
    /// sample would paint one cell and a row of blanks.
    ///
    /// Note that a model handed to `render_list_buf*` also needs
    /// `set_list_content_width(usize::from(w))`: those helpers deliberately do not
    /// stamp the pane width (the drive loop does), and at width 0 the ladder sheds the strip
    /// to `None` — so a strip test that forgets it passes vacuously on a blank row.
    fn load_window_fixture() -> Vec<crate::model::HostLoad> {
        let newest = crate::model::HostLoad {
            cpu_pct: 38,
            mem_used: 10_415_140_044,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps: 1_258_291,
            tx_bps: 90_112,
        };
        let mut window: Vec<crate::model::HostLoad> = (0..31u64)
            .map(|i| crate::model::HostLoad {
                cpu_pct: 30 + (i as u8 * 7) % 11,
                mem_used: 10_415_140_044 - (i % 5) * 41_943_040,
                rx_bps: 1_258_291 + (2_936_013 >> (i / 4)),
                ..newest
            })
            .collect();
        window.push(newest);
        window
    }

    /// Pushes that window onto `m` one second apart, ending at the instant the render helpers
    /// use for `now` (`m.started`) — the app's own one-write-site fold, replayed.
    fn seed_load_history(m: &mut DashboardModel) -> Vec<crate::model::HostLoad> {
        let (window, started) = (load_window_fixture(), m.started);
        for (i, load) in window.iter().enumerate() {
            let age = Duration::from_secs((window.len() - 1 - i) as u64);
            m.set_host_load(*load, started.checked_sub(age).unwrap());
        }
        window
    }

    /// Renders the list view of `m` to a `TestBackend` of `w`×`h`, with a fresh
    /// [`TableState`] (the common case). Like every `render_list_buf*` helper it lays the view
    /// out from a copy of `m` stamped with `palette`, as [`Shell::draw`] stamps the model, and
    /// lays the night ground as [`finish_frame`] does, so a 24-bit render is the night board.
    fn render_list_buf(
        m: &DashboardModel,
        w: u16,
        h: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        let mut state = TableState::default();
        render_list_buf_with_state(m, w, h, palette, &mut state)
    }

    /// Like [`render_list_buf`] but threads a caller-provided [`TableState`], mirroring the
    /// drive loop's persistent `shell.table_state` — the lone piece of cross-frame render
    /// state (selection + scroll offset). Lets a test render successive frames (e.g. two
    /// `/`-opens) through the *same* state and prove they carry no first-run divergence.
    fn render_list_buf_with_state(
        m: &DashboardModel,
        w: u16,
        h: u16,
        palette: Palette,
        state: &mut TableState,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use crate::layout::list_view;
        use ratatui::backend::TestBackend;
        let now = m.started;
        let m = &stamped_depth(m, palette);
        let view = list_view(m, now, stock());
        // Mirror the model's selection into ratatui's state each frame, as `draw_list`
        // does, so the `> ` selection marker renders (it rides the reserved column-0
        // gutter). Only the scroll offset persists across frames; the model stays the
        // source of truth for the selection.
        state.select(view.selected);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            // The run state comes from the model, as the prod caller passes it — so a
            // quitting board renders its drain header here too.
            .draw(|frame| {
                render_list(frame, &view, state, m.run_state, palette);
                palette::paint_ground(frame.buffer_mut(), palette);
            })
            .unwrap();
        terminal
    }

    /// A copy of `m` stamped with the depth `palette` paints at, as [`Shell::draw`] stamps it
    /// before the layout runs.
    fn stamped_depth(m: &DashboardModel, palette: Palette) -> DashboardModel {
        let mut m = m.clone();
        m.set_depth(palette);
        m
    }

    #[test]
    fn a_peeked_grouped_members_bar_aligns_under_its_mark() {
        // Observed through the real list render on the adversarial variant (a **grouped**
        // member, whose gutter carries the `├─`/`└─` connector): the peek's `▏` body bar lands
        // under the parent's one-cell mark — so the group guide `│`, the mark, and the bar read
        // as one connected tree down the left edge — while its content still starts under the
        // parent's name. A whole-buffer column scan proves the
        // alignment the gutter math promises, end to end (model → row → gutter → paint).
        use crate::model::{Badge, CardModel, DashboardModel};
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy", "manual", false),
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "web.conf".to_owned();
            card.badge = Badge::Idle; // hold the outline ◇ (the one-cell parked mark)
        }
        // Give the last member (`nightly`, drawn with the `└─` connector) an activity node.
        m.apply_trace(
            "nightly",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "tools/bcx".into(),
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
        // Row 0 is the `web.conf` header; expand it, then peek the last member (select its row
        // and toggle).
        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse);
        while m.selected_card().map(|c| c.name.as_str()) != Some("nightly") {
            m.apply_intent(UiIntent::SelectDown);
        }
        m.apply_intent(UiIntent::ToggleCollapse);
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(usize::from(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        // The member row paints the one-cell ◇ mark, a space, then the name; the peek's body
        // bar (`▏ `) hangs straight under the mark. Scan for the mark and the bar in the real
        // buffer.
        let name_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly"))
            .expect("the member row renders");
        let peek_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("tools/bcx"))
            .expect("the peek row renders");
        let name_x = text_col(buf, name_y, w, "nightly").expect("the member name renders");
        let mark_x = first_glyph_col(buf, name_y, w, Mark::Parked.glyph()).expect("the ◇ renders");
        // The body bar sits under the mark's one cell, which is
        // `name_x − 2` — only the separator space sits between the bar's column and the name,
        // so the content just past the 2-cell `▏ ` bar lands exactly on the name.
        let bar_x = first_glyph_col(buf, peek_y, w, "▏").expect("the body bar renders");
        assert_eq!(
            bar_x,
            mark_x,
            "the body bar descends from the mark (mark col {mark_x}, bar col {bar_x}): {:?} / {:?}",
            row_text(buf, name_y, w),
            row_text(buf, peek_y, w)
        );
        assert_eq!(
            bar_x + TREE_BODY_BAR.width() as u16,
            name_x,
            "the peek content starts under the name (name col {name_x}, bar col {bar_x}): {:?} / {:?}",
            row_text(buf, name_y, w),
            row_text(buf, peek_y, w)
        );
    }

    #[test]
    fn a_peeked_service_renders_the_metadata_rail_end_to_end() {
        // The service-tree third expand level and its metadata rail (ADR-0068/ADR-0070),
        // observed through the real list render: a peeked **closed** Cmd's activity line
        // carries its OUT (`14 ln`), TOOK (`1.2s`), and ST (`✓`) beside the label — the same
        // rail the `o` tree paints, not just the label.
        use crate::model::{CardModel, DashboardModel};
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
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
        m.apply_trace(
            "svc",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "cargo test".into(),
                    detail: String::new(),
                },
                at,
            },
        );
        m.apply_trace(
            "svc",
            TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Ok,
                elapsed_ms: 1_200,
                out: Some(OutSize::Lines(14)),
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse); // peek it
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(usize::from(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let py = (0..h)
            .find(|&y| row_text(buf, y, w).contains("cargo test"))
            .expect("the peek's activity line renders");
        let text = row_text(buf, py, w);
        assert!(
            text.contains("14 ln"),
            "OUT (output size) renders: {text:?}"
        );
        assert!(text.contains("1.2s"), "TOOK (duration) renders: {text:?}");
        assert!(text.contains('✓'), "ST (result glyph) renders: {text:?}");
        // The rail is right-flushed to the list's right edge, not left-packed after the
        // label. The ST glyph lands on the rightmost content column, and a run of blanks
        // separates the left label from the right-flushed rail.
        let st_col = (0..w)
            .filter(|&x| !glyph(buf, x, py).trim().is_empty())
            .max()
            .expect("the peek row has content");
        assert_eq!(
            st_col,
            w - 1,
            "the ST glyph is flush to the right content edge: {text:?}"
        );
        assert!(
            glyph(buf, st_col, py).contains('✓'),
            "the rightmost glyph is ST: {text:?}"
        );
        let label_start = text_col(buf, py, w, "cargo test").expect("the label renders");
        let label_end = label_start + "cargo test".len() as u16 - 1;
        assert!(
            st_col - label_end > 3,
            "a run of blanks separates the left label from the right-flushed rail: {text:?}"
        );
        // The line is the ambient-glance style, dim, and it is not the selected row (the
        // cursor rests on the service above), so it carries no selection bar.
        let look = cell_mod(buf, label_start, py);
        assert!(
            look.contains(Modifier::DIM) && !look.contains(Modifier::REVERSED),
            "the peek line is dim and off the bar: {look:?}"
        );
    }

    /// Seeds the three-service [`multi_service_model`] and gives the **last** service (`charlie`)
    /// a finished run — a `Workflow` container with three closed `Cmd` children (the newest
    /// labelled `LASTLEAF`) — so its expanded peek is a multi-row branch (the workflow ancestor
    /// plus three leaves) whose tail is `LASTLEAF`. Returned selected-on-`charlie` and expanded,
    /// so the caller renders the exact repro: the last service's peek tail sits below the last
    /// selectable row. `set_list_content_width` is left to the render helper's caller.
    fn last_service_peeked_model() -> DashboardModel {
        use crate::model::UiIntent;
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};
        let at = StampTime {
            year: 2026,
            month: 7,
            day: 16,
            hour: 9,
            minute: 0,
            second: 0,
            millis: 0,
        };
        let mut m = multi_service_model();
        let open = |id, parent, kind, label: &str| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind,
                label: label.into(),
                detail: String::new(),
            },
            at,
        };
        let close = |id| TraceEvent::Closed {
            id,
            status: NodeStatus::Ok,
            elapsed_ms: 1_200,
            out: Some(OutSize::Lines(14)),
            cost: None,
            turns: None,
            tokens: None,
        };
        // A `wf greet` container with three `Cmd` leaves, newest (`LASTLEAF`) opened last so it
        // is the branch's tail row.
        m.apply_trace("charlie", open(1, None, NodeKind::Workflow, "greet"));
        for (id, label) in [(2, "leaf-a"), (3, "leaf-b"), (4, "LASTLEAF")] {
            m.apply_trace("charlie", open(id, Some(1), NodeKind::Cmd, label));
        }
        for id in [2, 3, 4, 1] {
            m.apply_trace("charlie", close(id));
        }
        m.select_initial();
        m.apply_intent(UiIntent::SelectLast); // onto `charlie`, the last service
        m.apply_intent(UiIntent::ToggleCollapse); // expand its activity peek
        m
    }

    #[test]
    fn a_last_service_peek_scrolls_its_tail_into_view_only_when_expanded() {
        // Expand the **last** service's peek under a viewport shorter than the list,
        // and the trailing peek row (`LASTLEAF`) is dragged into the drawn body — the list has
        // no scroll of its own, so nothing but the offset bias reveals it — while the selected
        // service stays visible, and the first service scrolls off the top (so the bias really
        // moved). Folded again, the same selected last service biases nothing: the natural
        // top-of-list frame renders. Each viewport leaves 6 body rows under the categorised
        // footer at its width; `charlie` plus its peek (a workflow ancestor and three leaves)
        // is 5 of them, so the expanded list (7 rows) cannot fit. Read through the body band,
        // never the whole buffer: the column-header row and the peek rails outside it carry
        // names too.
        use crate::model::UiIntent;
        // (expanded, w, h, shown, scrolled off)
        for (expanded, w, h, shown, hidden) in [
            (
                true,
                150u16,
                11u16,
                &["LASTLEAF", "charlie"][..],
                Some("alpha"),
            ),
            (false, 120, 13, &["alpha", "bravo", "charlie"][..], None),
        ] {
            let mut m = last_service_peeked_model();
            if !expanded {
                m.apply_intent(UiIntent::ToggleCollapse);
            }
            m.set_list_content_width(usize::from(w));
            let body = body_rows(&m, m.started, w, h).join("\n");
            for name in shown {
                assert!(
                    body.contains(name),
                    "expanded={expanded}: no {name}: {body:?}"
                );
            }
            if let Some(name) = hidden {
                assert!(
                    !body.contains(name),
                    "expanded={expanded}: {name}: {body:?}"
                );
            }
        }
    }

    #[test]
    fn peek_st_span_matches_the_tree_st_span_per_status() {
        // The peek's ST glyph must be the *same* span the tree paints — the shared
        // `status_cell`/`status_style`, not a second colour map. Over an adversarial
        // right-flushed peek string (a width-2 box-bar gutter, a VS15 kind glyph, a label that
        // *itself* embeds a copy of the status glyph, then the OUT/TOOK rail, ending with the
        // status glyph as `rail_line` right-flushes it), for every status × color the last span
        // of `peek_row_spans` equals `status_cell(status, false, false, color)` in content and
        // style — proving green/red-bold/dark-gray-dim and the NO_COLOR bold/dim degradation are
        // exactly the tree's `status_style`, from the one helper.
        for status in [
            NodeStatus::Ok,
            NodeStatus::Failed,
            NodeStatus::Killed,
            NodeStatus::Skipped,
            NodeStatus::Running,
            NodeStatus::Unknown,
        ] {
            let glyph = status_glyph(status, false);
            // The prefix carries an earlier copy of the glyph: a naive first-match split would
            // mis-colour it, so this pins that only the trailing ST glyph is peeled.
            let prefix = format!("▏ ⚙\u{fe0e} git -C $d fetch {glyph} origin …   0 ln  1.9s  ");
            let service = format!("{prefix}{glyph}");
            for palette in [Palette::Plain, Palette::Ansi] {
                let line = peek_row_spans(&service, status, palette);
                // This prefix leads straight with `▏ ` (an empty guide — a top-level/
                // guideless peek), so `peek_prefix_spans` skips the guide branch and returns the
                // single dim run: exactly 2 spans (dim prefix + ST).
                assert_eq!(
                    line.spans.len(),
                    2,
                    "a guideless peek row splits into a dim prefix + the ST cell"
                );
                assert_eq!(
                    line.spans.last().unwrap(),
                    &status_cell(status, false, false, palette),
                    "peek ST span == tree ST span for {status:?} (palette={palette:?})"
                );
                // strip_suffix peeled only the trailing glyph: the in-label copy stays in the dim
                // prefix (not re-hued), and the prefix carries the peek's dim (non-italic) style.
                let first = line.spans.first().unwrap();
                assert_eq!(
                    first.content.as_ref(),
                    prefix.as_str(),
                    "the prefix keeps the whole label (incl. the earlier glyph)"
                );
                assert_eq!(
                    first.style,
                    peek_line_style(false, palette),
                    "the label/OUT/TOOK prefix rides the dim peek style"
                );
            }
        }
    }

    /// A grouped board of two `web.conf` members, `first` and `nightly`, rendered as the tree
    /// with `first` — a **non-last** member, drawn with a `├─` connector so a `│` group guide
    /// continues down its peek rows — selected and peeked. `label` is the activity node it
    /// peeks; `None` leaves it no trace, so the peek is the `empty` placeholder.
    fn grouped_peek_board(first: &str, label: Option<&str>) -> DashboardModel {
        use crate::model::{CardModel, UiIntent};
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed(first, "manual", false),
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "web.conf".to_owned();
            card.badge = Badge::Idle;
        }
        if let Some(label) = label {
            let node = TraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Cmd,
                label: label.into(),
                detail: String::new(),
            };
            m.apply_trace(
                first,
                TraceEvent::Opened {
                    node,
                    at: at_civil(0, 0),
                },
            );
        }
        // The board boots flat (ADR-0066 amendment), so flip it to the tree; the group stamps
        // land after `seed`, so the collapse set is empty.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the `web.conf` header
        m.apply_intent(UiIntent::ToggleCollapse); // expand the group
        while m.selected_card().map(|c| c.name.as_str()) != Some(first) {
            m.apply_intent(UiIntent::SelectDown);
        }
        m.apply_intent(UiIntent::ToggleCollapse); // peek `first`
        m.set_list_content_width(120);
        m
    }

    #[test]
    fn a_grouped_peek_keeps_the_guide_at_full_weight_while_its_body_recedes() {
        // Observed end-to-end: the group guide's column runs unbroken at one full
        // weight — `├` on the peeked member, `│` on its peek row, `└` on the last sibling —
        // while the peek body alone recedes, on both rungs (`DIM` and `recede_style`'s fg)
        // from the one shade knob. The label is deliberately awkward — wide CJK, an emoji and
        // an em dash, under an accented service name — so the recede is read on a double-width
        // glyph's cell too. Under `Plain` the selected member's connector differs from its
        // sibling's only by the row's own REVERSED cue.
        let (w, h) = (120u16, 12u16);
        let m = grouped_peek_board("déploy", Some("🤖 生成 report — tools/bcx --locked"));
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let find = |needle: &str| {
                (0..h)
                    .find(|&y| row_text(buf, y, w).contains(needle))
                    .unwrap_or_else(|| panic!("the {needle:?} row renders"))
            };
            let (member_y, peek_y, sibling_y) = (find("déploy"), find("report"), find("nightly"));
            let line = row_text(buf, peek_y, w);
            let guide_x = first_glyph_col(buf, member_y, w, "├").expect("the `├` connector");
            let look = |x: u16, y: u16| (cell_fg(buf, x, y), cell_mod(buf, x, y));
            assert_eq!(glyph(buf, guide_x, peek_y), "│", "{palette:?}: {line:?}");
            assert_eq!(glyph(buf, guide_x, sibling_y), "└", "{palette:?}");
            assert_eq!(
                look(guide_x, peek_y),
                (Some(Color::Reset), Modifier::empty()),
                "{palette:?}: the guide on the peek row keeps full weight: {line:?}"
            );
            assert_eq!(
                look(guide_x, sibling_y),
                look(guide_x, peek_y),
                "{palette:?}: the sibling connector and the peek guide read one weight"
            );
            assert!(!cell_mod(buf, guide_x, member_y).contains(Modifier::DIM));
            if !palette.on() {
                assert_eq!(
                    cell_mod(buf, guide_x, member_y),
                    cell_mod(buf, guide_x, sibling_y) | Modifier::REVERSED,
                    "the selected row's connector differs only by the selection cue"
                );
            }
            // The body, read at the body bar, on a double-width CJK cell, at the em dash and on
            // the ASCII tail past the wide glyphs: `DIM` always, and under colour the shared
            // recede fg too.
            let recede = recede_style(true, false, palette);
            for g in ["▏", "生", "—", "/", "b"] {
                let x = first_glyph_col(buf, peek_y, w, g)
                    .unwrap_or_else(|| panic!("the peek body's {g:?} renders"));
                let (fg, modifier) = look(x, peek_y);
                assert!(
                    modifier.contains(Modifier::DIM),
                    "{palette:?} {g:?}: {line:?}"
                );
                if palette.on() {
                    assert_eq!(
                        (fg, modifier),
                        (recede.fg, recede.add_modifier),
                        "{palette:?}: the peek body does not recede at {g:?}: {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_empty_peek_is_a_dim_italic_placeholder_under_a_full_weight_guide() {
        // A grouped non-last member with no captured activity shows only the `empty`
        // placeholder, in its deliberate-absence dim+italic, under a `│` guide that reads plain
        // like every other cell of its column. It carries no right-flushed rail (it is not
        // overpainted), so nothing reaches the right content edge.
        let (w, h) = (120u16, 12u16);
        let m = grouped_peek_board("deploy", None);
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let py = (0..h)
            .find(|&y| row_text(buf, y, w).contains("empty"))
            .expect("the empty placeholder renders");
        let text = row_text(buf, py, w);
        let guide_x = first_glyph_col(buf, py, w, "│").expect("the `│` guide renders");
        assert!(
            !cell_mod(buf, guide_x, py).intersects(Modifier::DIM | Modifier::ITALIC),
            "the empty peek's guide recedes: {text:?}"
        );
        let ex = first_glyph_col(buf, py, w, "e").expect("the `e` of empty renders");
        assert!(
            cell_mod(buf, ex, py).contains(Modifier::DIM | Modifier::ITALIC),
            "the `empty` placeholder lost its dim italic: {text:?}"
        );
        let rightmost = (0..w)
            .filter(|&x| !glyph(buf, x, py).trim().is_empty())
            .max()
            .expect("the empty peek row has content");
        assert!(rightmost < 20, "an empty peek carries no rail: {text:?}");
    }

    #[test]
    fn render_tree_paints_connectors_chevrons_and_the_failure_glyph() {
        // In-crate: a real run-tree renders the shared `⊟` chevron (the same
        // const `list_view` uses), a `└─` connector under the root, the workflow kind icon, and
        // the failing command's `✗` status glyph — with the pinned title + footer legend. The
        // failed leaf auto-expands, so its own tagged output renders beneath it
        // behind the dim `▏` body bar — the whole point of the view.
        use crate::logsink::LogLine;
        use crate::model::{CardModel, DashboardModel, UiIntent};
        use afkd_engine::log::LogStream;
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{
            NodeKind, NodeStatus as EngineNodeStatus, OutSize, TraceEvent, TraceNode,
        };
        use ratatui::backend::TestBackend;

        let stamp = StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 0,
            millis: 0,
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let open = |id, parent, kind, label: &str| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind,
                label: label.into(),
                detail: String::new(),
            },
            at: stamp,
        };
        // A `wf greet` root with one failing `false` command child.
        m.apply_trace("svc", open(1, None, NodeKind::Workflow, "greet"));
        m.apply_trace("svc", open(2, Some(1), NodeKind::Cmd, "false"));
        m.apply_log(LogLine {
            service: "svc".into(),
            stream: LogStream::Stderr,
            stamp,
            line: "thread panicked at ConnectionRefused — 接続拒否".into(),
            node: Some(2),
        });
        m.apply_trace(
            "svc",
            TraceEvent::Closed {
                id: 2,
                status: EngineNodeStatus::Failed,
                elapsed_ms: 1,
                out: Some(OutSize::Lines(1)),
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        // Open the run view (svc is boot-selected at row 0) and `Tab` to the tree pane.
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle);
        assert!(m.is_tree_view(), "`o` then `Tab` shows the run tree");
        // Stamp the viewport the follow resolver reads (the shell does this each frame); the
        // frontier is the newest node, so an unstamped (height-1) viewport would scroll the
        // root off.
        m.set_tree_viewport(20);

        let view = treeview::tree_view(&m, 20, stamp, 60).expect("a tree view in the tree mode");
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        terminal
            .draw(|frame| render_tree_pane(frame, &view, frame.area(), Palette::Ansi))
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen = whole_buf(buf, 60, 24);
        assert!(
            screen.contains('⊟'),
            "an expanded chevron renders: {screen}"
        );
        assert!(
            screen.contains(treeview::kind_glyph(NodeKind::Workflow)),
            "the workflow kind icon renders: {screen}"
        );
        assert!(
            screen.contains("└─"),
            "the last-child connector renders: {screen}"
        );
        assert!(
            screen.contains('✗'),
            "the failing node's status glyph renders: {screen}"
        );
        assert!(screen.contains("Tree"), "the pane title renders: {screen}");
        let body_y = (0..24)
            .find(|&y| row_text(buf, y, 60).contains("thread panicked at ConnectionRefused"))
            .unwrap_or_else(|| panic!("the failed leaf's own output renders: {screen}"));
        let bar_x = first_glyph_col(buf, body_y, 60, "▏").expect("the body bar renders");
        assert!(
            cell_mod(buf, bar_x, body_y).contains(Modifier::DIM),
            "the body bar is dim: {screen}"
        );
    }

    /// A fixed civil `now` for the run-tree rail render tests.
    fn tree_stamp() -> StampTime {
        StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 0,
        }
    }

    /// Seeds a one-service model, folds each `(kind, id, parent, label)` node as an `Opened`
    /// then a `Closed` (`Ok`, `elapsed_ms`, `Lines`/cost per kind), opens the run view and presses
    /// `Tab` to reach the **tree** pane (the run view lands on the log, ADR-0076) — the shared
    /// fixture for the metadata-rail render tests.
    fn tree_model(
        nodes: &[(afkd_engine::trace::NodeKind, u64, Option<u64>, &str)],
    ) -> DashboardModel {
        use crate::model::{CardModel, DashboardModel, UiIntent};
        use afkd_engine::trace::{NodeStatus as EngineNodeStatus, OutSize, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        for &(kind, id, parent, label) in nodes {
            m.apply_trace(
                "svc",
                TraceEvent::Opened {
                    node: TraceNode {
                        id,
                        parent,
                        kind,
                        label: label.into(),
                        detail: String::new(),
                    },
                    at: tree_stamp(),
                },
            );
        }
        // Close deepest-id first so a parent closes after its children (Ok all round).
        for &(kind, id, _, _) in nodes.iter().rev() {
            let (out, cost) = match kind {
                afkd_engine::trace::NodeKind::Workflow | afkd_engine::trace::NodeKind::Agent => {
                    (None, Some(0.73))
                }
                _ => (Some(OutSize::Lines(16)), None),
            };
            m.apply_trace(
                "svc",
                TraceEvent::Closed {
                    id,
                    status: EngineNodeStatus::Ok,
                    elapsed_ms: 47_200,
                    out,
                    cost,
                    turns: None,
                    tokens: None,
                },
            );
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        m
    }

    /// Renders the run-tree view of `m` to a `TestBackend` of `w`×`h` at the fixed
    /// [`tree_stamp`] `now`, mirroring [`Shell::draw_tree`]'s hand-off into `tree_view`.
    fn render_tree_buf(
        m: &DashboardModel,
        w: u16,
        h: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use ratatui::backend::TestBackend;
        // Mirror `draw_tree`'s per-frame viewport stamp so the follow resolver reads the
        // same height the window slices to (production stamps `set_tree_viewport` before
        // `tree_view`; without it a `Following` tree resolves against a `1`-row viewport
        // and jumps to the frontier).
        let mut m = m.clone();
        m.set_tree_viewport(h as usize);
        // Reserve the 1-col scrollbar gutter exactly as `draw_tree`, so the pure layer
        // budgets the rail/label against the same reduced width the render draws into.
        let view = treeview::tree_view(&m, h as usize, tree_stamp(), pane_content_width(w))
            .expect("a tree view");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        // Render the tree **pane** full-frame, focused — the pane title band is `TITLE_ROWS`
        // tall (label + spacer), so the body still starts at y=2 like a full-screen tree.
        terminal
            .draw(|frame| render_tree_pane(frame, &view, frame.area(), palette))
            .unwrap();
        terminal
    }

    /// The rightmost column of row `y` holding `g`, or `None` — used to prove the rail's
    /// `ST` glyph lands on the same screen column at every depth.
    fn glyph_col(buf: &ratatui::buffer::Buffer, y: u16, w: u16, g: &str) -> Option<u16> {
        (0..w).rev().find(|&x| glyph(buf, x, y) == g)
    }

    #[test]
    fn the_rail_st_holds_the_content_edge_on_every_row() {
        // The rail is right-flushed, so the `✓` ST glyph lands on the same
        // content column — one in from `w - 1`, the always-reserved scrollbar gutter — on
        // every body row: at depth 1 and depth 5, on every kind's row (the width-2 `🤖`/`🔒`
        // and the VS15-forced width-1 `⚙`/`✎`, so measured == painted for all), under a
        // 200-char label that elides with `…` and never overruns the `16 ln` OUT and `47.2s`
        // TOOK beside it, and whether the gutter paints (h=8, the tree overflows) or not
        // (h=24, it fits).
        use afkd_engine::trace::NodeKind::{Agent, Cmd, Fs, Sandbox, Workflow};
        let long = "x".repeat(200);
        let m = tree_model(&[
            (Workflow, 1, None, "root"),
            (Cmd, 2, Some(1), "d1"),
            (Cmd, 3, Some(2), "d2"),
            (Cmd, 4, Some(3), "d3"),
            (Cmd, 5, Some(4), "d4"),
            (Cmd, 6, Some(5), &long),
            (Agent, 7, Some(1), "agent"),
            (Cmd, 8, Some(1), "cmd"),
            (Fs, 9, Some(1), "fs"),
            (Sandbox, 10, Some(1), "sandbox"),
        ]);
        let w = 80u16;
        let ok = status_glyph(NodeStatus::Ok, false);
        for (h, overflows) in [(24u16, false), (8, true)] {
            let term = render_tree_buf(&m, w, h, Palette::Ansi);
            let buf = term.backend().buffer();
            let body: Vec<u16> = (2..h)
                .filter(|&y| !row_text(buf, y, w).trim().is_empty())
                .collect();
            assert_eq!(
                body.len(),
                usize::from(h - 2).min(10),
                "h={h}: the body rows"
            );
            for &y in &body {
                assert_eq!(
                    glyph_col(buf, y, w, ok),
                    Some(w - 2),
                    "h={h}: ST leaves the content edge on row {y}: {:?}",
                    row_text(buf, y, w)
                );
            }
            assert_eq!(
                (2..h).any(|y| matches!(glyph(buf, w - 1, y).as_str(), "█" | "░")),
                overflows,
                "h={h}: the gutter paints exactly when the tree overflows"
            );
            let elided = body
                .iter()
                .map(|&y| row_text(buf, y, w))
                .find(|row| row.contains('…'))
                .expect("the long label elides");
            assert!(
                elided.contains("16 ln") && elided.contains("47.2s"),
                "h={h}: the long label overran its rail: {elided:?}"
            );
        }
    }

    /// The style `Modifier` at `(x, y)` in a render buffer — twin of [`cell_fg`], reading
    /// weight (`BOLD`/`DIM`) so the selection tests can prove the band moves by brightness.
    fn cell_mod(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> Modifier {
        buf.cell((x, y))
            .map_or_else(Modifier::empty, |c| c.modifier)
    }

    /// The first column of row `y` whose glyph equals `g`, or `None` — a leftward twin of
    /// [`glyph_col`], used to land on a rail cell's own column (e.g. `$` for OUT).
    fn first_glyph_col(buf: &ratatui::buffer::Buffer, y: u16, w: u16, g: &str) -> Option<u16> {
        (0..w).find(|&x| glyph(buf, x, y) == g)
    }

    /// The starting column of the (ASCII, single-width) text `needle` on row `y`, or `None`
    /// — the leftmost `x` whose consecutive cells spell it. Used to land on a label (`root`)
    /// or a rail cell (`$0.73`, `47.2s`) by content rather than a fragile column guess.
    fn text_col(buf: &ratatui::buffer::Buffer, y: u16, w: u16, needle: &str) -> Option<u16> {
        let want: Vec<String> = needle.chars().map(|c| c.to_string()).collect();
        (0..w).find(|&x| {
            want.iter()
                .enumerate()
                .all(|(i, c)| glyph(buf, x + i as u16, y) == *c)
        })
    }

    #[test]
    fn the_selected_tree_row_brightens_its_whole_rail() {
        // Moving the cursor moves the whole highlight. On the selected row the label
        // and its rail — OUT (`$`, the root's cost), TOOK (`47.2s`) and ST (`✓`) — are BOLD and
        // never DIM: under colour OUT/TOOK share the label's fg and ST keeps its Green hue,
        // and under NO_COLOR all of them read by weight alone, with no fg. Every unselected
        // row's label is default and its rail dim, so no row ever shows a bright label over a
        // dim rail. The band follows the cursor from the root (y=2) to the child (y=3).
        use crate::model::UiIntent;
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let (w, h) = (80u16, 24u16);
        let ok = status_glyph(NodeStatus::Ok, false);
        for palette in [Palette::Ansi, Palette::Plain] {
            let mut m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
            for (frame, sel_y) in [(0u16, 2u16), (1, 3)] {
                if frame == 1 {
                    m.apply_intent(UiIntent::TreeCursorDown);
                }
                let term = render_tree_buf(&m, w, h, palette);
                let buf = term.backend().buffer();
                for (y, label) in [(2u16, "root"), (3, "step")] {
                    let at = format!("{palette:?} frame {frame} row {y}");
                    let label_x = text_col(buf, y, w, label).expect("a label");
                    let st_x = glyph_col(buf, y, w, ok).expect("an ST");
                    // The always-present TOOK `47.2s` is the rail probe; a Cmd leaf has no `$`.
                    let took_x = first_glyph_col(buf, y, w, "4").expect("a TOOK on the rail");
                    let out_x = first_glyph_col(buf, y, w, "$");
                    assert_eq!(
                        out_x.is_some(),
                        y == 2,
                        "{at}: only the root carries a cost"
                    );
                    let rail: Vec<(&str, u16)> = [("TOOK", Some(took_x)), ("OUT", out_x)]
                        .into_iter()
                        .filter_map(|(name, x)| Some((name, x?)))
                        .collect();
                    let label_bright = cell_mod(buf, label_x, y).contains(Modifier::BOLD);
                    assert!(
                        !(label_bright && cell_mod(buf, took_x, y).contains(Modifier::DIM)),
                        "{at}: a bright label sits over a dim rail"
                    );
                    if y != sel_y {
                        assert!(!label_bright, "{at}: an unselected label is bold");
                        for x in [took_x, st_x] {
                            assert!(cell_mod(buf, x, y).contains(Modifier::DIM), "{at}: {x}");
                        }
                        continue;
                    }
                    assert!(label_bright, "{at}: the selected label is not bold");
                    for (name, x) in rail.iter().copied().chain([("ST", st_x)]) {
                        let look = cell_mod(buf, x, y);
                        assert!(
                            look.contains(Modifier::BOLD) && !look.contains(Modifier::DIM),
                            "{at}: the selected {name} cell is not bright: {look:?}"
                        );
                    }
                    let st_fg = cell_fg(buf, st_x, y);
                    if palette.on() {
                        assert_eq!(st_fg, Some(Color::Green), "{at}: ST keeps its hue");
                        for (name, x) in rail {
                            assert_eq!(
                                cell_fg(buf, x, y),
                                cell_fg(buf, label_x, y),
                                "{at}: the selected {name} cell is not the label's fg"
                            );
                        }
                    } else {
                        for (name, x) in rail.into_iter().chain([("ST", st_x)]) {
                            assert_eq!(cell_fg(buf, x, y), Some(Color::Reset), "{at}: {name}");
                        }
                    }
                }
            }
        }
    }

    /// Like [`render_list_buf`] but renders at a caller-chosen `now` (rather than
    /// `m.started`), so a test can prove the `now`-fed cells (elapsed/uptime) hold across
    /// two draws at the same instant and move across two draws at different instants — the
    /// clock-pin freeze proof.
    fn render_list_buf_at(
        m: &DashboardModel,
        now: Instant,
        w: u16,
        h: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use crate::layout::list_view;
        use ratatui::backend::TestBackend;
        let m = &stamped_depth(m, palette);
        let view = list_view(m, now, stock());
        let mut state = TableState::default();
        state.select(view.selected);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| {
                render_list(frame, &view, &mut state, m.run_state, palette);
                palette::paint_ground(frame.buffer_mut(), palette);
            })
            .unwrap();
        terminal
    }

    /// A sample [`LogView`] with `body` lines and no scrollbar, for the render tests.
    fn sample_log_view() -> LogView {
        LogView {
            lines: vec!["alpha".to_owned(), "beta".to_owned()],
            scrollbar: None,
            scope: None,
        }
    }

    /// A sample [`InfoView`] for the render tests: two sections so the header/spacer draw is
    /// exercised. Labels stay lowercase here (a raw render fixture, not the pure label
    /// contract) — the Title-case guard lives on the real `info_view` in `infoview.rs`.
    fn sample_info_view() -> InfoView {
        use crate::infoview::Section;
        InfoView {
            title: "afkd › svc · idle".to_owned(),
            // No `About` band by default — the band-specific tests clone this and set it,
            // so every existing render assertion keeps its unshifted row numbers.
            about: None,
            sections: vec![
                Section {
                    header: "Identity".to_owned(),
                    rows: vec![InfoRow::Field(("state".to_owned(), "idle".to_owned()))],
                },
                Section {
                    header: "Usage".to_owned(),
                    rows: vec![InfoRow::Field(("runs".to_owned(), "3".to_owned()))],
                },
            ],
            state_badge: Badge::Idle,
            footer: vec![Hint::key("i/Esc", "back"), Hint::key("q", "quit")],
        }
    }

    #[test]
    fn every_view_pins_its_title_band_and_draws_no_outer_frame() {
        // The base screens draw no outer `Borders::ALL` frame: each view's title pins to row 0,
        // and one blank spacer sits **directly above the body**, so the dense chrome and the
        // body's first row never read as one flush block. In the log, info and tree views that
        // is row 1, with the body at row 2; the **list** alone carries one extra chrome row,
        // the host-load strip (ADR-0080), so it reads title · strip · spacer · column headers.
        // Wide enough that the selected-service footer takes its column grid, so the list's
        // footer band *is* the grid, pinned to the bottom.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        use ratatui::backend::TestBackend;
        let (w, h) = (130u16, 24u16);

        // The list carries a fresh sample and the stamped pane width, so row 1 really is drawn
        // chrome: asserting its *presence* keeps the spacer leg load-bearing, since a bare
        // re-index would pass on an all-blank band.
        let mut m = one_service_model();
        seed_load_history(&mut m);
        m.set_list_content_width(usize::from(w));
        let list = render_list_buf(&m, w, h, Palette::Plain);
        let buf = list.backend().buffer();
        let row0 = row_text(buf, 0, w);
        assert!(
            row0.starts_with(HEADER_PREFIX.trim_end()),
            "the header pins to row 0 at col 0: {row0:?}"
        );
        let strip = row_text(buf, 1, w);
        assert!(
            strip.starts_with(layout::LOAD_CPU_LABEL) && strip.contains('%'),
            "row 1 is the host-load strip, not a blank: {strip:?}",
        );
        assert_eq!(row_text(buf, 2, w).trim(), "", "row 2 is the list's spacer");
        let hdr = row_text(buf, 3, w);
        assert!(
            hdr.contains("Service") && hdr.contains("Trigger"),
            "row 3 is the column-header row: {hdr:?}",
        );
        // The footer band is flush to column 0 and pinned to the bottom: its top row opens on
        // the **first live key's** leading glyph (read off the view's own hints, so a keymap
        // change moves the assertion), and the terminal's last row is the footer's bottom
        // line, verbatim (read off `list_footer_lines`, so a fit change cannot make this
        // vacuous).
        let footer = list_view(&stamped_depth(&m, Palette::Plain), m.started, stock()).footer;
        let footer_lines = list_footer_lines(&footer, w, h, Palette::Plain);
        let first_key = footer
            .hints()
            .iter()
            .find_map(|h| match h {
                Hint::Key { keys, .. } => keys.chars().next(),
                _ => None,
            })
            .expect("the footer advertises at least one key");
        assert_eq!(
            glyph(buf, 0, h - footer_lines.len() as u16),
            first_key.to_string(),
            "the footer pins to the bottom band at col 0, first key first"
        );
        let bottom = footer_lines
            .last()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .expect("a footer row");
        assert_eq!(row_text(buf, h - 1, w).trim_end(), bottom, "the last row");
        // No `>` cursor marker anywhere: selection is carried by the row's bar alone, which
        // reaches column 0 (REVERSED under `Plain`) without displacing the content.
        assert!(
            !(0..h).any(|y| (0..w).any(|x| glyph(buf, x, y) == ">")),
            "no selection marker `>` is drawn on the frame"
        );
        let sy = (0..h)
            .find(|&y| row_text(buf, y, w).contains("svc"))
            .expect("the `svc` service row renders");
        assert_eq!(
            (0..w).find(|&x| glyph(buf, x, sy) != " "),
            Some(0),
            "the selected row's content starts at column 0"
        );
        assert!(
            cell_mod(buf, 0, sy).contains(Modifier::REVERSED),
            "the selection bar reaches column 0"
        );
        assert!(!edges_have_box_glyph(buf, w, h), "the list draws no frame");
        // The run-state dot keeps its accent in the pinned title: every prefix glyph is
        // width-1, so `chars().count()` is the dot's column.
        let ansi = render_list_buf(&m, w, h, Palette::Ansi);
        let dot = (HEADER_PREFIX.chars().count() as u16, 0);
        assert_eq!(ansi.backend().buffer().cell(dot).unwrap().fg, Color::Green);

        // The other views: (view, rendered, the title on row 0, the first body row on row 2).
        // The tree's own connectors are box glyphs at its left edge, so its frame check reads
        // the top and bottom rows and the right edge only.
        let log = sample_log_view();
        let mut log_term = Terminal::new(TestBackend::new(w, h)).unwrap();
        log_term
            .draw(|frame| render_log_pane(frame, &log, frame.area()))
            .unwrap();
        let info = sample_info_view();
        let mut info_term = Terminal::new(TestBackend::new(w, h)).unwrap();
        info_term
            .draw(|frame| render_info(frame, &info, Palette::Plain))
            .unwrap();
        let tree = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let tree_term = render_tree_buf(&tree, w, h, Palette::Plain);
        for (view, term, title, body) in [
            ("log", &log_term, "Log", "alpha"),
            ("info", &info_term, info.title.as_str(), "Identity"),
            ("tree", &tree_term, "Tree", "root"),
        ] {
            let buf = term.backend().buffer();
            assert!(
                row_text(buf, 0, w).contains(title),
                "{view}: row 0 is the title"
            );
            assert_eq!(
                row_text(buf, 1, w).trim(),
                "",
                "{view}: row 1 is the spacer"
            );
            assert!(
                row_text(buf, 2, w).contains(body),
                "{view}: row 2 is the body: {:?}",
                row_text(buf, 2, w)
            );
            let framed = if view == "tree" {
                (0..w)
                    .any(|x| is_box_glyph(&glyph(buf, x, 0)) || is_box_glyph(&glyph(buf, x, h - 1)))
                    || (0..h).any(|y| is_box_glyph(&glyph(buf, w - 1, y)))
            } else {
                edges_have_box_glyph(buf, w, h)
            };
            assert!(!framed, "{view}: no outer frame");
        }
    }

    /// The `(x, y)` where the ASCII `name` starts in a render buffer — the leftmost column of
    /// the row whose consecutive cells spell `name` (each ASCII glyph is one cell). Scans body
    /// rows only (excludes the last row — the pinned footer band, whose hint labels are not a
    /// row's identity, so a coordinate read there would not be a row's).
    fn name_start(
        t: &Terminal<ratatui::backend::TestBackend>,
        w: u16,
        h: u16,
        name: &str,
    ) -> Option<(u16, u16)> {
        let buf = t.backend().buffer();
        (0..h - 1)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .find(|&(x, y)| {
                name.chars()
                    .enumerate()
                    .all(|(i, ch)| glyph(buf, x + i as u16, y) == ch.to_string())
            })
    }

    /// The column of the first cell in row `y` whose glyph is `g` (`None` if absent). A
    /// double-width emoji occupies one cell for its glyph and a padded space in the next, so a
    /// column derived from a neighbouring glyph has to add that glyph's *measured* width.
    fn col_in_row(
        t: &Terminal<ratatui::backend::TestBackend>,
        w: u16,
        y: u16,
        g: &str,
    ) -> Option<u16> {
        let buf = t.backend().buffer();
        (0..w).find(|&x| glyph(buf, x, y) == g)
    }

    #[test]
    fn a_reconcile_marker_rides_against_the_name_on_every_palette() {
        // An orphan's 🪦 and a stale service's 🕸️ sit hard against the name, one
        // separator right of the run-state mark, which they never mask: an idle row keeps
        // its ◇, an orphan that is also executing its ◆, a stale one that crashed its
        // troubled ◇. The marker's column is the mark's *measured* width plus the separating space,
        // derived from the glyphs rather than typed. Nothing is reserved for an absent marker,
        // so the marked names sit exactly one marker width right of the normal one, and no
        // retired `!`/`*` sigil or spelled-out word tag appears on a service row. The shapes
        // carry it all, so it holds with colour off too.
        use crate::layout::{ORPHAN_MARKER, STALE_MARKER};
        use crate::model::{CardModel, DashboardModel};
        use unicode_width::UnicodeWidthStr;
        let (width, height) = (120u16, 24u16);
        // (name, orphan, stale, badge, executing, the mark, the marker)
        let rows = [
            (
                "afkd_selfdev",
                true,
                false,
                Badge::Idle,
                false,
                Mark::Parked.glyph(),
                Some(ORPHAN_MARKER),
            ),
            (
                "lunchbox_dev",
                false,
                true,
                Badge::Idle,
                false,
                Mark::Parked.glyph(),
                Some(STALE_MARKER),
            ),
            (
                "afkd_selfupdate",
                false,
                false,
                Badge::Idle,
                false,
                Mark::Parked.glyph(),
                None,
            ),
            (
                "afkd_grooming",
                true,
                false,
                Badge::Busy,
                true,
                Mark::Executing.glyph(),
                Some(ORPHAN_MARKER),
            ),
            (
                "lunchbox_ship",
                false,
                true,
                Badge::Crashed,
                false,
                Mark::Troubled.glyph(),
                Some(STALE_MARKER),
            ),
        ];
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            rows.iter()
                .map(|r| CardModel::seed(r.0, "kanban", false))
                .collect(),
        );
        for (card, &(_, orphan, stale, badge, executing, ..)) in m.cards.iter_mut().zip(&rows) {
            // The seed would arm it `Starting`, so stamp the row's own state.
            (card.orphan, card.stale, card.badge) = (orphan, stale, badge);
            if executing {
                card.in_flight_since = Some(m.started);
            }
        }
        let shift = u16::try_from(ORPHAN_MARKER.width()).unwrap();
        for palette in [Palette::Ansi, Palette::Plain] {
            let term = render_list_buf(&m, width, height, palette);
            let buf = term.backend().buffer();
            let normal_x = name_start(&term, width, height, "afkd_selfupdate")
                .expect("normal")
                .0;
            for &(name, .., mark, marker) in &rows {
                let at = format!("{name} ({palette:?})");
                let (x, y) = name_start(&term, width, height, name).expect("the row renders");
                let mark_x = col_in_row(&term, width, y, mark).expect("the mark is never masked");
                let marker_x = [ORPHAN_MARKER, STALE_MARKER]
                    .into_iter()
                    .find_map(|g| col_in_row(&term, width, y, g).map(|x| (g, x)));
                let gap = u16::try_from(mark.width()).unwrap() + 1;
                assert_eq!(
                    marker_x,
                    marker.map(|g| (g, mark_x + gap)),
                    "{at}: the marker"
                );
                let want_x = normal_x + if marker.is_some() { shift } else { 0 };
                assert_eq!(x, want_x, "{at}: the name's column");
                let row = row_text(buf, y, width);
                assert!(
                    !row.contains(['!', '*']) && !row.contains("orphan") && !row.contains("stale"),
                    "{at}: a sigil or word tag on the row: {row:?}"
                );
            }
        }
    }

    #[test]
    fn the_header_prefix_names_the_daemon_and_a_skewed_client() {
        // `afk top` stamps the daemon's wire version onto the model, and the header prefix
        // reads that, not the client binary's `CARGO_PKG_VERSION`. With no skew (a local run,
        // or a matched `afk top`) the header is the plain `afkd <ver>` prefix with no `top`
        // segment. On skew the daemon token stays the unlabeled leading `afkd <daemon>` and
        // the client build follows as `top <client>`, the rendering binary's own compile-time
        // version, below and above it alike. The `top` segment is dim with no status fg, so a
        // few-patches-apart client does not read as an alarm, and under NO_COLOR it is plain,
        // legible text like the rest of the header.
        let (w, h) = (120u16, 24u16);
        let client = env!("CARGO_PKG_VERSION");
        for daemon in [client, "9.9.9", "0.0.1"] {
            let mut m = one_service_model();
            m.version = daemon.to_owned();
            for palette in [Palette::Ansi, Palette::Plain] {
                let terminal = render_list_buf(&m, w, h, palette);
                let buf = terminal.backend().buffer();
                let row0 = row_text(buf, 0, w);
                if daemon == client {
                    assert!(row0.starts_with(HEADER_PREFIX), "{row0:?}");
                    assert!(!row0.contains(" top "), "no skew segment: {row0:?}");
                    continue;
                }
                assert!(
                    row0.starts_with(&format!("afkd {daemon} · top {client} · ")),
                    "daemon token first, then the client build: {row0:?}"
                );
                let top = row0.find("top ").expect("the skew segment") as u16;
                let cell = buf.cell((top, 0)).expect("cell in bounds");
                assert_eq!(
                    (cell.fg, cell.modifier.contains(Modifier::DIM)),
                    (Color::Reset, palette.on()),
                    "{daemon} ({palette:?}): the skew segment's look"
                );
            }
        }
    }

    /// A realistic run for the split-header render tests: three services with one crashed
    /// (`2 up · 1 down`), M-scale tokens and a nonzero cost, and a caller-chosen `target`
    /// (`None` = the hidden default socket, `Some(addr)` = a named remote endpoint). The
    /// seeded target is **overwritten** by the parameter on the next line, so `None` really
    /// is `None` at render time — no seed literal can put a target on the header.
    fn split_header_model(target: Option<String>) -> DashboardModel {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            // The real default local socket, full path (ADR-0060 §4 as amended by
            // ADR-0075) — the shape the hide is a claim about.
            "/home/u/.local/state/afkd/sock",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "manual", false),
                CardModel::seed("nightly_docs", "interval·1h", false),
                CardModel::seed("watcher", "manual", false),
            ],
        );
        m.target = target;
        m.apply(
            ServiceEvent::Crashed {
                service: "watcher".into(),
                reason: "on_start faulted".into(),
                poisoned: false,
            },
            m.started,
        );
        m.apply(
            ServiceEvent::AgentFinished {
                service: "deploy_stage".into(),
                turns: Some(3),
                tokens: Some(15_800_000),
                cost: Some(25.33),
            },
            m.started,
        );
        m
    }

    #[test]
    fn the_split_header_names_only_a_target_worth_naming() {
        // The default local socket carries no information, so it never appears: the health
        // tally (`2 up · 1 down`) sits in the left cluster, and the telemetry cluster
        // (`tok`/`cost`) right-flushes past a measured pad. A remote `afk top` target labels
        // which daemon the header watches, so it renders as the last telemetry segment, on
        // the pane edge. The socket row is the falsifiability pair: fed the *same* default
        // path, both hide-needles fire, so the hidden row's negative is a claim about the hide
        // and not about needles that could never match. The *behavioural* hide (the `Uds` →
        // `None` reset) is `app`'s `seed_from_snapshot_carries_every_card_field`, and its
        // end-to-end witness is `e2e_top`'s split-header test against a real client target.
        let (w, h) = (100u16, 24u16);
        let socket = "/home/u/.local/state/afkd/sock";
        // (target, the trailing segment, the needles that must fire)
        for (target, trailing, needles_fire) in [
            (None, "15.8M tok · $25.33", false),
            (
                Some("198.51.100.4:7777"),
                "$25.33 · 198.51.100.4:7777",
                false,
            ),
            (Some(socket), socket, true),
        ] {
            let m = split_header_model(target.map(String::from));
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            let row0 = row_text(terminal.backend().buffer(), 0, w);
            assert_eq!(
                row0.contains("state/afkd") && row0.contains("sock"),
                needles_fire,
                "{target:?}: the socket needles: {row0:?}"
            );
            assert!(row0.starts_with(HEADER_PREFIX), "{target:?}: {row0:?}");
            assert!(
                row0.contains("2 up · 1 down"),
                "{target:?}: the tally: {row0:?}"
            );
            assert!(
                row0.trim_end().ends_with(trailing),
                "{target:?}: the right cluster's trailing segment: {row0:?}"
            );
            if target.is_none() {
                assert!(
                    row0.contains("down   "),
                    "a measured pad separates the clusters: {row0:?}"
                );
            }
        }
    }

    #[test]
    fn flat_rows_flush_to_column_zero_while_grouped_keeps_the_lead_in() {
        // The flat overview draws no group header, so it reserves no column for one: every
        // service row opens on its own mark at column 0 — the column the `Service` header's `S`
        // occupies — while the *grouped* tree keeps the chevron lead-in that aligns an
        // un-namespaced service with the group icons (ADR-0066). Both halves in one test, over
        // one fixture, so a later "unify the two views" fails loudly whichever way it goes.
        //
        // `namespaced_fixture` is the adversarial board: two grouped services (one of them
        // nested two levels), plus a bare, **orphan-marked** service whose name is wide-CJK, so
        // the row that pays the most for a lead-in is the one measured.
        use crate::layout::{card_mark, RowKind, TREE_CHEVRON_EXPANDED, TREE_TOP_LEVEL_INDENT};
        use crate::model::UiIntent;
        use unicode_width::UnicodeWidthStr;
        let h = 14u16;
        let mut m = namespaced_fixture();
        m.select_initial();

        // The first non-blank column of the first row spelling `needle`, and the glyph there.
        // Rows are located by **name**, never by arithmetic on `y`: a title-band change moves
        // the assertion instead of breaking it, and a failure names which service missed.
        let origin = |buf: &ratatui::buffer::Buffer, w: u16, needle: &str| -> (u16, String) {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(needle))
                .unwrap_or_else(|| panic!("the `{needle}` row renders at {w} cols"));
            let x = (0..w)
                .find(|&x| glyph(buf, x, y) != " ")
                .unwrap_or_else(|| panic!("the `{needle}` row has content at {w} cols"));
            (x, glyph(buf, x, y))
        };

        // Flat, at every rung of the shed ladder — the honest reading of "every rendered width",
        // since below 30 cols every `Length` clips together by design (`service_col_width`).
        // The needles are prefixes the narrowest rung's clip cannot eat.
        let view = list_view(&m, m.started, stock());
        assert_eq!(
            view.rows
                .iter()
                .filter(|r| matches!(r.kind, RowKind::Service { .. }))
                .count(),
            3,
            "the flat board is three service rows — no header, no peek",
        );
        assert!(
            view.rows
                .iter()
                .all(|r| matches!(r.kind, RowKind::Service { .. })),
            "nothing but service rows renders flat",
        );
        for w in [40u16, shed_rung(2), shed_rung(1), shed_rung(0), 120] {
            let terminal = render_list_buf_at(&m, m.started, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            assert_eq!(
                header_x(buf, w, "Service"),
                Some(0),
                "the `Service` header starts at column 0 at {w} cols",
            );
            for (needle, name) in [
                ("lunchbox.d", "lunchbox.digest"),
                ("promo.d", "promo.develop"),
                ("harbour", "harbour.夜間_backup"),
            ] {
                let (x, painted) = origin(buf, w, needle);
                assert_eq!(x, 0, "the `{name}` row opens at column 0 at {w} cols");
                // …and what it opens *on* is that row's own mark, read off the model's row
                // rather than typed in — the buffer tied to what `list_view` composed.
                let row = view
                    .rows
                    .iter()
                    .find(|r| r.name == name)
                    .expect("the fixture's row");
                assert_eq!(
                    painted,
                    row.service.chars().next().unwrap().to_string(),
                    "the `{name}` row's column 0 carries its mark at {w} cols: {:?}",
                    row.service,
                );
            }
        }

        // The flat frame at the top rung, held for the round-trip comparison below, and the
        // cursor's identity while flat.
        let w = 90u16;
        let flat = render_list_buf_at(&m, m.started, w, h, Palette::Plain);
        let before = m.selected_card().map(|c| c.name.clone());

        // Grouped (`v`): the same fixture, the same widths' top rung — the tree's geometry is
        // untouched. A group header and a member row open at column 0 on their own structure
        // (chevron / connector), and the un-namespaced peer row steps in by the lead-in so its
        // mark shares the group-icon column.
        m.apply_intent(UiIntent::ViewToggle);
        let terminal = render_list_buf_at(&m, m.started, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let hdr = (0..h)
            .find(|&y| {
                let row = row_text(buf, y, w);
                row.contains("lunchbox") && row.contains(TREE_CHEVRON_EXPANDED)
            })
            .expect("the `lunchbox` group header renders");
        assert_eq!(
            (
                (0..w).find(|&x| glyph(buf, x, hdr) != " "),
                glyph(buf, 0, hdr)
            ),
            (Some(0), TREE_CHEVRON_EXPANDED.to_owned()),
            "the group header opens on its chevron at column 0: {:?}",
            row_text(buf, hdr, w),
        );
        let (member_x, member) = origin(buf, w, "digest");
        assert_eq!(
            member_x, 0,
            "a member row opens at column 0 on its connector"
        );
        assert!(
            ['├', '└'].map(String::from).contains(&member),
            "…and that glyph is a tree connector: {member:?}",
        );
        let (peer_x, peer) = origin(buf, w, "harbour");
        assert_eq!(
            peer_x as usize,
            UnicodeWidthStr::width(TREE_TOP_LEVEL_INDENT),
            "the un-namespaced peer row keeps the chevron lead-in",
        );
        assert_eq!(
            peer,
            card_mark(&m.cards[2]).glyph().to_owned(),
            "…and carries its mark there, in the group-icon column",
        );

        // A `v` round trip returns the flat board byte- *and* style-identical, cursor included.
        m.apply_intent(UiIntent::ViewToggle);
        let back = render_list_buf_at(&m, m.started, w, h, Palette::Plain);
        assert_eq!(
            flat.backend().buffer(),
            back.backend().buffer(),
            "a `v` round trip repaints the flat frame exactly",
        );
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            before,
            "the selection rides the round trip",
        );

        // A filter matching nothing drops the resolved selection to `None`; the bar is a
        // style, not a width, so the `Service` column still starts flush at column 0.
        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert!(m.selected_card().is_none(), "`zzz` matches no service");
        let empty = render_list_buf_at(&m, m.started, w, h, Palette::Plain);
        assert_eq!(
            header_x(empty.backend().buffer(), w, "Service"),
            Some(0),
            "an empty-match filter never shifts `Service`",
        );
    }

    #[test]
    fn the_first_filter_open_shows_every_row_and_matches_an_esc_reopen() {
        // The first `/` open shows the FULL list and renders byte-for-byte identically to a
        // `/` reopened after an `Esc`. ONE `TableState` — the drive loop's lone cross-frame
        // render state (selection + scroll offset) — is threaded through both opens, so a
        // first-run scroll/selection carry would surface as a divergence here.
        use crate::model::UiIntent;
        let (w, h) = (100u16, 24u16);
        let mut state = TableState::default();
        let mut m = multi_service_model();
        m.apply_intent(UiIntent::FilterBegin);
        let first = render_list_buf_with_state(&m, w, h, Palette::Plain, &mut state);
        let text = whole_buf(first.backend().buffer(), w, h);
        for name in ["alpha", "bravo", "charlie"] {
            assert!(text.contains(name), "first open shows `{name}`: {text:?}");
        }
        m.apply_intent(UiIntent::FilterClear);
        m.apply_intent(UiIntent::FilterBegin);
        let reopened = render_list_buf_with_state(&m, w, h, Palette::Plain, &mut state);
        assert_eq!(
            first.backend().buffer(),
            reopened.backend().buffer(),
            "the first `/` open renders identically to a `/` opened after an `Esc`"
        );
    }

    #[test]
    fn the_list_band_carries_the_load_strip_over_a_blank_spacer() {
        // The strip lands on row 1 of the list's band, the blank spacer keeps its place
        // directly above the body, and the column headers sit below the spacer.
        // Rendered through the real `render_list` on a model carrying a fresh, realistic
        // window and the pane width the drive loop stamps — four trend lanes filling the pane
        // from its first cell, each one hard against the number it produced.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        seed_load_history(&mut m);
        m.set_list_content_width(usize::from(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        assert!(row_text(buf, 0, w).contains("afkd"), "row 0 is the title");
        assert!(
            !row_text(buf, 1, w).starts_with(' '),
            "the strip starts where the title and the rows do, at column 0: {:?}",
            row_text(buf, 1, w),
        );
        // The buffer row is `w` cells wide whatever the strip draws, so the comparison is
        // against the trimmed row: the one cell four equal lanes cannot divide goes undrawn on
        // the right, where it is the pane's own background.
        assert_eq!(
            row_text(buf, 1, w).trim_end(),
            "CPU ▂▃▃▂▃▃▃▃▃▃▃▂▃  38% · Mem ▅▅▅▅▅▅▅▅▅▅▅▅▅ 9.7G/16G · Net ↓▅▅▅▅▅▅▅▅▅▅▅▅ 1.2M/s ↑▁▁▁▁▁▁▁▁▁▁▁▁  88k/s",
            "row 1 is the host-load strip",
        );
        assert_eq!(
            row_text(buf, 2, w).trim(),
            "",
            "row 2 is the blank spacer: {:?}",
            row_text(buf, 2, w),
        );
        assert!(
            header_line(buf, w).contains("Service"),
            "the column headers moved down to row {LIST_TITLE_ROWS}: {:?}",
            header_line(buf, w),
        );
        // With no sample the band is still three rows: the strip row is reserved whether or
        // not a reading has landed, so the board never jumps a row when the first one arrives.
        let mut m = one_service_model();
        m.set_list_content_width(usize::from(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        for y in [1u16, 2] {
            assert_eq!(
                row_text(buf, y, w).trim(),
                "",
                "row {y} is blank with no sample"
            );
        }
        assert!(
            header_line(buf, w).contains("Service"),
            "the column headers still sit at row {LIST_TITLE_ROWS}: {:?}",
            header_line(buf, w),
        );
    }

    #[test]
    fn the_strip_draws_whole_at_every_width_and_never_wraps() {
        // On the drawn surface: sweep the list from a roomy pane down to one too narrow
        // for even the bare percent. At every width the painted row 1 must be *exactly* the
        // line the ladder planned — nothing clipped at the pane edge — and the spacer below
        // it must stay blank, so nothing ever wrapped into it.
        let h = 24u16;
        for w in (1..=120u16).rev() {
            let mut m = one_service_model();
            let window = seed_load_history(&mut m);
            m.set_list_content_width(usize::from(w));
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            let want = layout::plan_load_strip(&window, usize::from(w), layout::LoadChips::Bare)
                .map_or_default(|strip| {
                    strip
                        .spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<String>()
                });
            assert_eq!(
                row_text(buf, 1, w).trim_end(),
                want,
                "the drawn strip is the planned one at {w} columns",
            );
            assert_eq!(
                row_text(buf, 2, w).trim(),
                "",
                "nothing wrapped into the spacer at {w}: {:?}",
                row_text(buf, 2, w),
            );
        }
    }

    #[test]
    fn the_strip_carries_its_information_through_weight_alone() {
        // Below 24-bit the strip introduces no colour, so `NO_COLOR` loses nothing. The same model
        // rendered with colour on and off must paint row 1 byte-identically, set no
        // foreground on any of its cells, and light the *same* columns — each lane's newest
        // cell and the value it produced, the only runs that drop the DIM weight.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        let window = seed_load_history(&mut m);
        m.set_list_content_width(usize::from(w));
        let read = |palette: Palette| -> (String, Vec<u16>) {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let text = row_text(buf, 1, w);
            let painted = text.trim_end().chars().count() as u16;
            let mut lit = Vec::new();
            for x in 0..painted {
                assert_eq!(
                    cell_fg(buf, x, 1),
                    Some(Color::Reset),
                    "the strip sets no foreground at column {x} (palette = {palette:?})"
                );
                if !cell_mod(buf, x, 1).contains(Modifier::DIM) {
                    lit.push(x);
                }
            }
            (text, lit)
        };
        let (colored, lit_colored) = read(Palette::Ansi);
        let (plain, lit_plain) = read(Palette::Plain);
        assert_eq!(colored, plain, "the strip's text is colour-independent");
        assert_eq!(
            lit_colored, lit_plain,
            "the same cells carry normal weight either way"
        );
        // The lit *columns* are the plan's lit runs, cell for cell: the four newest trend
        // cells and the four values they produced. Everything else — labels, arrows,
        // connectors and older cells — stays dim.
        let strip = layout::plan_load_strip(&window, usize::from(w), layout::LoadChips::Bare)
            .expect("a hundred-cell pane draws the trend rung");
        let mut want = Vec::new();
        let mut column = 0u16;
        for span in &strip.spans {
            let cells = span.text.chars().count() as u16;
            if span.lit {
                want.extend(column..column + cells);
            }
            column += cells;
        }
        assert_eq!(
            lit_colored, want,
            "the painted weight is not the planned one: {colored:?}"
        );
        assert_eq!(
            strip.spans.iter().filter(|s| s.lit).count(),
            8,
            "four newest cells and four values light, and nothing else"
        );
        let lit_glyphs: String = lit_colored
            .iter()
            .filter_map(|&x| colored.chars().nth(x as usize))
            .collect();
        assert_eq!(
            lit_glyphs, "▃  38%▅ 9.7G/16G▅ 1.2M/s▁  88k/s",
            "the lit cells are each lane's newest mark and the number beside it"
        );
    }

    #[test]
    fn the_night_strip_draws_each_lane_on_a_rounded_chip() {
        // At 24-bit, on a terminal that draws the Powerline caps, every lane sits on a chip: a
        // `U+E0B6` cap in the chip colour on the ground, the bars in the lane's hue on the chip
        // at full weight, a `U+E0B4` cap, then the value in the text tone. The labels are
        // muted and the separators keep their dim. Read cell by cell off the real render
        // against the planned runs, every hex written out so a palette respelling reddens
        // here. Where the terminal draws no caps the chip keeps its width and takes a square
        // end, one blank cell on the chip, and no other cell moves.
        const CHIP: Color = Color::Rgb(0x1f, 0x23, 0x35);
        const TEXT: Color = Color::Rgb(0xc0, 0xca, 0xf5);
        const MUTED: Color = Color::Rgb(0x73, 0x7a, 0xa2);
        let hue = |lane: LoadLane| match lane {
            LoadLane::Cpu => Color::Rgb(0x7d, 0xcf, 0xff),
            LoadLane::Mem => Color::Rgb(0xbb, 0x9a, 0xf7),
            LoadLane::Net => Color::Rgb(0x9e, 0xce, 0x6a),
        };
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        let window = seed_load_history(&mut m);
        m.set_list_content_width(usize::from(w));
        let paint = |round_caps: bool| -> Vec<(String, Color, Color, Modifier)> {
            let mut m = m.clone();
            m.set_round_caps(round_caps);
            let terminal = render_list_buf(&m, w, h, Palette::Night);
            let buf = terminal.backend().buffer();
            (0..w)
                .map(|x| {
                    let cell = &buf[(x, 1)];
                    (cell.symbol().to_owned(), cell.fg, cell.bg, cell.modifier)
                })
                .collect()
        };
        let round = paint(true);
        let strip = layout::plan_load_strip(&window, usize::from(w), layout::LoadChips::Round)
            .expect("a hundred-cell pane draws the trend rung");
        let (mut x, mut caps, mut lanes) = (0usize, Vec::new(), Vec::new());
        for span in &strip.spans {
            for ch in span.text.chars() {
                let (symbol, fg, bg, modifier) = &round[x];
                assert_eq!(
                    symbol,
                    &ch.to_string(),
                    "column {x} draws the planned glyph"
                );
                let want = match span.part {
                    LoadPart::Label => (MUTED, Color::Reset, Modifier::empty()),
                    LoadPart::Sep => (TEXT, Color::Reset, Modifier::DIM),
                    LoadPart::Value => (TEXT, Color::Reset, Modifier::empty()),
                    LoadPart::Bars(lane) => {
                        if lanes.last() != Some(&(caps.len(), lane)) {
                            lanes.push((caps.len(), lane));
                        }
                        (hue(lane), CHIP, Modifier::empty())
                    }
                    LoadPart::RoundCap => {
                        caps.push(x);
                        (CHIP, Color::Reset, Modifier::empty())
                    }
                    LoadPart::SquareCap => panic!("a round plan draws a square end at {x}"),
                };
                assert_eq!(
                    (*fg, *bg, *modifier),
                    want,
                    "column {x} {symbol:?} ({:?})",
                    span.part
                );
                x += 1;
            }
        }
        // Four chips, each cap pair around one lane's bars, in cpu, mem, net down, net up
        // order, so the four lanes wear three hues.
        let ends: String = caps.iter().map(|&x| round[x].0.as_str()).collect();
        assert_eq!(
            ends,
            "\u{E0B6}\u{E0B4}".repeat(4),
            "the caps alternate left, right"
        );
        assert_eq!(
            lanes,
            [
                (1, LoadLane::Cpu),
                (3, LoadLane::Mem),
                (5, LoadLane::Net),
                (7, LoadLane::Net),
            ],
            "each lane's bars sit between its own two caps"
        );

        let square = paint(false);
        for (x, (round, square)) in round.iter().zip(&square).enumerate() {
            if caps.contains(&x) {
                assert_eq!(
                    (square.0.as_str(), square.2),
                    (" ", CHIP),
                    "column {x} takes a square end on the chip"
                );
            } else {
                assert_eq!(round, square, "column {x} moved with the caps");
            }
        }
    }

    #[test]
    fn log_scrollbar_uses_the_full_height_viewport() {
        use crate::scrollbar::Scrollbar;
        use ratatui::backend::TestBackend;

        let (w, h) = (40u16, 12u16);
        let body_h = log_body_height(h, 1); // term_h - 3 = 9 (title + spacer + one footer row).
        let view = LogView {
            lines: (0..body_h).map(|i| format!("line {i}")).collect(),
            scrollbar: Some(Scrollbar {
                track_len: body_h,
                thumb_start: 3,
                thumb_len: 4,
            }),
            scope: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log_pane(frame, &view, frame.area()))
            .unwrap();
        let buf = terminal.backend().buffer();

        // The scrollbar rides the rightmost column over the body rows
        // `[TITLE_ROWS, TITLE_ROWS + body_h)` (row 0 is the title, row 1 the blank spacer):
        // exactly `term_h - 3` glyphs tall, with the thumb at the viewport-computed range —
        // no off-by-one now the border row is reclaimed.
        let bar: Vec<String> = (TITLE_ROWS..TITLE_ROWS + body_h as u16)
            .map(|y| glyph(buf, w - 1, y))
            .collect();
        assert_eq!(
            bar.len(),
            body_h,
            "the scrollbar spans the full body height"
        );
        for (r, g) in bar.iter().enumerate() {
            let in_thumb = (3..3 + 4).contains(&r);
            assert_eq!(g, if in_thumb { "█" } else { "░" }, "scrollbar row {r}");
        }
    }

    #[test]
    fn control_chars_never_reach_the_rendered_log_buffer() {
        // End-to-end: push control-char input through the real interactive capture
        // boundary (`ChannelLogSink`, which owns the split + stamp on the TUI path,
        // ADR-0042), drain it into the model's log, open the view, and render it — then
        // assert every cell glyph in the buffer is printable. No `\x1b`, `\r`, or `\t`
        // survives to the cell model, so `ratatui`'s buffer can never desync from the
        // terminal. A boundary that let raw `\r`/ESC through would red it.
        use crate::logsink::ChannelLogSink;
        use crate::model::{CardModel, DashboardModel, UiIntent};
        use afkd_engine::log::{LogSink, LogStream};
        use afkd_engine::logclock::{LogClock, StampTime};
        use ratatui::backend::TestBackend;
        use std::sync::{mpsc, Arc};

        struct FixedClock;
        impl LogClock for FixedClock {
            fn now_local(&self) -> StampTime {
                StampTime {
                    year: 2026,
                    month: 6,
                    day: 30,
                    hour: 12,
                    minute: 0,
                    second: 0,
                    millis: 0,
                }
            }
        }

        // Stream control-char-laden lines through the production interactive sink.
        let (tx, rx) = mpsc::sync_channel(64);
        let sink = ChannelLogSink::new("svc", tx, Arc::new(FixedClock));
        sink.write_line(LogStream::Stdout, b"foo\rbar\n");
        sink.write_line(LogStream::Stdout, b"\x1b[31mred\x1b[0m\n");
        sink.write_line(LogStream::Stdout, b"a\tb\n");

        // Fold the drained lines into the model's log, then open and render the view.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        for line in rx.try_iter() {
            m.apply_log(line);
        }
        let (w, h) = (40u16, 12u16);
        m.set_log_viewport(log_body_height(h, 1));
        m.apply_intent(UiIntent::TreeOpen); // open the run view (its log pane holds the lines)
        let view = log_view(&m, log_body_height(h, 1), pane_content_width(w)).expect("log view");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log_pane(frame, &view, frame.area()))
            .unwrap();
        let buf = terminal.backend().buffer();

        for y in 0..h {
            for x in 0..w {
                let g = glyph(buf, x, y);
                assert!(
                    !g.contains('\x1b') && !g.contains('\r') && !g.contains('\t'),
                    "cell ({x},{y}) holds a control char: {g:?}",
                );
            }
        }
    }

    /// A civil stamp at `09:00:<second>.<millis>` — the clock domain the peek/tree TOOK is
    /// measured in (the fixtures below open their node at `09:00:00.000`).
    fn at_civil(second: u8, millis: u16) -> StampTime {
        StampTime {
            year: 2026,
            month: 7,
            day: 16,
            hour: 9,
            minute: 0,
            second,
            millis,
        }
    }

    #[test]
    fn nav_within_a_bucket_freezes_the_peek_duration_then_ticks_1hz() {
        // Through the real list render: a peek (inline activity tree) row whose open node shows a
        // ticking TOOK must NOT move when the cursor is navigated inside one heartbeat bucket — the
        // civil stamp it measures against is held, exactly like the `Instant` the
        // Liveness/Elapsed/Next columns read. The fixture puts BOTH clock domains on the same frame
        // (a busy service with a peeked open command), so the byte-identical whole-frame assertion
        // proves they hold in lockstep.
        use crate::event::ServiceEvent;
        use crate::model::{Badge, CardModel, DashboardModel, UiIntent};
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let (width, height) = (100u16, 24u16);
        // `xfer` is an idle neighbour whose silence age ticks in the `Instant` domain too: the
        // busy `worker`'s own age reads `now` while its command is open.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("worker", "manual", false), // empty group ⇒ top-level row
                CardModel::seed("xfer", "manual", false),
            ],
        );
        // A realistic in-flight command: long enough to hit the peek's truncation budget, and
        // carrying wide CJK glyphs so the right-flushed rail's width math is exercised too.
        m.apply_trace(
            "worker",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "bash -c 'cargo build --release 2>&1 | tee ~/logs/建置記録.log'".into(),
                    detail: String::new(),
                },
                at: at_civil(0, 0),
            },
        );
        m.select_initial();
        // open the peek
        m.apply_intent(UiIntent::ToggleCollapse);
        // The `Instant`-domain twin on the same frame: a busy badge + activity anchor skewed
        // 400 ms off the bucket phase, so its display-second also falls mid-bucket.
        let skew = Duration::from_millis(400);
        m.apply(
            ServiceEvent::RunStarted {
                service: "worker".into(),
            },
            m.started + skew,
        );
        m.cards[0].badge = Badge::Busy;
        m.cards[0].last_activity_at = Some(m.started + skew);
        m.cards[1].last_activity_at = Some(m.started + skew);
        m.set_list_content_width(usize::from(width)); // what `draw_list` stamps

        let anchor = m.started;
        let cad = Duration::from_secs(1);
        let painted = 3; // the frame on screen sits in bucket 3
        let held_now = m.started + Duration::from_secs(3); // its bucket-3 render instant
        let held_civil = at_civil(2, 0); // …and its civil stamp: the node has run 2.0s

        // Two rapid nav redraws inside bucket 3, whose *fresh* wall-clock reads straddle a
        // tenth-of-a-second boundary the peek's TOOK would otherwise render. Each frame also
        // hands back the age read out of its own column: it is a bare token, so a whole-frame
        // `contains("2s")` would be satisfied by the badge on the same row and prove nothing.
        let frame = |now: Instant, fresh: StampTime, m: &mut DashboardModel| {
            let civil = quantized(anchor, now, painted, held_civil, fresh, cad);
            m.set_civil_now(civil);
            let clk = quantized(anchor, now, painted, held_now, now, cad);
            let t = render_list_buf_at(m, clk, width, height, Palette::Plain);
            let buf = t.backend().buffer();
            let age = column_cell(buf, width, height, "Last Activity", "xfer");
            (whole_buf(buf, width, height), age)
        };
        let (a, a_age) = frame(
            m.started + Duration::from_millis(3100),
            at_civil(2, 100),
            &mut m,
        );
        let (b, _) = frame(
            m.started + Duration::from_millis(3700),
            at_civil(2, 700),
            &mut m,
        );
        assert_eq!(
            a, b,
            "rapid nav within one bucket is byte-identical — neither the peek TOOK nor a list column moved"
        );
        assert!(
            a.contains("2.0s") && a.contains("Busy 2s"),
            "the held frame reads the bucket-3 peek TOOK and the bucket-3 list timer: {a:?}"
        );
        assert_eq!(
            a_age.as_deref(),
            Some("2s"),
            "the held age (2.6s floors to 2s)"
        );

        // Contrast: stamping the RAW civil read moves the TOOK mid-bucket
        // — so it is the quantization, not the formatter's rounding, that holds the cell.
        m.set_civil_now(at_civil(2, 700));
        let raw_t = render_list_buf_at(&m, held_now, width, height, Palette::Plain);
        let raw = whole_buf(raw_t.backend().buffer(), width, height);
        assert!(
            raw.contains("2.7s") && raw != a,
            "the raw civil stamp advances the peek TOOK mid-bucket (the freeze bites): {raw:?}"
        );

        // Cross into bucket 4: both clocks release and both cells tick exactly 1s.
        let (c, c_age) = frame(m.started + Duration::from_secs(4), at_civil(3, 0), &mut m);
        assert_ne!(
            a, c,
            "crossing the bucket boundary repaints the advanced cells"
        );
        assert!(
            c.contains("3.0s") && c.contains("Busy 3s"),
            "one bucket later the peek TOOK and the list timer both ticked 1s: {c:?}"
        );
        assert_eq!(
            c_age.as_deref(),
            Some("3s"),
            "…and so did the age in its own column"
        );
    }

    #[test]
    fn the_disconnected_overlay_names_the_lost_connection_and_outranks_help() {
        // AC "an overlay, not a footer line": `mark_disconnected()` raises a bordered popup
        // titled Disconnected whose two body lines — the lost connection, then Reconnecting —
        // sit together. Read case-insensitively, so a future recasing cannot break the scrape.
        // It outranks help: if the help overlay was open when the daemon died, the notice is
        // what renders. The popup's gutters are `every_popup_owns_exactly_one_gutter_row`'s.
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);
        for help_open in [false, true] {
            let mut m = one_service_model();
            if help_open {
                m.toggle_help();
            }
            m.mark_disconnected();
            assert_eq!(m.is_help_open(), help_open);
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
                .unwrap();
            let buf = terminal.backend().buffer();
            let text = whole_buf(buf, w, h).to_lowercase();
            for needle in ["disconnected", "lost connection", "reconnecting"] {
                assert!(
                    text.contains(needle),
                    "help={help_open}: no {needle:?}: {text:?}"
                );
            }
            assert!(
                (0..h).any(|y| (0..w).any(|x| is_box_glyph(&glyph(buf, x, y)))),
                "help={help_open}: the overlay is a bordered popup, not a bare footer line"
            );
            let lost = (0..h)
                .find(|&y| {
                    row_text(buf, y, w)
                        .to_lowercase()
                        .contains("lost connection")
                })
                .expect("the lost-connection row");
            assert!(
                row_text(buf, lost + 1, w)
                    .to_lowercase()
                    .contains("reconnecting"),
                "help={help_open}: the two body lines sit together (no middle blank)"
            );
        }
    }

    /// The drain paint fixture: three **top-level** (bare, un-namespaced) services with adversarial
    /// names — a wide-unicode one, a long ASCII one, a short one — each folded to a real
    /// `Stopping` (from `ServiceEvent::Draining`, as the engine does when it drains every
    /// running service). `quitting` picks whether the model also took the drain edge; the two
    /// frames are otherwise byte-identical, which is what makes the parity comparison below a
    /// statement about quitting alone.
    fn drain_paint_model(quitting: bool) -> DashboardModel {
        use crate::model::{CardModel, DashboardModel};
        let names = [
            "深夜_リリース",
            "nightly_docs_regeneration_and_upload",
            "charlie",
        ];
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed(names[0], "manual", false),
                CardModel::seed(names[1], "interval·1h", false),
                CardModel::seed(names[2], "daily·09:00", false),
            ],
        );
        m.select_initial(); // row 0 — the wide-unicode service
        if quitting {
            m.begin_quitting(m.started);
        }
        for svc in names {
            m.apply(
                crate::event::ServiceEvent::Draining {
                    service: svc.into(),
                },
                m.started,
            );
        }
        m
    }

    #[test]
    fn quitting_frame_still_paints_the_selection_bar() {
        // Render proof for the connected drain: the selection bar survives `q`, so an operator
        // navigating a long drain (a wedged service can hold one for an hour) keeps their
        // place. Asserted **by parity** — the same drained board rendered not-quitting and
        // quitting must paint the selected row's `(bg, modifier)` identically — so the
        // assertion can't rot into a hand-copied style constant.
        let (w, h) = (100u16, 24u16);
        let live = drain_paint_model(false);
        let mut quitting = drain_paint_model(true);
        assert!(
            quitting.is_quitting() && !quitting.is_disconnected(),
            "the fixture is the connected-drain case this change targets"
        );

        // Rows are anchored on their **Trigger** text, not their name: the wide-unicode name
        // renders one glyph per two columns (so its flattened row text carries padding spaces)
        // and the long ASCII one is truncated to the Service column — the trigger is neither.
        // The bar is a whole-line background, so a row's first painted column carries it.
        let row_cell = |buf: &ratatui::buffer::Buffer, trigger: &str| {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(trigger))
                .unwrap_or_else(|| panic!("the {trigger} row renders"));
            let x = (0..w)
                .find(|&x| glyph(buf, x, y) != " ")
                .expect("the row has content");
            (x, y)
        };
        // The wide-unicode service is the selected (boot) row; the long ASCII one is where the
        // cursor moves to below.
        let (wide, long) = ("manual", "interval·1h");

        let live_term = render_list_buf(&live, w, h, Palette::Ansi);
        let live_buf = live_term.backend().buffer();
        let (lx, ly) = row_cell(live_buf, wide);

        let quit_term = render_list_buf(&quitting, w, h, Palette::Ansi);
        let quit_buf = quit_term.backend().buffer();
        let (qx, qy) = row_cell(quit_buf, wide);

        assert_eq!(
            (cell_bg(quit_buf, qx, qy), cell_mod(quit_buf, qx, qy)),
            (cell_bg(live_buf, lx, ly), cell_mod(live_buf, lx, ly)),
            "quitting paints the selected row exactly as the live board does"
        );
        // …and that shared paint is really the bar, not two equally-blank rows.
        assert_eq!(
            cell_bg(quit_buf, qx, qy),
            Some(SELECTION_BG),
            "the drain frame draws the selection bar"
        );
        assert!(
            cell_mod(quit_buf, qx, qy).contains(Modifier::BOLD),
            "the drain frame's selected row bolds as the palette-independent second cue"
        );
        // The drain row starts at column 0, where the flat board flushes every row — and nothing
        // further in, so no stray *selection* gutter column reappears (selection is style-only).
        assert_eq!(
            qx, 0,
            "the drain frame's rows start at column 0 (no leftover selection gutter)"
        );

        // Moving the cursor mid-drain moves the bar: the long ASCII row takes it, the
        // wide-unicode row it left returns to the plain base.
        quitting.apply_intent(UiIntent::SelectDown);
        let moved_term = render_list_buf(&quitting, w, h, Palette::Ansi);
        let moved_buf = moved_term.backend().buffer();
        let (mx, my) = row_cell(moved_buf, long);
        assert_eq!(
            cell_bg(moved_buf, mx, my),
            Some(SELECTION_BG),
            "the bar follows a mid-drain cursor move"
        );
        let (px, py) = row_cell(moved_buf, wide);
        assert_eq!(
            cell_bg(moved_buf, px, py),
            Some(Color::Reset),
            "the row the cursor left carries no bar"
        );
    }

    /// A BUSY run-view fixture (ADR-0071/ADR-0076 render tests): a multi-node run tree and a
    /// streaming multi-line log for one busy service, opened in the run view showing `focus`.
    fn split_fixture(focus: Pane) -> DashboardModel {
        use crate::logsink::LogLine;
        use afkd_engine::log::LogStream;
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        // A three-node tree (a root workflow + two command children) — the run tree the tree
        // pane shows.
        let mut m = tree_model(&[
            (Workflow, 1, None, "afkd_selfdev run"),
            (Cmd, 2, Some(1), "tools/bcx build --workspace"),
            (Cmd, 3, Some(1), "cargo test --workspace --locked"),
        ]);
        // The service is mid-run: a running `▶ Busy` badge with a live elapsed for the header.
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(712))
                .unwrap(),
        );
        // A streaming multi-line log — the log pane's content (long + wide + unicode lines,
        // the inputs that break a naive render, not a single `foo`).
        for i in 0..40u32 {
            m.apply_log(LogLine {
                service: "svc".into(),
                stream: LogStream::Stdout,
                stamp: tree_stamp(),
                line: format!("compiling crate №{i} — 宽字符 output that runs wide {i}"),
                node: Some(2),
            });
        }
        // `tree_model` already `Tab`bed to the tree, so it is the *log* fixture that flips
        // back — to where `o` actually lands (ADR-0076).
        if focus == Pane::Log {
            m.apply_intent(UiIntent::RunFocusToggle);
        }
        m
    }

    /// The run view's `focus`-aware footer for `m` as of `now` — [`run_footer`], the one
    /// [`Shell::draw_split`] composes, so a test's geometry and its needles read the same
    /// source the render does.
    fn run_footer_at(m: &DashboardModel, now: Instant) -> Vec<Hint> {
        let focus = m.run_focus().expect("the run view is open");
        run_footer(m, focus, now, stock())
    }

    /// [`run_footer_at`] now — the footer of a model with no flash posted.
    fn run_footer_of(m: &DashboardModel) -> Vec<Hint> {
        run_footer_at(m, Instant::now())
    }

    /// The bands [`render_split_buf`] draws into at `w`×`h` — the shown pane owns the body.
    fn split_geom(m: &DashboardModel, w: u16, h: u16) -> SplitGeometry {
        split_geom_at(m, Instant::now(), w, h)
    }

    /// [`split_geom`] as of `now`, whose live flash (if any) sizes the footer band.
    fn split_geom_at(m: &DashboardModel, now: Instant, w: u16, h: u16) -> SplitGeometry {
        let footer_h = footer_rows(&run_footer_at(m, now), w, h).len() as u16;
        split_geometry(
            Rect::new(0, 0, w, h),
            footer_h,
            m.run_focus().expect("the run view is open"),
        )
    }

    /// Renders the combined run view full-frame via [`render_split`], mirroring
    /// [`Shell::draw_split`]'s geometry + viewport stamps — the run-view render-test harness.
    fn render_split_buf(
        m: &DashboardModel,
        w: u16,
        h: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        render_split_buf_at(m, Instant::now(), w, h, palette)
    }

    /// [`render_split_buf`] at a caller-chosen `now` — the clock [`run_footer`] reads a flash's
    /// expiry against, threaded through the footer, the geometry and the log pane alike.
    fn render_split_buf_at(
        m: &DashboardModel,
        now: Instant,
        w: u16,
        h: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use ratatui::backend::TestBackend;
        let mut m = m.clone();
        let focus = m.run_focus().expect("the run view is open");
        let footer = run_footer_at(&m, now);
        let geom = split_geom_at(&m, now, w, h);
        m.set_tree_viewport(geom.tree_body_h);
        m.set_log_viewport(geom.log_body_h);
        m.set_log_content_width(geom.log_content_w);
        let tree = treeview::tree_view(&m, geom.tree_body_h, tree_stamp(), geom.tree_content_w)
            .expect("a tree view");
        let log = log_view(&m, geom.log_body_h, geom.log_content_w).expect("a log view");
        let card = m.tree_card().expect("the run service");
        let header = layout::service_row(&m, card, "", layout::NameStyle::Qualified, now);
        let cols: Vec<Column> = visible_columns(w).collect();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_split(frame, &header, &cols, &tree, &log, &footer, focus, palette))
            .unwrap();
        terminal
    }

    /// The model the status-line render tests drive: a namespaced wide-glyph card parked
    /// `Stopped` (the one `s` arms) beside a second card, so a fan-out ack has two to count.
    fn status_line_model() -> DashboardModel {
        use crate::model::CardModel;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("lunchbox.デプロイ", "manual", false),
                CardModel::seed("lunchbox.café_wörker", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.badge = Badge::Stopped;
        }
        m
    }

    /// The bottom row of a rendered buffer — the footer's last line, where a flash sits —
    /// trimmed of the padding the row carries past the text.
    fn bottom_row(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
        row_text(buf, h - 1, w).trim_end().to_owned()
    }

    /// `line` as [`bottom_row`] reads it back: [`as_painted`]'s filler after each wide glyph,
    /// trimmed like the row (a line ending on a wide glyph loses that filler too).
    fn painted_line(line: &str) -> String {
        as_painted(line).trim_end().to_owned()
    }

    #[test]
    fn every_silent_path_paints_its_line_on_the_bottom_row() {
        // The four paths that could say nothing — the `s`/`x`/force ack, a gated
        // refusal, a `ControlNoOp` revert and the drain refusal — each paint a readable line,
        // read off the **rendered** list view (`list_view` → `render_list`, the path
        // `draw_list` paints), on a wide-glyph namespaced name. The acks and refusals are the
        // `Notice`s `afk top`'s `dispatch_commands` posts (pinned there); the `ControlNoOp`
        // leg is driven through the reducer, not hand-flashed.
        use crate::event::ServiceEvent;
        use crate::notice::{Ack, Notice, Refusal, Verb};
        let (w, h) = (120u16, 30u16);
        let mut m = status_line_model();
        let t0 = m.started;
        let name = "lunchbox.デプロイ";
        let painted = |m: &DashboardModel, at: Instant| {
            bottom_row(
                render_list_buf_at(m, at, w, h, Palette::Plain)
                    .backend()
                    .buffer(),
                w,
                h,
            )
        };

        // (a) The acks: one service, then the force fan-out's qualified count.
        m.flash(
            Notice::Ack(Ack::Service {
                verb: Verb::Stop,
                service: name.into(),
            }),
            t0,
        );
        assert_eq!(painted(&m, t0), painted_line("Stopping lunchbox.デプロイ"));
        m.flash(
            Notice::Ack(Ack::Fanout {
                verb: Verb::ForceStop,
                count: 2,
            }),
            t0,
        );
        assert_eq!(painted(&m, t0), "Force-stopping 2 stuck services");

        // (b) A gated refusal: `x` on the stopped card.
        m.flash(
            Notice::Refused(Refusal::CardState {
                service: name.into(),
                badge: Badge::Stopped,
            }),
            t0,
        );
        assert_eq!(
            painted(&m, t0),
            painted_line("✕ lunchbox.デプロイ is stopped")
        );

        // (c) `ControlNoOp` through the reducer: the optimistic `Starting` edge `s` folds,
        // then the daemon's no-op takes it back and names the badge it restored…
        let t1 = t0 + Duration::from_millis(40);
        m.apply(
            ServiceEvent::Starting {
                service: name.into(),
            },
            t1,
        );
        m.apply(
            ServiceEvent::ControlNoOp {
                service: name.into(),
            },
            t1,
        );
        assert_eq!(m.cards[0].badge, Badge::Stopped, "the edge was taken back");
        assert_eq!(
            painted(&m, t1),
            painted_line("✕ lunchbox.デプロイ is already stopped")
        );
        // …and a second no-op, with no edge left to revert, has no badge to name.
        let t2 = t1 + Duration::from_millis(40);
        m.apply(
            ServiceEvent::ControlNoOp {
                service: name.into(),
            },
            t2,
        );
        assert_eq!(
            painted(&m, t2),
            painted_line("✕ lunchbox.デプロイ has nothing to do")
        );

        // (d) The drain refusal.
        m.flash(Notice::Refused(Refusal::Draining), t2);
        assert_eq!(painted(&m, t2), "✕ The daemon is shutting down");
        // Non-vacuity: once the window closes, the bottom row is the contextual legend again.
        assert!(
            !painted(&m, t2 + crate::model::FLASH_TIMEOUT).contains('✕'),
            "an expired flash leaves the bottom row"
        );
    }

    #[test]
    fn a_flash_paints_and_expires_on_the_run_and_info_views() {
        // A flash posted while the run view or the info view is on screen is painted in
        // that view's footer and expires there on the list's 4 s clock. The run view renders
        // through `run_footer` (what `draw_split` calls); the info view through `info_view` +
        // `render_info` (what `draw_info` calls). At the boundary the bottom row equals an
        // unflashed clone's at the same instant — the contextual legend, byte for byte.
        use crate::notice::{Ack, Notice, Refusal, Verb};
        let notices = [
            Notice::Ack(Ack::Service {
                verb: Verb::Restart,
                service: "lunchbox.デプロイ".into(),
            }),
            Notice::Refused(Refusal::NothingToDo {
                service: "lunchbox.café_wörker".into(),
            }),
        ];
        let timeout = crate::model::FLASH_TIMEOUT;
        for notice in notices {
            let line = painted_line(&notice.text());

            // --- The run view, at a size where the line fits one row. ---
            let (w, h) = (120u16, 40u16);
            let run = split_fixture(Pane::Log);
            let t0 = Instant::now();
            let mut flashed = run.clone();
            flashed.flash(notice.clone(), t0);
            let at = |m: &DashboardModel, t: Instant| {
                bottom_row(
                    render_split_buf_at(m, t, w, h, Palette::Plain)
                        .backend()
                        .buffer(),
                    w,
                    h,
                )
            };
            assert_eq!(at(&flashed, t0), line, "run view, at the post");
            assert_eq!(
                at(
                    &flashed,
                    (t0 + timeout)
                        .checked_sub(Duration::from_millis(1))
                        .unwrap()
                ),
                line,
                "run view, the last instant of the window"
            );
            let expired = at(&flashed, t0 + timeout);
            assert_eq!(expired, at(&run, t0 + timeout), "run view, expired");
            assert_ne!(expired, line);

            // --- The info view. ---
            let (w, h) = (160u16, 30u16);
            let mut info = status_line_model();
            info.apply_intent(UiIntent::InfoToggle);
            let mut flashed = info.clone();
            flashed.flash(notice.clone(), t0);
            let at = |m: &DashboardModel, t: Instant| {
                let view = info_view(m, t, stock()).expect("the info view is open");
                let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
                terminal
                    .draw(|frame| render_info(frame, &view, Palette::Plain))
                    .unwrap();
                bottom_row(terminal.backend().buffer(), w, h)
            };
            assert_eq!(at(&flashed, t0), line, "info view, at the post");
            assert_eq!(
                at(
                    &flashed,
                    (t0 + timeout)
                        .checked_sub(Duration::from_millis(1))
                        .unwrap()
                ),
                line,
                "info view, the last instant of the window"
            );
            let expired = at(&flashed, t0 + timeout);
            assert_eq!(expired, at(&info, t0 + timeout), "info view, expired");
            assert_ne!(expired, line);
        }
    }

    #[test]
    fn a_flash_composes_one_footer_on_all_three_views() {
        // Parity: the list, run and info views read **one** value for a live flash — the
        // shared `legend::flash_footer` over the notice's text — across the whole notice
        // census, rather than three hand-written expectations that could drift apart.
        let t0 = Instant::now();
        for notice in crate::notice::census() {
            let want = legend::flash_footer(&notice.text());

            let mut list = status_line_model();
            list.flash(notice.clone(), t0);
            assert_eq!(
                list_view(&list, t0, stock()).footer,
                ListFooter::Prose(want.clone()),
                "list: {notice:?}"
            );

            let mut run = split_fixture(Pane::Tree);
            run.flash(notice.clone(), t0);
            assert_eq!(run_footer_at(&run, t0), want, "run: {notice:?}");

            let mut info = status_line_model();
            info.apply_intent(UiIntent::InfoToggle);
            info.flash(notice.clone(), t0);
            assert_eq!(
                info_view(&info, t0, stock()).expect("open").footer,
                want,
                "info: {notice:?}"
            );
        }
    }

    #[test]
    fn the_ack_and_the_confirm_modal_spell_one_verb_table() {
        // AC: the ack keeps the confirm modal's `{Verb} {count} {noun}` shape. For every
        // modal, at one target and at many, the painted title is `{imperative} {n} {noun(n)}?`
        // and the ack the `y` posts is `{participle} {n} {noun(n)}` — both off
        // `ConfirmVerb::verb()`. The count noun agrees with the number (never the `(s)`
        // template leak), the force title keeps its hyphen, and a fan-out that skipped nothing
        // says nothing about skipping. The literal rows pin the table's own spelling.
        use crate::notice::{Ack, Notice};
        let names: Vec<String> = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        let (w, h) = (78u16, 30u16);
        let render = |verb: ConfirmVerb, n: usize| {
            let mut m = one_service_model();
            m.request_confirm(verb, names[..n].to_vec());
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
                .unwrap();
            whole_buf(terminal.backend().buffer(), w, h)
        };
        for verb in [
            ConfirmVerb::Force,
            ConfirmVerb::Run { skipped: 0 },
            ConfirmVerb::Start { skipped: 0 },
            ConfirmVerb::Stop { skipped: 0 },
            ConfirmVerb::Restart { skipped: 0 },
        ] {
            let v = verb.verb();
            for n in [1, 3] {
                let screen = render(verb.clone(), n);
                let title = format!("{} {n} {}?", v.imperative(), v.noun(n));
                assert!(screen.contains(&title), "{verb:?}: {title:?} in {screen}");
                for leak in ["(s)", "Force stop", "skipped"] {
                    assert!(
                        !screen.contains(leak),
                        "{verb:?} at {n}: {leak:?} in {screen}"
                    );
                }
                let ack = Notice::Ack(Ack::Fanout { verb: v, count: n }).text();
                assert_eq!(ack, format!("{} {n} {}", v.participle(), v.noun(n)));
            }
        }
        for (verb, n, title) in [
            (ConfirmVerb::Force, 1, "Force-stop 1 stuck service?"),
            (ConfirmVerb::Force, 3, "Force-stop 3 stuck services?"),
            (ConfirmVerb::Run { skipped: 0 }, 1, "Run 1 service?"),
        ] {
            let screen = render(verb, n);
            assert!(screen.contains(title), "{title:?} in {screen}");
        }
    }

    #[test]
    fn the_output_view_shows_the_header_and_one_full_screen_pane() {
        // ADR-0076: `o` opens ONE view showing ONE pane — a pinned list-row
        // header over the full-screen **log**, then `Tab` over the full-screen **tree** — at a
        // realistic size, on a BUSY service with wide/unicode streamed lines. The other pane is
        // absent from the buffer entirely, and each pane comes back at the offset it left. The
        // shown pane's title is BOLD — with one pane on screen it is the only thing naming
        // which pane you are in — a modifier-based affordance, so it is read under `Plain`.
        let (w, h) = (120u16, 40u16);
        let mut m = split_fixture(Pane::Log);
        let body_h =
            |m: &DashboardModel| h - TITLE_ROWS - footer_rows(&run_footer_of(m), w, h).len() as u16;
        let screen = |m: &DashboardModel| {
            whole_buf(
                render_split_buf(m, w, h, Palette::Plain).backend().buffer(),
                w,
                h,
            )
        };
        // The modifier on the first cell of the row the pane title `label` opens.
        let title_modifier = |buf: &ratatui::buffer::Buffer, label: &str| -> Modifier {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).starts_with(label))
                .unwrap_or_else(|| panic!("the `{label}` pane title renders"));
            buf.cell((0, y)).unwrap().modifier
        };

        // --- On entry: the log fills the body, the tree is nowhere on screen. ---
        let term = render_split_buf(&m, w, h, Palette::Plain);
        let buf = term.backend().buffer();
        // The header (row 0) is the service's list row: name + the running `Busy` badge + age.
        let header = row_text(buf, 0, w);
        assert!(
            header.contains("svc") && header.contains("Busy"),
            "the header names the service and its badge: {header:?}"
        );
        let geom = split_geom(&m, w, h);
        assert_eq!(
            geom.log.height,
            body_h(&m),
            "the log pane owns the whole body band"
        );
        assert_eq!(geom.tree.height, 0, "the hidden tree band is zero-height");
        assert_eq!(
            geom.tree.width, geom.log.width,
            "the hidden pane keeps its full width, so its stamped content_w stays real"
        );
        let whole = whole_buf(buf, w, h);
        assert!(
            whole.contains("Log · all") && whole.contains("compiling crate"),
            "the log pane title and its streamed lines render: {whole}"
        );
        assert!(
            !whole.contains("Tree") && !whole.contains("afkd_selfdev run"),
            "no tree pane title or node row is on screen: {whole}"
        );
        assert!(title_modifier(buf, "Log · all").contains(Modifier::BOLD));
        // The header row and the one footer stay pinned, naming the log's own nav keys
        // plus the two destination-naming frame keys.
        let footer_band = |m: &DashboardModel, buf: &ratatui::buffer::Buffer| -> String {
            let f = split_geom(m, w, h).footer;
            (f.y..f.y + f.height)
                .map(|y| row_text(buf, y, w))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let log_footer = footer_band(&m, buf);
        assert!(
            log_footer.contains("scroll")
                && log_footer.contains("Tab tree")
                && log_footer.contains("s scope")
                && log_footer.contains("o/Esc back"),
            "the log footer: {log_footer}"
        );

        // Freeze the log off its tail so the round trip has a non-default offset to preserve.
        for _ in 0..4 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        let frozen = screen(&m);
        assert!(
            !m.ui.log_scroll().is_following(),
            "the log is frozen mid-scroll"
        );

        // --- Tab: the tree fills the body, the log is gone. ---
        m.apply_intent(UiIntent::RunFocusToggle);
        let term = render_split_buf(&m, w, h, Palette::Plain);
        let buf = term.backend().buffer();
        let geom = split_geom(&m, w, h);
        assert_eq!(
            geom.tree.height,
            body_h(&m),
            "the tree pane owns the whole body band"
        );
        assert_eq!(geom.log.height, 0, "the hidden log band is zero-height");
        let whole = whole_buf(buf, w, h);
        assert!(
            whole.contains("Tree") && whole.contains("afkd_selfdev run"),
            "the tree pane title and a node row render full-height: {whole}"
        );
        assert!(
            !whole.contains("Log ·") && !whole.contains("compiling crate"),
            "the log pane is gone from the screen: {whole}"
        );
        assert!(title_modifier(buf, "Tree").contains(Modifier::BOLD));
        assert!(
            row_text(buf, 0, w).contains("svc"),
            "the header row stays pinned under the tree pane"
        );
        let tree_footer = footer_band(&m, buf);
        assert!(
            tree_footer.contains("collapse/expand")
                && tree_footer.contains("Tab log")
                && tree_footer.contains("s node output")
                && tree_footer.contains("o/Esc back"),
            "the tree footer: {tree_footer}"
        );

        // --- Tab back: the log returns at the offset it left. This is the render-level half
        // of the scroll-survival property (the pure-model half is
        // `each_pane_owns_its_nav_and_its_scroll`): while the tree was shown
        // the log's viewport stamped 0 every frame, and a 0-row viewport must not move the
        // stored `LogScroll` value. ---
        m.apply_intent(UiIntent::RunFocusToggle);
        assert_eq!(
            screen(&m),
            frozen,
            "the log comes back at the same frozen offset"
        );

        // --- `s` from the tree with the cursor on node 2: the log arrives scoped to that
        // node, and its title names the scope. ---
        m.apply_intent(UiIntent::RunFocusToggle);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::RunScopeToggle);
        let scoped = screen(&m);
        assert!(
            scoped.contains("Log · tools/bcx build") && !scoped.contains("Log · all"),
            "the pane title names the scoped node: {scoped}"
        );
    }

    // ---- a VS16 glyph keeps the column afkd measured for it -------------------------

    /// Every card wears the reconcile `marker`, [`layout::STALE_MARKER`] or
    /// [`layout::ORPHAN_MARKER`]: the 🕸️ is afkd's shipped VS16 glyph, and the 🪦, of the same
    /// width with no VS16, is its control.
    ///
    /// Groups are left empty deliberately: the reported rows sit at top level, which puts the
    /// one-cell mark at column 0 and the marker at column 2, so its trailing column is column
    /// 3, inside the info page's `Overview` panel in the frame the list is diffed against.
    fn vs16_board(marker: &str) -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, badge: Badge| {
            let mut c = CardModel::seed(name, "Kanban", false);
            c.badge = badge;
            c.orphan = marker == layout::ORPHAN_MARKER;
            c.stale = marker == layout::STALE_MARKER;
            c
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("autochill.develop", Badge::Queued),
                card("autochill.discuss", Badge::Idle),
                card("watch.監視サービス", Badge::Busy),
                card("watch.café_wörker", Badge::Idle),
            ],
        );
        m.select_initial();
        m
    }

    /// Two consecutive frames, drawn through **one** terminal so the
    /// second `draw` diffs against the first exactly as the live loop does: the info page,
    /// then the list — the `i`-then-back move that repaints every list row over different
    /// content. `finish` picks the tail the draw closures run: the production
    /// [`finish_frame`] (which pins), or the bare [`render_overlays`] they ran before it,
    /// which is the un-pinned arm the no-op and drift checks compare against. The first
    /// frame's buffer borrows the terminal, so it is cloned before the second is drawn.
    fn vs16_frames(
        m: &DashboardModel,
        w: u16,
        h: u16,
        finish: bool,
    ) -> (ratatui::buffer::Buffer, ratatui::buffer::Buffer) {
        use ratatui::backend::TestBackend;
        let tail = |frame: &mut ratatui::Frame<'_>, model: &DashboardModel| {
            if finish {
                finish_frame(frame, model, Palette::Plain, stock());
            } else {
                render_overlays(frame, model, Palette::Plain, stock());
            }
        };
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();

        let mut info = m.clone();
        info.apply_intent(UiIntent::InfoToggle);
        let iview = info_view(&info, info.started, stock()).expect("the info view is open");
        let prev = terminal
            .draw(|frame| {
                render_info(frame, &iview, Palette::Plain);
                tail(frame, &info);
            })
            .unwrap()
            .buffer
            .clone();

        let list = list_view(m, m.started, stock());
        let mut state = TableState::default();
        state.select(list.selected);
        let next = terminal
            .draw(|frame| {
                render_list(frame, &list, &mut state, m.run_state, Palette::Plain);
                tail(frame, m);
            })
            .unwrap()
            .buffer
            .clone();
        (prev, next)
    }

    /// Replays the crossterm backend's cursor rule over a frame diff: it emits `MoveTo` only
    /// for a cell that is **not** contiguous with the last one, and otherwise just prints,
    /// letting the terminal's own advance carry the cursor. One entry per emitted cell —
    /// `(buffer_x, y, symbol, printed_column)` — so an entry whose printed column is not its
    /// buffer column is exactly the drift a VS16 glyph causes. This is the only way to see
    /// the drift from a test: `TestBackend::draw` writes every cell at its own coordinates and
    /// models no cursor advance, so a screen snapshot is blind to it.
    fn printed_columns(
        prev: &ratatui::buffer::Buffer,
        next: &ratatui::buffer::Buffer,
    ) -> Vec<(u16, u16, String, u16)> {
        let (mut cursor, mut last) = (0u16, None::<(u16, u16)>);
        prev.diff(next)
            .into_iter()
            .map(|(x, y, cell)| {
                if !matches!(last, Some((px, py)) if x == px + 1 && y == py) {
                    cursor = x;
                }
                last = Some((x, y));
                let emitted = (x, y, cell.symbol().to_owned(), cursor);
                cursor = cursor.saturating_add(cell.cell_width());
                emitted
            })
            .collect()
    }

    /// Every wide VS16 cell of `buf`, in reading order.
    fn vs16_cells(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> Vec<(u16, u16, String)> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .filter_map(|(x, y)| {
                let cell = buf.cell((x, y))?;
                let symbol = cell.symbol();
                (symbol.contains('\u{FE0F}') && cell.cell_width() > 1)
                    .then(|| (x, y, symbol.to_owned()))
            })
            .collect()
    }

    /// The row's symbols from `x` rightward, concatenated — a wide glyph's continuation cell
    /// carries an empty symbol, so the string reads as the terminal would print it.
    fn row_from(buf: &ratatui::buffer::Buffer, x: u16, y: u16, w: u16) -> String {
        (x..w)
            .map(|cx| buf.cell((cx, y)).map_or("", ratatui::buffer::Cell::symbol))
            .collect()
    }

    #[test]
    fn a_vs16_marker_row_prints_where_the_buffer_put_it() {
        let (w, h) = (120u16, 24u16);
        // The stale 🕸️ on every row. The twin is the VS16-free board the column check compares
        // against: every row orphaned, so its 🪦 takes the same two cells.
        let what = "stale 🕸️";
        let board = vs16_board(layout::STALE_MARKER);
        let twin = vs16_board(layout::ORPHAN_MARKER);
        let names = board
            .cards
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        let (prev, next) = vs16_frames(&board, w, h, true);

        // Precondition 1 — the fixture paints what it claims to: the 🕸️ marker on every
        // service row, and no other VS16 glyph.
        let vs16 = vs16_cells(&next, w, h);
        let rows: std::collections::BTreeSet<u16> = vs16.iter().map(|(_, y, _)| *y).collect();
        assert_eq!(
            rows.len(),
            4,
            "{what}: all four service rows carry a wide VS16 glyph: {vs16:?}"
        );
        assert!(
            vs16.iter().all(|(_, _, s)| s == layout::STALE_MARKER),
            "{what}: every VS16 glyph is the 🕸️ marker: {vs16:?}"
        );

        // Precondition 2 — the *mechanism*: the info frame left a non-space at the
        // trailing column of at least one of those glyphs, which is the per-line
        // condition that makes the diff re-emit that column at all. Asserted rather than
        // assumed, because whether the previous page happens to paint ink there is an
        // accident of its layout: if the info page moves, this fails loudly instead of
        // letting the guard below pass over a frame that cannot drift. (Only "at least
        // one": the 🕸️ marker's trailing column lands wherever the name pushes it, and
        // one drifting glyph is all the row needs.)
        let over_ink: Vec<&(u16, u16, String)> = vs16
            .iter()
            .filter(|(x, y, _)| prev.cell((x + 1, *y)).is_some_and(|c| c.symbol() != " "))
            .collect();
        assert!(
            !over_ink.is_empty(),
            "{what}: the info frame leaves ink under a VS16 glyph's trailing column \
             (the condition the re-emission needs); VS16 cells were {vs16:?}"
        );

        // Precondition 3 — the *effect*: the same two frames, drawn without the width pin,
        // really do drift. Without this the guard could go green on a fixture that never
        // reproduces the drift.
        let (raw_prev, raw_next) = vs16_frames(&board, w, h, false);
        let drifted: Vec<(u16, u16, String, u16)> = printed_columns(&raw_prev, &raw_next)
            .into_iter()
            .filter(|(x, _, _, printed)| printed != x)
            .collect();
        assert!(
            !drifted.is_empty(),
            "{what}: un-pinned, the fixture reproduces the reported drift"
        );

        // The guard: replayed over the pinned frames, every emitted cell prints at
        // the column the buffer put it in.
        for (x, y, symbol, printed) in printed_columns(&prev, &next) {
            assert_eq!(
                printed, x,
                "{what}: cell {symbol:?} at ({x},{y}) prints at column {printed}"
            );
        }

        // First half — the marker hard against the name, as *printed*: the replay above
        // pins printed == buffered, so the buffer's own spacing is the terminal's.
        for (x, y, symbol) in &vs16 {
            let width = next.cell((*x, *y)).map_or(0, CellWidth::cell_width);
            assert_eq!(
                width, 2,
                "{what}: the marker {symbol:?} on row {y} reserves two columns"
            );
            // `x + 1` is the glyph's own trailing column, which is never printed — that
            // is the width pin — so the next *printed* cell, at `x + 2`, is the name's first
            // glyph.
            let first = glyph(&next, x + 2, *y);
            assert!(
                !first.trim().is_empty() && names.iter().any(|name| name.starts_with(&first)),
                "{what}: the name follows the marker on row {y}: {:?}",
                row_from(&next, *x, *y, w)
            );
        }

        // Second half — the rest of each service row (State / Trigger / Next Run) sits in
        // the same columns as the VS16-free twin's. Read off both real renders of one shared
        // fixture, not two hand-written expectations; the marker's own two columns are
        // skipped because that is the cell that legitimately differs.
        let (_, twin_next) = vs16_frames(&twin, w, h, true);
        assert!(
            vs16_cells(&twin_next, w, h)
                .iter()
                .all(|(_, y, _)| !rows.contains(y)),
            "{what}: the twin paints no VS16 cell on the service rows, so it is a real control"
        );
        for (x, y, _) in &vs16 {
            assert_eq!(
                row_from(&next, x + 2, *y, w),
                row_from(&twin_next, x + 2, *y, w),
                "{what}: row {y} past the marker sits where the VS16-free twin's does"
            );
        }
    }

    /// The queue fixture with its pane width stamped for `w`, as `draw_list` stamps it every
    /// frame. Without the stamp the section's name column floors at its minimum and every lane
    /// name renders elided — a *vacuous* green, not a red, which is why every render assertion
    /// below stamps per width.
    fn stamped_queue_board(w: u16) -> DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        m.set_list_content_width(usize::from(w));
        m
    }

    /// The queue fixture whose `ops.io` lane is renamed to something far longer than any
    /// service name on the board — a shape that could hold the `Service` column at its cap,
    /// and must leave it alone.
    fn long_lane_board(w: u16) -> DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.io") {
            card.queue = "ops.an-extremely-long-lane-name-indeed-yes".to_owned();
        }
        crate::model::testkit::drop_lane(&mut m, "ops.io");
        crate::model::testkit::set_lane(
            &mut m,
            "ops.an-extremely-long-lane-name-indeed-yes",
            1,
            0,
            0,
        );
        m
    }

    /// The queue fixture whose `ops.gpu` lane — the one lane that draws all three runs — is
    /// renamed to a **separator-less** name, the way `long_lane_board` renames `ops.io`, so
    /// the bar's hues are read on a plain lane name as well as a package-qualified one.
    fn sepless_lane_board(w: u16) -> DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.gpu") {
            card.queue = "bulk".to_owned();
        }
        crate::model::testkit::drop_lane(&mut m, "ops.gpu");
        crate::model::testkit::set_lane(&mut m, "bulk", 3, 2, 1);
        m
    }

    /// The queue fixture whose `ops.io` lane is **paused** — `capacity 0` (65c087f6), a
    /// capacity the lane really holds, so the number reads `0` and only the bar goes. No fixture
    /// on the board carries one otherwise, and it is the bar-less shape.
    fn paused_lane_board(w: u16) -> DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.io") {
            card.queue_capacity = Some(0);
        }
        crate::model::testkit::set_lane(&mut m, "ops.io", 0, 0, 0);
        m
    }

    /// [`paused_lane_board`]'s sibling, with its one lane-mate badged `▷ Queued` too: a paused
    /// lane held `0`, waiting `1`. The board's `ops.io` members are all `Idle` otherwise, so
    /// no other fixture puts a waiter behind a bar-less lane — the shape under test.
    fn paused_lane_with_waiters_board(w: u16) -> DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.io") {
            card.queue_capacity = Some(0);
            card.badge = Badge::Queued;
        }
        crate::model::testkit::set_lane(&mut m, "ops.io", 0, 0, 1);
        m
    }

    /// The queue fixture whose `ops.gpu` lane is **narrowed under its holders** — the two
    /// members the board badges `▶ Busy`/`◎ Checking` still hold it while `capacity` has
    /// dropped to `1`, the shape `QueueSlot::set_capacity` leaves behind ("narrowing never
    /// touches a live guard"). No other fixture on the board is over its capacity, and it is the
    /// one shape whose bar runs past the capacity the lane declares.
    fn over_held_lane_board(w: u16) -> DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops.gpu") {
            card.queue_capacity = Some(1);
        }
        crate::model::testkit::set_lane(&mut m, "ops.gpu", 1, 2, 1);
        m
    }

    /// The queue fixture whose stock `ops.gpu` lane is **crowded**: three wide, two runs
    /// holding it and four waiting at its door. The section reads the daemon's lane table and
    /// not the badges, so the cards need no change.
    fn crowded_lane_board(w: u16) -> DashboardModel {
        let mut m = stamped_queue_board(w);
        crate::model::testkit::set_lane(&mut m, "ops.gpu", 3, 2, 4);
        m
    }

    /// The row index and row of `lane`'s **lane** row in `view` — matched by identity **and**
    /// kind, never `row_index_of`, whose `service.contains` would land on the `ops.gpu-render`
    /// *service* row first.
    fn lane_row<'v>(view: &'v ListView, lane: &str) -> (usize, &'v Row) {
        view.rows
            .iter()
            .enumerate()
            .find(|(_, r)| r.name == lane && matches!(r.kind, RowKind::Queue { .. }))
            .unwrap_or_else(|| panic!("the `{lane}` lane row"))
    }

    /// The [`UsageRanges`] a lane row carries, for a test that has already matched its kind.
    fn lane_usage(row: &Row) -> &UsageRanges {
        match &row.kind {
            RowKind::Queue { usage, .. } => usage,
            other => panic!("not a lane row: {other:?}"),
        }
    }

    /// The `(held, waiting)` counts a lane row carries.
    fn lane_counts(row: &Row) -> (usize, usize) {
        match row.kind {
            RowKind::Queue { held, waiting, .. } => (held, waiting),
            ref other => panic!("not a lane row: {other:?}"),
        }
    }

    /// Asserts every cell of the `Usage` run at `range` paints what the composed `line` put
    /// there, in exactly the style `want` asks for over a row painted `row` — and hands back the
    /// `(fg, modifier)` pair observed, for the caller's pairwise-distinctness fold.
    ///
    /// The run's screen columns are folded from the **composed line's** own display width at
    /// the range's byte start, so a range that missed its glyphs fails here rather than passing
    /// on a neighbour's cells: this checks the layout's arithmetic as much as the paint. An
    /// empty run panics rather than passing vacuously.
    fn assert_usage_run(
        buf: &ratatui::buffer::Buffer,
        y: u16,
        line: &str,
        range: &Range<usize>,
        want: Style,
        row: Style,
        at: &str,
    ) -> (Color, Modifier) {
        // The style a cell really lands on: the row's own, patched by the span's — which is how
        // ratatui composes them, and what makes `recede_style`'s BOLD *removal* observable.
        let merged = row.patch(want);
        let (fg, modifier) = (merged.fg.unwrap_or(Color::Reset), merged.add_modifier);
        let mut x = line[..range.start].width() as u16;
        let mut painted = 0usize;
        for ch in line[range.clone()].chars() {
            let cell = buf.cell((x, y)).expect("a painted bar cell");
            assert_eq!(
                (cell.symbol().chars().next(), cell.fg, cell.modifier),
                (Some(ch), fg, modifier),
                "{at}: the cell at column {x} is not {ch:?} in the style asked for"
            );
            x += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
            painted += 1;
        }
        assert!(
            painted > 0,
            "{at}: the run is empty — the assertion is vacuous"
        );
        (fg, modifier)
    }

    /// The four runs of a lane row's `Usage` field, each with the helper production asks for
    /// its style. One list, so a render assertion and a selected-row assertion cannot drift
    /// into two vocabularies — and so a re-hued badge moves both. The fence is nothing, like
    /// the free cells it stands beside, so it takes their recede — which is why the pairwise
    /// distinctness fold below runs over the **three** roles that must differ, not over this.
    fn usage_roles(selected: bool, palette: Palette) -> [(&'static str, Style); 4] {
        // At 24-bit, off the bar, the free cells take their own dark tone and the fence is
        // faint; on the bar both keep the recede.
        let quiet = |night: Style| {
            if palette.truecolor() && !selected {
                night
            } else {
                recede_style(true, selected, palette)
            }
        };
        [
            ("held", badge_style(Badge::Busy, selected, palette)),
            ("free", quiet(tone_style(palette, Tone::Free))),
            ("fence", quiet(fg_style(palette, Hue::Faint))),
            ("waiting", badge_style(Badge::Queued, selected, palette)),
        ]
    }

    #[test]
    fn a_painted_lane_row_hues_its_held_free_and_waiting_runs() {
        // Read off the **buffer**: the four runs inside a lane's `Usage` field take
        // the roles the badges two rows above already state — a held `◆` is a lane-mate badged
        // `▶ Busy`, a waiting `◇` one badged `▷ Queued`, and a free `▯` is nothing, so it
        // recedes; the `╎` fence between the two runs is nothing either, so it recedes with
        // them. Every expectation is **asked** from `usage_roles`, never re-typed as a colour,
        // and the looks that must differ are asserted pairwise-distinct in the same row so a
        // whole-line tint cannot pass. One row per lane shape: a package-qualified and a
        // separator-less lane, one narrowed under its holders (its extra `◆` paints like the one
        // beside it), a paused one with a waiter (the door and its pip, nothing inside), a paused
        // one holding nothing (no hue at all), and the selected lane on its bar.
        let (w, h) = (110u16, 21u16);
        let run = |glyph: &str, n: usize| glyph.repeat(n);
        let held = run(layout::QUEUE_CELL_HELD, 2);
        let free = run(layout::QUEUE_CELL_FREE, 1);
        let pip = run(layout::QUEUE_PIP_WAITING, 1);
        let (held, free, pip) = (held.as_str(), free.as_str(), pip.as_str());
        let (fence, door) = (layout::QUEUE_FENCE, layout::QUEUE_FENCE_LEAD);
        // (board, lane, selected, the model's (capacity, held) fold, [held, free, fence, waiting])
        let cases = [
            (
                stamped_queue_board(w),
                "ops.gpu",
                false,
                (3, 2),
                [held, free, fence, pip],
            ),
            (
                sepless_lane_board(w),
                "bulk",
                false,
                (3, 2),
                [held, free, fence, pip],
            ),
            (
                over_held_lane_board(w),
                "ops.gpu",
                false,
                (1, 2),
                [held, "", fence, pip],
            ),
            (
                paused_lane_with_waiters_board(w),
                "ops.io",
                false,
                (0, 0),
                ["", "", door, pip],
            ),
            (
                paused_lane_board(w),
                "ops.io",
                false,
                (0, 0),
                ["", "", "", ""],
            ),
            (
                stamped_queue_board(w),
                "ops.gpu",
                true,
                (3, 2),
                [held, free, fence, pip],
            ),
        ];
        for (mut m, lane, selected, (capacity, holders), want) in cases {
            let at = format!("{lane} (selected={selected})");
            let fold = m
                .queue_lanes()
                .into_iter()
                .find(|l| l.lane == lane)
                .map(|l| (l.capacity, l.held));
            assert_eq!(fold, Some((capacity, holders)), "{at}: the fixture's fold");
            let d = lane_row(&list_view(&m, m.started, stock()), lane).0;
            if selected {
                m.select_index(d);
            }
            // Each depth lays its own view: the 24-bit lead is one cell narrower.
            for palette in [Palette::Ansi, Palette::Night, Palette::Plain] {
                let at = format!("{at} ({palette:?})");
                let view = list_view(&stamped_depth(&m, palette), m.started, stock());
                assert_eq!(view.selected == Some(d), selected, "{at}: the cursor");
                let row = &view.rows[d];
                let usage = lane_usage(row);
                let ranges = [&usage.held, &usage.free, &usage.fence, &usage.waiting];
                // The ranges slice the glyph runs they claim, built from the constants, so the
                // render half below cannot be reading the wrong cells…
                let sliced = ranges.map(|r| &row.service[r.clone()]);
                assert_eq!(
                    sliced, want,
                    "{at}: the ranges miss the bar: {:?}",
                    row.service
                );
                // …and a lane drawing no bar keeps every empty run at the field's own offset.
                if usage.held.is_empty() {
                    for r in ranges.iter().filter(|r| r.is_empty()) {
                        assert_eq!(
                            **r,
                            usage.held.start..usage.held.start,
                            "{at}: an empty run moved"
                        );
                    }
                }
                // The displayed name's span and the door-to-pip field, in screen columns: the only
                // places a `DIM` on a line holding no cell is legitimate.
                let cols =
                    |r: Range<usize>| row.service[..r.start].width()..row.service[..r.end].width();
                let name = cols(row.name_range.clone());
                let field = cols(usage.fence.start..usage.waiting.end);
                let terminal = render_list_buf(&m, w, h, palette);
                let buf = terminal.backend().buffer();
                let y = LIST_TITLE_ROWS + 1 + d as u16;
                let line = row_text(buf, y, w);
                // The night ground fills whatever fg the row and the run leave unset.
                let row_look = row_style(selected, palette).patch(tone_style(palette, Tone::Text));
                // Every drawn run paints in exactly its role's style; an empty one is skipped,
                // since `assert_usage_run` refuses a vacuous run.
                let seen: Vec<Option<(Color, Modifier)>> = usage_roles(selected, palette)
                    .into_iter()
                    .zip(ranges)
                    .map(|((what, style), range)| {
                        (!range.is_empty()).then(|| {
                            let at = format!("{at} {what}");
                            assert_usage_run(buf, y, &row.service, range, style, row_look, &at)
                        })
                    })
                    .collect();
                let [held, free, fence, waiting] = seen[..] else {
                    unreachable!("four runs")
                };
                // Three roles, three *different* looks, in one row. Under `Plain` two of them
                // share a fg and are told apart by weight alone, which is why the pair is the
                // unit of comparison. Below 24-bit the fence is not a fourth look — it recedes
                // with the free cells — so it stands in for them where the free run is empty. At
                // 24-bit, off the bar, it is faint and the free cells take a darker tone of
                // their own.
                for trio in [[held, free, waiting], [held, fence, waiting]] {
                    let drawn: Vec<_> = trio.into_iter().flatten().collect();
                    for (i, a) in drawn.iter().enumerate() {
                        for b in &drawn[i + 1..] {
                            assert_ne!(a, b, "{at}: two runs paint alike: {seen:?}");
                        }
                    }
                }
                let night_off_bar = palette.truecolor() && !selected;
                if let (Some(fence), Some(free)) = (fence, free) {
                    if night_off_bar {
                        assert_ne!(
                            fence, free,
                            "{at}: the fence and the free cells paint alike"
                        );
                    } else {
                        assert_eq!(
                            fence, free,
                            "{at}: the fence stopped receding with the free cells"
                        );
                    }
                }
                // The partition still rebuilds the composed line byte for byte: a run out of
                // order degrades the whole cell to one flat, colourless span behind a
                // `debug_assert`, a silent loss of every hue above.
                let spans =
                    queue_lane_spans(&row.service, usage, lane_counts(row), selected, palette);
                let rebuilt: String = spans.iter().map(|s| s.content.as_ref()).collect();
                assert_eq!(
                    rebuilt, row.service,
                    "{at}: the spans do not rebuild the line"
                );
                if seen.iter().any(Option::is_some) {
                    assert!(spans.len() > 1, "{at}: one flat span: {spans:?}");
                }
                assert_eq!(
                    line.trim_end(),
                    as_painted(&row.service).trim_end(),
                    "{at}: the line moved"
                );
                if held.is_none() {
                    // No held cell was drawn, so no cell may wear one's weight. A lane no run
                    // holds, off the bar and below 24-bit, wears the stopped row's whole-line
                    // `DIM` on every column. Any other lane's `DIM` stays inside the name or
                    // the door-to-pip field it was composed into.
                    let whole_line_dim =
                        lane_counts(row).0 == 0 && !selected && !palette.truecolor();
                    for x in 0..row.service.width() {
                        let cell = buf.cell((x as u16, y)).expect("a painted cell");
                        assert!(
                            !cell.modifier.contains(Modifier::BOLD),
                            "{at}: column {x} wears a held cell's weight: {line:?}"
                        );
                        if whole_line_dim {
                            assert!(
                                cell.modifier.contains(Modifier::DIM),
                                "{at}: column {x} lost the stopped row's whole-line DIM: {line:?}"
                            );
                        } else {
                            assert!(
                                !cell.modifier.contains(Modifier::DIM)
                                    || name.contains(&x)
                                    || field.contains(&x),
                                "{at}: column {x} wears a step of its own: {line:?}"
                            );
                        }
                    }
                }
                if !selected {
                    continue;
                }
                // On the bar each helper's on-bar leg applies: held and the pips keep their
                // weight and step, while the free cell keeps receding without sinking a
                // `DarkGray` into the blue — it takes the row's fg and drops the row's BOLD. At
                // 24-bit a pip's step is its purple, which the pairwise fold above holds apart.
                let (held, free, waiting) = (held.unwrap(), free.unwrap(), waiting.unwrap());
                assert!(
                    held.1.contains(Modifier::BOLD),
                    "{at}: a held cell lost its weight"
                );
                assert!(
                    palette.truecolor() || waiting.1.contains(Modifier::DIM),
                    "{at}: a pip lost its step"
                );
                assert!(
                    free.1.contains(Modifier::DIM),
                    "{at}: the free cell stopped receding"
                );
                if palette.on() {
                    assert_eq!(free.0, row_look.fg.unwrap_or(Color::Reset), "{at}: free fg");
                    assert!(
                        !free.1.contains(Modifier::BOLD),
                        "{at}: the free cell kept BOLD"
                    );
                } else {
                    assert_eq!(free.0, palette.always_hue(Hue::Faint), "{at}: free fg");
                }
                // …and the bar runs the **whole** table width: the section escapes the grid,
                // so its overpaint carries the style or the bar would stop at the emptied
                // `Service` cell. The column a wide glyph *covers* is exempt — ratatui blanks it
                // and its diff never emits it — so a wide glyph owns both columns.
                for x in 0..w {
                    if x > 0 && buf.cell((x - 1, y)).is_some_and(|c| c.symbol().width() > 1) {
                        continue;
                    }
                    let cell = buf.cell((x, y)).expect("a painted cell");
                    assert_eq!(
                        (cell.bg, cell.modifier.contains(Modifier::REVERSED)),
                        (
                            row_look.bg.unwrap_or(cell.bg),
                            row_look.add_modifier.contains(Modifier::REVERSED)
                        ),
                        "{at}: the selection bar stops at column {x}: {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_lane_no_run_holds_recedes_as_a_stopped_row_in_every_palette() {
        // Read off the **buffer** in all four palettes: a lane whose `Held` count is 0 draws its
        // name and its zero counts in the look a stopped service row has, the one `lonely`
        // beside it wears, and lights up again as soon as one run holds it. On the selection bar
        // the recede lifts, exactly as a selected stopped row's does. The expectations are asked
        // of `row_line_style`, `row_style` and `usage_roles`, never typed as a colour.
        let (w, h) = (110u16, 21u16);
        let weight = Modifier::BOLD | Modifier::DIM;
        let fold = |style: Style| {
            (
                style.fg.unwrap_or(Color::Reset),
                style.add_modifier & weight,
            )
        };
        for palette in [Palette::Plain, Palette::Ansi, Palette::Night, Palette::Day] {
            let at = format!("ops.gpu ({palette:?})");
            let board = |held: usize, selected: bool| {
                let mut m = stamped_queue_board(w);
                for card in m.cards.iter_mut().filter(|c| c.name == "lonely") {
                    card.badge = Badge::Stopped;
                }
                crate::model::testkit::set_lane(&mut m, "ops.gpu", 3, held, 0);
                let view = list_view(&stamped_depth(&m, palette), m.started, stock());
                let d = lane_row(&view, "ops.gpu").0;
                if selected {
                    m.select_index(d);
                }
                m
            };
            for (held, selected) in [(0usize, false), (1, false), (0, true)] {
                let at = format!("{at} held {held} selected={selected}");
                let model = board(held, selected);
                // Each palette lays its own view: the 24-bit lead is one cell narrower.
                let view = list_view(&stamped_depth(&model, palette), model.started, stock());
                let (lane_at, row) = lane_row(&view, "ops.gpu");
                let lonely = view
                    .rows
                    .iter()
                    .position(|r| r.name == "lonely")
                    .expect("the `lonely` row");
                assert_eq!(view.selected == Some(lane_at), selected, "{at}: the cursor");
                assert_ne!(view.selected, Some(lonely), "{at}: the cursor is on lonely");
                assert_eq!(lane_counts(row), (held, 0), "{at}: the counts");
                let usage = lane_usage(row);
                let terminal = render_list_buf(&model, w, h, palette);
                let buf = terminal.backend().buffer();
                let y = LIST_TITLE_ROWS + 1 + lane_at as u16;
                let screen = |range: &Range<usize>| {
                    let start = row.service[..range.start].width() as u16;
                    start..start + row.service[range.clone()].width() as u16
                };
                let cells = |range: &Range<usize>| -> Vec<(Color, Modifier)> {
                    screen(range)
                        .map(|x| {
                            let cell = buf.cell((x, y)).expect("a painted cell");
                            (cell.fg, cell.modifier & weight)
                        })
                        .collect()
                };
                let name = cells(&row.name_range);
                let held_count = cells(&usage.held_count);
                let waiting_count = cells(&usage.waiting_count);
                assert!(
                    !name.is_empty() && !held_count.is_empty() && !waiting_count.is_empty(),
                    "{at}: a vacuous look: {name:?} {held_count:?} {waiting_count:?}"
                );
                let line_dim = |x: usize| {
                    buf.cell((x as u16, y))
                        .expect("a painted cell")
                        .modifier
                        .contains(Modifier::DIM)
                };
                match (held, selected) {
                    // (a) No run holds it and the cursor is elsewhere: the stopped row's look.
                    (0, false) => {
                        assert_eq!(
                            lane_line_style(0, false, palette),
                            row_line_style(Badge::Stopped, false, palette),
                            "{at}: the lane's line style"
                        );
                        let stopped = fold(row_line_style(Badge::Stopped, false, palette));
                        let ly = needle_row(buf, w, h, "lonely");
                        let lx = needle_col(buf, ly, w, "lonely", false);
                        let lonely_name: Vec<(Color, Modifier)> = (lx..lx + 6)
                            .map(|x| {
                                let cell = buf.cell((x, ly)).expect("a painted cell");
                                (cell.fg, cell.modifier & weight)
                            })
                            .collect();
                        for (what, run) in [
                            ("name", &name),
                            ("held count", &held_count),
                            ("waiting count", &waiting_count),
                        ] {
                            for (i, look) in run.iter().enumerate() {
                                assert_eq!(*look, stopped, "{at}: {what} cell {i}");
                                assert_eq!(
                                    *look, lonely_name[0],
                                    "{at}: {what} cell {i} is not a stopped row's"
                                );
                            }
                        }
                        assert!(
                            lonely_name.iter().all(|look| *look == stopped),
                            "{at}: lonely's name: {lonely_name:?}"
                        );
                        for x in 0..row.service.width() {
                            assert_eq!(
                                line_dim(x),
                                !palette.truecolor(),
                                "{at}: column {x}'s DIM: {:?}",
                                row_text(buf, y, w)
                            );
                        }
                    }
                    // (b) One run holds it: today's look, at full weight.
                    (_, false) => {
                        assert_eq!(
                            lane_line_style(held, false, palette),
                            row_style(false, palette),
                            "{at}: the lane's line style"
                        );
                        let row_look =
                            row_style(false, palette).patch(tone_style(palette, Tone::Text));
                        let want = fold(row_look);
                        assert!(
                            !want.1.contains(Modifier::DIM),
                            "{at}: a lit lane is not dim"
                        );
                        assert_ne!(
                            want,
                            fold(row_line_style(Badge::Stopped, false, palette)),
                            "{at}: lit and receded look alike"
                        );
                        for (what, run) in [("name", &name), ("waiting count", &waiting_count)] {
                            for (i, look) in run.iter().enumerate() {
                                assert_eq!(*look, want, "{at}: {what} cell {i}");
                            }
                        }
                        assert_usage_run(
                            buf,
                            y,
                            &row.service,
                            &usage.held,
                            usage_roles(false, palette)[0].1,
                            row_look,
                            &format!("{at} held run"),
                        );
                    }
                    // (c) The cursor is on the idle lane: the bar lifts the recede.
                    (_, true) => {
                        assert_eq!(
                            lane_line_style(0, true, palette),
                            row_style(true, palette),
                            "{at}: the lane's line style"
                        );
                        let bar = row_style(true, palette);
                        let faint = palette.hue(Hue::Faint);
                        for (i, look) in name.iter().enumerate() {
                            assert!(!look.1.contains(Modifier::DIM), "{at}: name cell {i} dim");
                            assert_ne!(Some(look.0), faint, "{at}: name cell {i} is faint");
                            let cell = buf.cell((screen(&row.name_range).start + i as u16, y));
                            let cell = cell.expect("a painted cell");
                            assert_eq!(
                                cell.bg,
                                bar.bg.unwrap_or(cell.bg),
                                "{at}: name cell {i}'s bar"
                            );
                        }
                        let row_look = bar.patch(tone_style(palette, Tone::Text));
                        assert_usage_run(
                            buf,
                            y,
                            &row.service,
                            &usage.free,
                            usage_roles(true, palette)[1].1,
                            row_look,
                            &format!("{at} free run"),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_lane_draws_its_runs_as_the_service_marks_in_every_palette() {
        // Read off the **buffer** in all four palettes: a lane three wide with two runs holding
        // it and four waiting draws two executing `◆`, one free `▯`, the door and four parked
        // `◇`, the marks a service row wears running and parked. The diamonds keep the lane's
        // own hues, `▶ Busy`'s and `▷ Queued`'s as `usage_roles` asks for them and not a row
        // mark's, and the free cell recedes, so it never reads as a service. The adversarial
        // board, with its wide-CJK and long service names, rides along.
        let (w, h) = (110u16, 21u16);
        let board = crowded_lane_board(w);
        let want = "◆◆▯ ╎ ◇◇◇◇";
        for palette in [Palette::Plain, Palette::Ansi, Palette::Night, Palette::Day] {
            let at = format!("ops.gpu ({palette:?})");
            let view = list_view(&stamped_depth(&board, palette), board.started, stock());
            let (index, row) = lane_row(&view, "ops.gpu");
            assert_ne!(
                view.selected,
                Some(index),
                "{at}: the lane is off the cursor"
            );
            assert_eq!(lane_counts(row), (2, 4), "{at}: the counts");
            let usage = lane_usage(row);
            let terminal = render_list_buf(&board, w, h, palette);
            let buf = terminal.backend().buffer();
            let y = LIST_TITLE_ROWS + 1 + index as u16;
            // The field as painted, cell by cell from the column the held run starts at.
            let start = row.service[..usage.held.start].width() as u16;
            let field: String = (start..start + want.width() as u16)
                .map(|col| glyph(buf, col, y))
                .collect();
            assert_eq!(field, want, "{at}: the field: {:?}", row_text(buf, y, w));
            let row_look = row_style(false, palette).patch(tone_style(palette, Tone::Text));
            let ranges = [&usage.held, &usage.free, &usage.fence, &usage.waiting];
            let looks: Vec<(Color, Modifier)> = usage_roles(false, palette)
                .into_iter()
                .zip(ranges)
                .map(|((what, style), range)| {
                    let at = format!("{at} {what}");
                    assert_usage_run(buf, y, &row.service, range, style, row_look, &at)
                })
                .collect();
            let [held, free, _, waiting] = looks[..] else {
                unreachable!("four runs")
            };
            assert!(
                held != waiting && free != held && free != waiting,
                "{at}: two runs paint alike: {looks:?}"
            );
        }
    }

    #[test]
    fn the_queues_section_renders_its_own_table() {
        // On a real backend over the adversarial fixture: the section paints its own
        // five-column table from the table's **column 0** — a bold header row of Title-case
        // labels, then one line per lane with every cell under its own label — and the bare
        // word `Queues` is nowhere on the screen.
        use ratatui::backend::TestBackend;
        // One row taller than the section's rows need, so the added blank separator cannot
        // push the last lane off the bottom.
        let (w, h) = (110u16, 21u16);
        let m = stamped_queue_board(w);
        let view = list_view(&m, m.started, stock());
        let mut state = TableState::default();
        state.select(view.selected);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_list(frame, &view, &mut state, m.run_state, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        let lines: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
        let painted: Vec<&str> = lines.iter().map(|l| l.trim_end()).collect();
        for line in &painted {
            assert!(
                !line.contains("Queues"),
                "the retired section word is still on screen: {painted:#?}"
            );
        }
        // The section's own ladder, folded off the board the way `list_view` folds it: the
        // widest lane name and the stamped content width, never a literal.
        let cols = layout::queue_cols(
            m.list_content_width(),
            m.queue_lanes()
                .iter()
                .map(|lane| lane.lane.width())
                .max()
                .expect("the fixture's lanes"),
        );
        let section = layout::queue_header_line(cols);
        let header = painted
            .iter()
            .position(|l| *l == section)
            .unwrap_or_else(|| panic!("the section's header row {section:?}: {painted:#?}"));
        // The separator, which is the section's whole point: one blank body line immediately
        // above the header row, and a real service row above *that* — so the section never
        // butts against the last service and reads as one more tree row.
        assert!(
            painted[header - 1].is_empty(),
            "no blank row above the section: {painted:#?}"
        );
        assert!(
            painted[header - 2].contains("lonely"),
            "the blank row does not separate the last service row: {painted:#?}"
        );
        // The header row starts at the table's own column 0 and every cell of it is bold — the
        // weight `render_list` gives the list's own column-header row.
        let y = header as u16;
        for x in 0..section.width() as u16 {
            assert!(
                buf.cell((x, y))
                    .is_some_and(|c| c.modifier.contains(Modifier::BOLD)),
                "the header row is not bold at column {x}: {section:?}"
            );
        }
        // On a real backend: at 110 columns the section **fills** them — the header line is
        // exactly the list's content width, its last column (`Waiting`, 7 wide and full) ending
        // on the terminal's right edge rather than parking the remainder there.
        assert_eq!(
            section.width(),
            usize::from(w),
            "the section stopped short of the screen: {section:?}"
        );
        // The three lanes, in order, each as one whole composed line at column 0 — the name
        // column fit to the board's own `ops.gpu`, the slack spent on `Usage` alone, and every
        // count flush at its own header's first letter: `wide`'s two-digit `12` opens in the
        // same screen column as `ops.gpu`'s one-digit `3` above it. `wide` is capacity 12,
        // which draws one cell per unit of capacity with room to spare, never a **blank**
        // field. Read off the buffer: the one-cell `≡` lead and its single space are two
        // columns, exactly as the layout composes them.
        for (i, want) in [
            "≡ ops.gpu   ◆◆▯ ╎ ◇                                                                  3          2      1",
            "≡ ops.io    ▯                                                                        1          0      0",
            "≡ wide      ▯▯▯▯▯▯▯▯▯▯▯▯                                                             12         0      0",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(painted[header + 1 + i], want, "lane {i}: {painted:#?}");
        }
        // Every column of every lane line starts under its header's label — measured off the
        // painted screen, not off the composer, so a rect that started anywhere but column 0
        // fails here.
        for label in ["Queue", "Usage", "Capacity", "Held", "Waiting"] {
            let at = section.find(label).expect("the label");
            assert_eq!(
                painted[header].find(label),
                Some(at),
                "{label:?} did not paint at its own column"
            );
        }
        // …and nothing of the list's own grid reaches the section: the section's second column
        // stands on **its own** ladder — the board's longest lane name plus one gutter — and
        // lands on none of the list's own column origins. Asserted in that shape rather than as
        // "`State` sits right of `Usage`", which was only ever true of the widths the two
        // ladders happened to hold: both tables stretch now, and either may pass the other.
        let usage_x = section.find("Usage").expect("the Usage label");
        assert_eq!(
            usage_x,
            cols.name + COLUMN_SPACING as usize,
            "the section's second column is off its own ladder: {section:?}"
        );
        let head = header_line(buf, w);
        for label in ["Service", "State", "Trigger", "Last Activity", "Next Run"] {
            assert_ne!(
                head.find(label).expect("a list column header"),
                usage_x,
                "the section is still pinned to the list's grid at {label:?}: {head:?}"
            );
        }
    }

    #[test]
    fn both_overpaint_passes_still_land_with_the_separator_in_the_sequence() {
        // The separator is a genuine row in the flattened sequence and one screen line, so
        // neither grid-escaping pass has to know about it: a peek rail and a queue-section line
        // each land on `1 + d` for that row's own index `d` in `view.rows`, with the blank row
        // sitting between them. Observed on a real backend over the adversarial fixture, with
        // one service peeked so both passes have something to paint at once.
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let (w, h) = (110u16, 24u16);
        let mut m = stamped_queue_board(w);
        m.apply_trace(
            "lonely",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "tools/bcx --locked".into(),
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
        // Peek `lonely` — the un-namespaced service that sits last, directly above the
        // section — so the peek run, the separator and the section are consecutive rows.
        m.select_initial();
        let lonely = m
            .visible_rows()
            .iter()
            .position(|r| matches!(r, crate::model::VisibleRow::Service { card, .. } if card.name == "lonely"))
            .expect("the un-namespaced service row");
        m.select_index(lonely);
        m.apply_intent(UiIntent::ToggleCollapse);
        let view = list_view(&m, m.started, stock());
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        // Both passes index a row by its own position in `view.rows`, and the offset is 0 at
        // this height, so row `d` paints on `LIST_TITLE_ROWS + 1 + d`.
        let line_of = |d: usize| row_text(buf, LIST_TITLE_ROWS + 1 + d as u16, w);
        let mut peeks = 0;
        let mut lanes = 0;
        let mut headers = 0;
        for (d, row) in view.rows.iter().enumerate() {
            let line = line_of(d);
            match &row.kind {
                RowKind::Peek { status: Some(_) } => {
                    peeks += 1;
                    assert!(
                        line.contains("tools/bcx --locked"),
                        "the peek rail landed off row {d}: {line:?}"
                    );
                }
                RowKind::Queue { .. } => {
                    lanes += 1;
                    assert_eq!(
                        line.trim_end(),
                        as_painted(&row.service).trim_end(),
                        "a lane landed off row {d}"
                    );
                }
                RowKind::QueuesHeader => {
                    headers += 1;
                    assert_eq!(
                        line.trim_end(),
                        row.service,
                        "the header landed off row {d}"
                    );
                }
                RowKind::Spacer => assert!(
                    line.trim().is_empty(),
                    "the separator painted something on row {d}: {line:?}"
                ),
                _ => {}
            }
        }
        assert_eq!(
            (peeks, lanes, headers),
            (1, 3, 1),
            "both passes had work to do"
        );
    }

    #[test]
    fn every_lane_paints_its_whole_row_from_its_own_floor_up() {
        // The section's floor is **its own** — the folded name column plus the 48
        // cells its four fixed columns and their gaps cost — not the list's shed ladder. At and
        // above that width every lane paints whole with no eliding `…`; one column below it,
        // the name column loses a cell and the names elide (the numbers never do).
        //
        // Driven on the adversarial fixture *and* on the long-named variant, whose lane name
        // could hold the `Service` column at its cap — each at its own floor, derived below
        // from that fixture's own lane names.
        let painted = |m: &DashboardModel, w: u16| -> Vec<String> {
            let view = list_view(m, m.started, stock());
            let terminal = render_list_buf(m, w, 24, Palette::Plain);
            let buf = terminal.backend().buffer();
            view.rows
                .iter()
                .enumerate()
                .filter(|(_, row)| matches!(row.kind, RowKind::Queue { .. }))
                .map(|(d, _)| row_text(buf, LIST_TITLE_ROWS + 1 + d as u16, w))
                .collect()
        };
        for build in [stamped_queue_board, long_lane_board] {
            // The fixture's **own** floor, derived from its lane names rather than from
            // `queue_cols` — whose name column is the fit over exactly those names, so
            // deriving the floor from it would assert the tautology `w == w`.
            let widest = build(200)
                .queue_lanes()
                .iter()
                .map(|lane| lane.lane.width())
                .max()
                .expect("the fixture's lanes");
            let floor = (layout::queue_prefix_w() + widest + layout::queue_floor_cols()) as u16;
            for w in [floor, floor + 1, 200] {
                let m = build(w);
                let lanes = painted(&m, w);
                assert_eq!(lanes.len(), 3, "{w} cols: the fixture's three lanes");
                for (line, row) in lanes.iter().zip(
                    list_view(&m, m.started, stock())
                        .rows
                        .iter()
                        .filter(|r| matches!(r.kind, RowKind::Queue { .. })),
                ) {
                    assert_eq!(
                        line.trim_end(),
                        as_painted(&row.service).trim_end(),
                        "{w} cols: a lane row clipped"
                    );
                    assert!(!line.contains('…'), "{w} cols: a lane elided: {line:?}");
                }
            }
            // One column below the floor the name column gives up a cell, so the board's
            // **longest** lane name elides — the accepted trade — while every number still
            // paints: the `Queue` column is the only one the squeeze can reach.
            let narrow = build(floor - 1);
            let lines = painted(&narrow, floor - 1);
            assert!(
                lines.iter().any(|l| l.contains('…')),
                "{} columns should be past the floor: {lines:?}",
                floor - 1
            );
            for line in &lines {
                // Every lane line ends with its `Waiting` count now that the pips ride in the
                // `Usage` field, so a surviving digit at the end *is* the surviving number
                // cell — a stronger claim than the two-glyph allowlist the split placement
                // needed.
                assert!(
                    line.trim_end().ends_with(|c: char| c.is_ascii_digit()),
                    "{} columns: a number cell was elided: {line:?}",
                    floor - 1
                );
            }
        }
    }

    #[test]
    fn the_service_column_ignores_the_longest_lane_name() {
        // A lane row keeps **no** `Service` cell (it joins the real peek at zero), so a lane name
        // far longer than every service name on the board leaves the `Service` column — and the
        // whole grid's geometry with it — exactly where it was.
        let (w, h) = (110u16, 21u16);
        let plain = stamped_queue_board(w);
        let renamed = long_lane_board(w);
        let before = list_view(&plain, plain.started, stock());
        let after = list_view(&renamed, renamed.started, stock());
        let lane = after
            .rows
            .iter()
            .find(|r| r.name == "ops.an-extremely-long-lane-name-indeed-yes")
            .expect("the renamed lane row");
        assert_eq!(
            service_cell_content_width(lane),
            0,
            "a lane row measures nothing in the `Service` column"
        );
        assert_eq!(
            after.service_content_width, before.service_content_width,
            "the longest lane name widened the `Service` column"
        );
        // …and the rendered grid agrees: the `State` column's screen x does not move.
        let state_x = |m: &DashboardModel| {
            let terminal = render_list_buf(m, w, h, Palette::Plain);
            header_line(terminal.backend().buffer(), w)
                .find("State")
                .expect("the State column header")
        };
        assert_eq!(state_x(&renamed), state_x(&plain));
        // The section's own half, read off the **painted** header row: the lane rename
        // slides `Usage` — the sink opens after the longest lane name — and moves none of
        // the three counts, whose origins are a function of the width alone. A content-fit
        // table would move whole on this rename, counts included.
        let section = |m: &DashboardModel| {
            let terminal = render_list_buf(m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| row_text(buf, y, w))
                .find(|line| line.trim_end().starts_with("Queue "))
                .expect("the section's header row")
        };
        let (renamed_head, plain_head) = (section(&renamed), section(&plain));
        for label in ["Capacity", "Held", "Waiting"] {
            assert_eq!(
                renamed_head.find(label),
                plain_head.find(label),
                "the longest lane name moved the section's {label:?} column"
            );
        }
        assert_ne!(
            renamed_head.find("Usage"),
            plain_head.find("Usage"),
            "the bar did not follow the lane name it belongs to: {renamed_head:?}"
        );
    }

    #[test]
    fn elide_spans_cuts_at_the_budget_with_one_ellipsis() {
        // The clip `render_queue_rows` fits its composed line with. A line that fits comes back
        // **unchanged** — same spans, same styles — which is what keeps the bar's byte
        // partition intact at every width the whole line paints at; one that overruns is cut
        // span-wise, ending in a single `…` in the style of the span it cut.
        let styled = Style::default().add_modifier(Modifier::BOLD);
        let spans = || {
            vec![
                Span::raw("≡ 監視.gpu   ".to_owned()),
                Span::styled("◆◆", styled),
                Span::raw("▯ ╎ ◇".to_owned()),
            ]
        };
        let whole: String = spans().iter().map(|s| s.content.to_string()).collect();
        let full = whole.width();
        assert_eq!(
            elide_spans(spans(), full),
            spans(),
            "a fitting line is untouched"
        );
        assert_eq!(
            elide_spans(spans(), full + 10),
            spans(),
            "a roomy budget is untouched"
        );
        for budget in 1..full {
            let cut = elide_spans(spans(), budget);
            let text: String = cut.iter().map(|s| s.content.to_string()).collect();
            // The parity that matters: clipping the spans says exactly what clipping the
            // string through the shared helper says — same text, at every width — so the
            // section elides from the right the way the band always did, styles intact.
            assert_eq!(
                text,
                treeview::truncate_width(&whole, budget),
                "budget {budget}: the span clip and the shared helper disagree"
            );
            assert!(
                text.width() <= budget,
                "budget {budget}: the clip overran: {text:?}"
            );
            assert_eq!(
                text.matches('…').count(),
                1,
                "budget {budget}: not exactly one ellipsis: {text:?}"
            );
            // Every surviving span keeps its own style — the held run stays hued wherever it
            // still paints.
            for span in &cut {
                if span.content.contains('◆') {
                    assert_eq!(
                        span.style, styled,
                        "budget {budget}: the held run's style was flattened"
                    );
                }
            }
        }
        // A zero budget paints nothing rather than an ellipsis it has no cell for.
        assert_eq!(elide_spans(spans(), 0), [] as [Span<'_>; 0]);
    }

    // ---- ADR-0047 #8 (amended 2026-10-20): a multi-copy family renders as one row --------

    /// The family board's body rows at `w` columns, 250s after its seed — copy 0 of
    /// `selfdev.develop` has run `4m 10s` — each trimmed of its trailing blank cells.
    fn family_body(m: &DashboardModel, w: u16) -> Vec<String> {
        body_rows(m, m.started + Duration::from_secs(250), w, 14)
            .into_iter()
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    /// The `State` cell of every body row of `m` at `w` columns, `now`, sliced off the grid at
    /// the `State` header's x and trimmed; `""` on a row without one (a group header, the lane).
    fn state_cells(m: &DashboardModel, now: Instant, w: u16) -> Vec<String> {
        let h = 14;
        let view = list_view(m, now, stock());
        let footer_h = list_footer_lines(&view.footer, w, h, Palette::Plain).len() as u16;
        let terminal = render_list_buf_at(m, now, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let x = header_x(buf, w, Column::State.label()).expect("the State header") as u16;
        (LIST_TITLE_ROWS + 1..h.saturating_sub(footer_h))
            .map(|y| {
                column_slice(buf, w, x, STATE_COL_WIDTH, y)
                    .trim()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_fixed_family_renders_one_row_with_its_count_and_longest_time() {
        // The `n(3)` pool is one row, `develop ×3`, busy as its longest-running copy:
        // copy 0 since the seed (`4m 10s`), not copy 1 since `+70s` (`3m 0s`), and no share of
        // how many copies are busy. A pool down to copy 0 is one row too.
        // The lane under them still counts its two held slots per copy. (A wide glyph's spare
        // cell reads as a space here: `row_text` joins cell symbols.)
        let flat = crate::model::testkit::family_board();
        assert_eq!(
            family_body(&flat, 100),
            [
                "◇ selfdev.discuss                ● Idle                Every 1h",
                "◆ selfdev.develop ×3             ▶ Busy 4m 10s         Every 1h",
                "◇ selfdev.review                 ● Idle                Every 1h",
                "◆ harbour.夜 間 _backup ×1         ▶ Busy 2m 10s         Every 1h",
                "",
                "Queue    Usage              Capacity   Held   Waiting",
                "≡ sel…   ◆◆                 2          2      0",
                "",
                "",
            ]
        );
        let mut grouped = flat.clone();
        grouped.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            family_body(&grouped, 100)[..6],
            [
                "⊟ 📦  selfdev",
                "├─ ◇ discuss                     ● Idle                Every 1h",
                "├─ ◆ develop ×3                  ▶ Busy 4m 10s         Every 1h",
                "└─ ◇ review                      ● Idle                Every 1h",
                "⊟ 📦  harbour",
                "└─ ◆ 夜 間 _backup ×1              ▶ Busy 2m 10s         Every 1h",
            ]
        );
        // The header counts the family as one service, up by its folded badge.
        let header = list_view(&flat, flat.started, stock()).header;
        assert_eq!(
            header.status,
            layout::HeaderStatus::Counts {
                alive: 4,
                total: 4,
                faulted: false
            }
        );
        let mut down = flat.clone();
        for card in down
            .cards
            .iter_mut()
            .filter(|c| c.name.starts_with("selfdev.develop."))
        {
            card.badge = Badge::Stopped;
            card.in_flight_since = None;
        }
        down.regroup_families();
        let header = list_view(&down, down.started, stock()).header;
        assert_eq!(
            header.status,
            layout::HeaderStatus::Counts {
                alive: 3,
                total: 4,
                // Only copies are stopped, cleanly.
                faulted: false
            }
        );
    }

    #[test]
    fn a_family_with_one_busy_copy_reads_busy_and_its_time() {
        // One copy busy since the seed and one idle: the row reads as a single busy service
        // would, `▶ Busy 4m 10s`, with no `1/2` between the label and the clock.
        let mut m = crate::model::testkit::family_board();
        m.cards.retain(|c| c.name != "selfdev.develop.2");
        let idle = m
            .cards
            .iter_mut()
            .find(|c| c.name == "selfdev.develop.1")
            .expect("copy 1");
        idle.badge = Badge::Idle;
        idle.in_flight_since = None;
        m.regroup_families();
        assert_eq!(
            family_body(&m, 100)[1],
            "◆ selfdev.develop ×2             ▶ Busy 4m 10s         Every 1h"
        );
        let cells = state_cells(&m, m.started + Duration::from_secs(250), 100);
        assert!(
            cells.iter().all(|cell| !cell.contains('/')),
            "no State cell carries a share: {cells:?}"
        );
    }

    #[test]
    fn a_family_in_a_timed_state_shows_its_longest_dwell() {
        // A family whose most urgent copy is queued, checking, starting or stopping shows that
        // state and the longest time a copy has been in it — `w.0` entered it at the seed,
        // `w.2` 70s later — and no share, whatever the calmer copy beside them is doing.
        use crate::model::{CardModel, DashboardModel};
        let started = Instant::now();
        let now = started + Duration::from_secs(250);
        let board = |states: [(Badge, Option<u64>); 3]| {
            let cards = states
                .iter()
                .enumerate()
                .map(|(i, (badge, since))| {
                    let mut c = CardModel::seed(format!("w.{i}"), "Every 1h", false);
                    c.badge = *badge;
                    let at = since.map(|s| started + Duration::from_secs(s));
                    if *badge == Badge::Busy {
                        c.in_flight_since = at;
                    }
                    c.state_entered_at = at;
                    c
                })
                .collect();
            DashboardModel::seed("daemon.afk", started, cards)
        };
        for badge in [
            Badge::Queued,
            Badge::Checking,
            Badge::Starting,
            Badge::Stopping,
        ] {
            let m = board([(badge, Some(0)), (Badge::Idle, Some(30)), (badge, Some(70))]);
            assert_eq!(
                state_cells(&m, now, 100)[0],
                format!("{} {} 4m 10s", badge.glyph(), badge.label()),
                "{badge:?}"
            );
        }
        let queued = board([
            (Badge::Queued, Some(0)),
            (Badge::Idle, Some(30)),
            (Badge::Queued, Some(70)),
        ]);
        assert_eq!(state_cells(&queued, now, 100)[0], "▷ Queued 4m 10s");
        // A crash outranks a busy sibling and reads as a crashed single service: the bare
        // badge, with neither a share nor a time.
        let crashed = board([
            (Badge::Crashed, Some(0)),
            (Badge::Busy, Some(70)),
            (Badge::Idle, None),
        ]);
        assert_eq!(
            state_cells(&crashed, now, 100)[0],
            format!("{} Crashed", Badge::Crashed.glyph())
        );
    }

    #[test]
    fn a_family_board_keeps_every_column_where_a_single_board_has_it() {
        // A family's State cell is a single service's, so a board that holds one reserves no
        // extra State width: every column starts where it does on the same board with the
        // family folded down to one service.
        let header_xs = |m: &DashboardModel, w: u16| -> Vec<Option<usize>> {
            let t = render_list_buf_at(m, m.started, w, 14, Palette::Plain);
            ["State", "Trigger", "Last Activity", "Next Run"]
                .iter()
                .map(|label| header_x(t.backend().buffer(), w, label))
                .collect()
        };
        let family = crate::model::testkit::family_board();
        let mut single = family.clone();
        single
            .cards
            .retain(|c| !c.name.starts_with("selfdev.develop.") || c.name == "selfdev.develop.0");
        for card in &mut single.cards {
            if let Some(base) = card.name.strip_suffix(".0") {
                card.name = base.to_owned();
            }
        }
        single.regroup_families();
        assert!(single.cards.iter().all(|c| c.family.is_none()));
        for w in [140u16, 100, stretch_floor()] {
            assert_eq!(header_xs(&family, w), header_xs(&single, w), "{w}");
        }
    }

    #[test]
    fn a_family_footer_gates_each_key_on_any_copy() {
        // On the family row, a key is live when any copy can take it: two busy copies and an
        // idle one leave `t run now` live. With every copy busy it dims, as a busy service's.
        let live = |m: &DashboardModel, label: &str| {
            list_view(m, m.started, stock())
                .footer
                .hints()
                .iter()
                .find_map(|h| match h {
                    Hint::Key { label: l, live, .. } if l == label => Some(*live),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("a {label} cell"))
        };
        let mut m = crate::model::testkit::family_board();
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "selfdev.develop");
        assert!(live(&m, "run now"));
        assert!(live(&m, "stop"));
        m.cards[3].badge = Badge::Busy;
        m.regroup_families();
        assert!(!live(&m, "run now") && live(&m, "stop"));
    }
}
