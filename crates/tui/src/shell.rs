//! The **only effectful module**: the `ratatui`/`crossterm` terminal shell
//! (ADR-0024, ADR-0025).
//!
//! It owns raw-mode enter/leave (an RAII guard restoring the terminal on drop —
//! including during a panic unwind), the redraw of the list view, and keypress
//! reading translated to a [`Control`]. It holds **no** domain logic: the pure core
//! (model, history, sparkline, layout) has zero TTY/`ratatui` deps and this module
//! is the lone place they touch a terminal *and* the lone place `ratatui` appears.
//! It never `unwrap`/`expect`s — every fallible call maps to an [`io::Result`], and
//! the RAII guard always restores the terminal.
//!
//! `ratatui` re-exports the same `crossterm` 0.28 the workspace pins, so the backend
//! and the raw-mode/key calls share one crate version (no clash).

use std::ffi::OsStr;
use std::io::{self, Stdout};
use std::sync::Arc;
use std::time::{Duration, Instant};

use afkd_engine::logclock::LogClock;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::crossterm::{cursor, execute};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, HighlightSpacing, Paragraph, Row as TableRow, Table, TableState,
};
use ratatui::{backend::CrosstermBackend, Terminal};
use unicode_width::UnicodeWidthStr;

use crate::help::help_lines;
use crate::infoview::{info_view, InfoView};
use crate::layout::{
    card_icon, group_icon, list_view, Column, ListView, Row, RowKind, COLUMN_ORDER,
};
use crate::logview::{self, log_view, LogView};
use crate::model::{Badge, DashboardModel, RunState, UiIntent, VisibleRow, RING_CAPACITY_FLOOR};
use crate::sparkline::SparkStyle;
use crate::tracetree::NodeStatus;
use crate::treeview::{
    self, body_gutter, gutter, more_text, status_glyph, BodyKind, BodyRow, TreeRow, TreeView,
    TreeVisibleRow,
};

/// A control the user asked of the shell, handed back to the app.
///
/// `Quit` is returned to the app (ADR-0024 §0.2). `Intent` carries a pure
/// [`UiIntent`] (selection/filter) the caller applies to the model.
/// `StartSelected`/`StopSelected`/`FireSelected` are the per-service control requests
/// (`s`/`x`/`t`,
/// ADR-0026): the shell emits them **neutrally** (it knows no engine control type);
/// the app resolves the selected service name from the model and translates them to
/// an engine `ServiceControl`. `Continue` covers a redraw tick with no actionable key
/// (or a not-yet-wired key, e.g. the `o` log view of a later slice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// The user asked to **gracefully** quit (`q` or Ctrl-C): the app raises the
    /// **first** interrupt onto the existing shutdown machine and the model enters
    /// quitting mode (ADR-0026). The dashboard keeps rendering the drain until the
    /// supervisor finishes.
    Quit,
    /// `s`: start the **selected** service (the app resolves the name + sends the
    /// engine `ServiceControl::Start`). Neutral — no engine type reaches the shell.
    StartSelected,
    /// `x`: stop the **selected** service (the app resolves the name + sends the
    /// engine `ServiceControl::Stop`). Neutral — no engine type reaches the shell.
    StopSelected,
    /// `t`: fire the **selected** service — forces one run of any idle service, whatever
    /// its trigger kind. The app resolves the name + gates it (idle only) and sends the
    /// engine `ServiceControl::Fire`. Neutral — no engine type reaches the shell; a `t`
    /// on a non-idle service is a gated no-op app-side.
    FireSelected,
    /// `Ctrl-R`: reload the config (ADR-0028 cold reload). The app rebuilds against the
    /// retained chokepoint, reconciles against the running set, and applies — neutral
    /// here (no config/engine type reaches the shell).
    Reload,
    /// `r`: restart the **selected** service (ADR-0028). The app stop-and-restarts a
    /// running service onto the current config, stop-and-drops an orphan, or starts a
    /// stopped one — neutral here (the app resolves the selected name + state).
    RestartSelected,
    /// A pure selection/filter intent the caller applies to the model.
    Intent(UiIntent),
    /// No actionable control this tick.
    Continue,
}

/// Best-effort restore of the terminal: show the cursor, leave the alternate screen,
/// and disable raw mode — whatever state it is in. Idempotent (each call is a no-op if
/// already restored) so the RAII [`TermGuard`] drop and the panic hook ([`PanicGuard`])
/// can both run it without a double-restore hazard: leaving an already-left alternate
/// screen and disabling already-disabled raw mode are harmless. Never panics (all
/// errors are swallowed), so it is safe to call from a panic hook and from `Drop`.
fn restore_terminal() {
    let mut out = io::stdout();
    let _ = execute!(out, cursor::Show, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

/// An RAII guard that puts the terminal into raw mode + the alternate screen on
/// creation and restores it on drop. Dropping during a panic unwind still runs, so
/// the terminal is never left in raw mode.
struct TermGuard;

impl TermGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut out = io::stdout();
        if let Err(e) = execute!(out, EnterAlternateScreen, cursor::Hide) {
            // Roll back raw mode if entering the alternate screen failed, so we do
            // not leave the terminal half-configured.
            let _ = disable_raw_mode();
            return Err(e);
        }
        Ok(Self)
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        // Best-effort restore (never panic in drop), shared with the panic hook.
        restore_terminal();
    }
}

/// Whether the terminal-restoring panic hook should **stand down** for the current
/// panic: true when the panicking thread is recovering its own panic — a trigger
/// catching a unit panic to keep polling (ADR-0024) marks that window with an
/// [`afkd_engine::recover::RecoveryScope`]. For those panics the session is still
/// live, so the hook must not restore the terminal (it would drop out of the
/// alternate screen and dump the message into the running dashboard). Only the
/// hook calls this; factored out so the policy is unit-testable without a terminal.
fn panic_hook_stands_down() -> bool {
    afkd_engine::recover::recovering()
}

/// An RAII guard that installs a panic hook restoring the terminal **before** the
/// previous hook prints, for the duration of the interactive session (slice 5).
///
/// Without this, a panic inside the `ratatui` draw loop prints its message onto the
/// **alternate screen**, which [`TermGuard`]'s drop then wipes on the unwind — so the
/// user is dropped back to a silently-restored prompt with no diagnostic. On
/// [`install`](PanicGuard::install) it takes the previous hook and **moves it into** a
/// new hook that runs [`restore_terminal`] (leave the alternate screen, disable raw
/// mode, show the cursor) *first*, then calls the moved-in previous hook — so the panic
/// message lands on the **restored** primary screen where it is visible. Composing with
/// [`TermGuard`] is safe: [`restore_terminal`] is idempotent, so the hook running before
/// `TermGuard`'s drop never double-restores.
///
/// The hook is **process-global** and fires for a panic on *any* thread, including the
/// supervised service threads. A thread that recovers its own panic to keep running (the
/// trello trigger catching a unit panic, ADR-0024) marks that window with a
/// [`RecoveryScope`](afkd_engine::recover::RecoveryScope); the hook consults
/// [`recovering`](afkd_engine::recover::recovering) and stands down for those panics, so a
/// swallowed unit panic never tears the live session's screen down mid-poll.
///
/// On drop the terminal-restoring hook must not outlive the session. The previous hook
/// was **moved into** the installed hook (not cloned — no `Arc`-rebox), so it cannot be
/// handed back verbatim; instead drop reinstalls the **default** hook. That is correct
/// for the one caller: an interactive session owns the process and ends it, so no later
/// code observes the swapped-back hook. Drop only needs to ensure the
/// terminal-restoring hook is gone.
struct PanicGuard;

impl PanicGuard {
    /// Install the terminal-restoring panic hook, moving the previous hook into it so the
    /// panic message still prints (on the restored screen) after the terminal is back.
    fn install() -> Self {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Stand down for a panic the panicking thread is about to catch itself
            // (a trigger swallowing a unit panic to keep polling, ADR-0024): the
            // session is still live, so restoring the terminal here would drop us
            // out of the alternate screen and dump the message into the running
            // dashboard. The thread's `RecoveryScope` marks exactly that window.
            if panic_hook_stands_down() {
                return;
            }
            // Restore the terminal FIRST so the previous hook's message prints on the
            // primary screen, not the about-to-be-wiped alternate screen.
            restore_terminal();
            previous(info);
        }));
        Self
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        // The previous hook was moved into the installed one, so it cannot be handed
        // back verbatim. `take_hook` removes the terminal-restoring hook AND reinstalls
        // the default hook as its documented side effect — exactly what we want, so a
        // single call leaves the default hook in place. Correct for the one caller: an
        // interactive session owns + ends the process, so nothing observes the
        // swapped-back hook.
        let _ = std::panic::take_hook();
    }
}

/// The terminal shell: a `ratatui` redraw + a `crossterm` input surface over the
/// pure list view.
pub struct Shell {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    /// Held only for its `Drop` (restores the terminal); the `ratatui` backend draws
    /// to its own `Stdout` handle.
    _guard: TermGuard,
    /// Held only for its `Drop`: installed on enter so a panic in the draw loop
    /// restores the terminal and prints visibly (slice 5); reinstalls the default hook
    /// on drop. Fields drop in declaration order, so this drops **before** `_guard`;
    /// the order is immaterial here because both restore idempotently (the panic hook
    /// only swaps the hook table; `restore_terminal` is safe to run any number of times).
    _panic_guard: PanicGuard,
    style: SparkStyle,
    /// Whether to emit ANSI color (the `NO_COLOR` convention, resolved once at
    /// [`enter`](Shell::enter)). Color is strictly **additive** over the bold/dim
    /// baseline — with `color == false` every render is byte-for-byte the no-color look.
    color: bool,
    /// The table's scroll/selection state. Synced each frame from the pure model's
    /// selection (via the layout's `selected`) — the model is the source of truth;
    /// this is ratatui's mirror so the `> ` cursor highlight and scrolling follow it.
    table_state: TableState,
    /// Session start, set once at [`enter`](Shell::enter). The sample clock is anchored
    /// here so its floored-second buckets ([`sample_bucket`]) have a fixed phase — a
    /// change-driven paint in between never shifts the phase the way an advance-to-`now`
    /// cursor would under tick jitter.
    anchor: Instant,
    /// The last floored-second bucket a sample was taken in. On each
    /// [`draw`](Shell::draw) the shell gates [`DashboardModel::sample_activity`] on a new
    /// bucket ([`bucket_due`]) so every card's sparkline advances on one steady
    /// [`SAMPLE_CADENCE`] interval, not per-fire. The drive loop reads the **same** clock
    /// through [`heartbeat_due`](Shell::heartbeat_due), so the idle repaint and the sample
    /// can never fall out of phase. The model stays clock-free (it receives `now` as
    /// data); the cadence decision lives here, in the lone effectful module.
    sampled_bucket: u64,
    /// The **civil** clock the run-tree view's *ticking* TOOK is measured against (ADR-0068):
    /// a running node's live elapsed is `now_local() − node.at`, both local civil stamps.
    /// Read once per [`draw_tree`](Shell::draw_tree) and threaded into
    /// [`tree_view`](crate::treeview::tree_view) as data, so the pure layer stays clock-free.
    /// Injected at [`enter`](Shell::enter) (production passes the real `SystemLogClock`), the
    /// same seam the log-line stamping reads.
    clock: Arc<dyn LogClock>,
}

/// How often the shell samples activity onto every card's sparkline ring (point 4): a
/// steady 1 s cadence. The window length now tracks the Activity column width (the ring is
/// sized by [`ring_capacity_for`], floored at the [`RING_CAPACITY_FLOOR`] 256-sample
/// minimum), shared across all services so a column of sparklines is a comparable time
/// series — a wide terminal therefore holds more than the old ~4¼-minute window. Its
/// magnitude (1000 ms) is the per-sample fully-busy ceiling the sparkline scales against
/// (ADR-0036); the `cadence_matches_busy_ceiling` test pins the two together.
const SAMPLE_CADENCE: Duration = Duration::from_secs(1);

/// The list header's leading prefix for a **default-build** model: `afkd <version> · `,
/// where the version is the workspace package version resolved at compile time
/// (`env!("CARGO_PKG_VERSION")`, the same source the CLI `--version` reads). Production
/// now builds the prefix from the model's own `version` field (`afkd top` stamps the
/// daemon's wire version there); this const is the local-build baseline the render tests
/// assert against, so it stays byte-identical to what a default-version model renders.
#[cfg(test)]
const HEADER_PREFIX: &str = concat!("afkd ", env!("CARGO_PKG_VERSION"), " · ");

/// The selection cursor marker drawn left of the highlighted row. Deliberately the
/// **ASCII** `>` (U+003E): it is unambiguously East-Asian-Width 1 and never renders
/// wide / emoji-styled, and it can never be mistaken for the busy state glyph `▶`
/// (U+25B6). A fancier `❯` (U+276F) is EAW=Ambiguous and may render wide or collide
/// visually with `▶`, so the robust marker is ASCII even under the otherwise-Unicode
/// visual language (an intentional, documented override, not a regression).
const SELECTION_MARKER: &str = "> ";

/// The two body lines of the disconnected overlay (ADR-0060), drawn as a centered popup
/// while `afkd top` is detached and re-probing. The board behind it is frozen (the driver
/// pins the render clock), so the overlay is the one moving-looking element the operator
/// sees — it must be unmistakable that the screen is *not* connected. The second line
/// keeps the literal "reconnecting" the `cli` e2e asserts on.
const DISCONNECTED_LINE: &str = "lost connection to the daemon";
const RECONNECTING_LINE: &str = "reconnecting…";

/// The fixed render width of the `Errors` column (still backed by the `fails`
/// identifiers; only the visible header label moved, ADR-0030). It holds a single bare
/// failure count, so it is sized to match the parallel `Runs` column ([`RUNS_COL_WIDTH`])
/// — `fail ≤ fires`, so it can never be wider — and to fit the `"Errors"` header (6
/// columns) exactly. A `Table` cell at `Constraint::Length` is **truncated without an
/// ellipsis**, so the width must hold a realistic multi-digit count (≤ 999999); pinned as
/// a const so [`fails_cell_fits_its_column`] guards it against drift. (The old `· err M`
/// suffix that once forced this to 11 columns is gone under ADR-0030 §B — the swallowed
/// diagnostics live in the info view now, not the list row.)
const FAILS_COL_WIDTH: u16 = 6;

/// The fixed render widths of the list's non-flex columns (ADR-0036), read **only** through
/// [`column_width`] so the `widths` array in [`render_list`] and the Activity flex
/// arithmetic in [`activity_col_width`] share one source — the resolved Activity width can
/// never drift from what the table actually lays out. The `Service` column is content-sized
/// ([`service_col_width`]) and Activity is the lone flex sink ([`ACTIVITY_COL_MIN`]).
///
/// The `State` column width: the glyph + space + widest label (`Starting`/`Stopping`).
const STATE_COL_WIDTH: u16 = 11;
/// The `Trigger` column width.
const TRIGGER_COL_WIDTH: u16 = 16;
/// The `Runs` column width (the bare fire total).
const RUNS_COL_WIDTH: u16 = 6;
/// The `Elapsed` column width (`"elapsed"` is 7 chars, fits).
const ELAPSED_COL_WIDTH: u16 = 8;

/// The flex floor for the `Activity` column (`Constraint::Min`): the single flex sink, so
/// the leftover terminal width lands there. On a terminal wide enough for the budget it
/// resolves to exactly [`activity_col_width`]; a narrower terminal squeezes it toward this
/// floor (the documented tiny-width edge).
const ACTIVITY_COL_MIN: u16 = 12;

/// The cell spacing between adjacent table columns ([`render_list`]'s
/// `Table::column_spacing`), shared with the [`activity_col_width`] arithmetic.
const COLUMN_SPACING: u16 = 1;

/// The widest terminal that renders the **narrow** list layout: at or below this, `Runs`
/// and `Errors` are hidden. Inclusive — 86 hides them, 87 shows them.
///
/// The full seven-column layout reserves `SELECTION_MARKER_WIDTH + 6 gaps + 47 fixed +
/// service_w`, so it needs **~75** columns at [`SERVICE_COL_MIN`] and **~91** at
/// [`SERVICE_COL_MAX`] before `Activity` clears [`ACTIVITY_COL_MIN`]. Anywhere in that
/// ~75–91 band a realistic service name starves the flex sink below its floor and ratatui
/// squeezes the sparkline into uselessness. 86 sits **inside** that band on purpose (a
/// ~15-char name already starves `Activity` there): dropping the two columns returns 14
/// cells — 12 from their `Length`s plus the 2 gaps that vanish with them — which clears
/// the floor for every name length at the boundary. `Runs`/`Errors` are the two safe to
/// drop: both are surfaced in full on the info view, so hiding them is non-lossy.
const NARROW_MAX_WIDTH: u16 = 86;

/// The list columns visible at `term_w`, in [`COLUMN_ORDER`]. **The** definition of the
/// column set: the header row, the `widths` array, the body cells ([`row_cell`]), and the
/// Activity flex arithmetic ([`activity_col_width`]) are all projections of this one
/// iterator, so they cannot drift apart. Purely a function of the terminal width — no
/// hysteresis, no state: resizing across [`NARROW_MAX_WIDTH`] flips the layout and back.
/// **Pure** — unit-tested without a terminal.
fn visible_columns(term_w: u16) -> impl Iterator<Item = Column> {
    let narrow = term_w <= NARROW_MAX_WIDTH;
    COLUMN_ORDER
        .into_iter()
        .filter(move |c| !narrow || !matches!(c, Column::Runs | Column::Errors))
}

/// The list table's visible column count at `term_w`, for the inter-column spacing
/// arithmetic (`column_count(term_w) - 1` gaps).
fn column_count(term_w: u16) -> u16 {
    visible_columns(term_w).count() as u16
}

/// The reserved render width of one column, or `None` for `Activity` — the lone flex sink,
/// which takes whatever the others leave. The named `*_COL_WIDTH` consts land here **once**,
/// so [`render_list`]'s `Constraint`s (via [`column_constraint`]) and
/// [`activity_col_width`]'s budget read the same numbers. **Pure**.
fn column_width(col: Column, service_w: u16) -> Option<u16> {
    match col {
        Column::State => Some(STATE_COL_WIDTH),
        Column::Service => Some(service_w),
        Column::Trigger => Some(TRIGGER_COL_WIDTH),
        Column::Runs => Some(RUNS_COL_WIDTH),
        Column::Errors => Some(FAILS_COL_WIDTH),
        Column::Activity => None,
        Column::Elapsed => Some(ELAPSED_COL_WIDTH),
    }
}

/// The `ratatui` `Constraint` for one column: a fixed `Length` for every reserved column,
/// `Min(ACTIVITY_COL_MIN)` for the flex sink. The lone `ratatui`-typed member of the
/// column family, hence shell-side (ADR-0024).
fn column_constraint(col: Column, service_w: u16) -> Constraint {
    match column_width(col, service_w) {
        Some(w) => Constraint::Length(w),
        None => Constraint::Min(ACTIVITY_COL_MIN),
    }
}

/// The display width of the [`SELECTION_MARKER`] the table reserves left of every row
/// (the highlight symbol is always reserved — the list always carries a selection). The
/// marker is ASCII, so its byte length equals its cell width.
const SELECTION_MARKER_WIDTH: u16 = SELECTION_MARKER.len() as u16;

/// The floor for the content-sized `Service` column ([`service_col_width`]). It must
/// hold the `"Service"` header label (7 cells) plus one cell of breathing room: ratatui
/// `Table` does **not** auto-fit headers, so a narrower column clips the header even with
/// no rows. Kept `≥ 7` and `≤` the old `Min(12)` so the short-name case yields a column
/// *no wider* than before (it shrinks to 8, returning cells to the flex sink).
const SERVICE_COL_MIN: u16 = 8;

/// The ceiling for the content-sized `Service` column. A sane cap so one pathological
/// long name cannot itself reconstitute the old sprawl. Generous for realistic afkd
/// service names; on a narrow terminal a name this long causes acceptable truncation of
/// the flex column (the interpretation's accepted long-name-on-narrow edge case).
const SERVICE_COL_MAX: u16 = 24;

/// The modest padding added to the measured content width before clamping the `Service`
/// column to [`SERVICE_COL_MIN`]/[`SERVICE_COL_MAX`].
const SERVICE_COL_PAD: u16 = 1;

/// The display width of a service row's tree connector (`├─ `/`└─ `, ADR-0066) — three
/// cells prefixing the name in the `Service` cell, measured into
/// [`service_col_width`] so an indented name never clips.
const SERVICE_INDENT_WIDTH: u16 = 3;

impl Shell {
    /// Enter raw mode and the alternate screen, restoring on drop. Renders its
    /// sparklines in `style` — the config-selected (or defaulted) glyph style the
    /// caller resolved (ADR-0036). `clock` is the civil clock the run-tree's ticking
    /// TOOK is measured against (production passes the real `SystemLogClock`).
    pub fn enter(style: SparkStyle, clock: Arc<dyn LogClock>) -> io::Result<Self> {
        // Install the panic hook before raw mode, so even a panic during `Terminal`
        // construction below restores the terminal and prints visibly.
        let panic_guard = PanicGuard::install();
        let guard = TermGuard::enter()?;
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self {
            terminal,
            _guard: guard,
            _panic_guard: panic_guard,
            style,
            color: color_enabled(),
            table_state: TableState::default(),
            anchor: Instant::now(),
            sampled_bucket: 0,
            clock,
        })
    }

    /// Redraw the current view for `model`, measuring uptime/elapsed against
    /// `now`. In the **list** view the header and footer are pinned and the table
    /// flexes (ADR-0025 flex+pin); in the **log** view (ADR-0027) the title and footer
    /// are pinned and the log lines + scrollbar flex. `model` is `&mut` so the log
    /// view can stamp its measured viewport height back onto the model — the pure
    /// scroll math clamps against it (the same data hand-off `now` is).
    pub fn draw(&mut self, model: &mut DashboardModel, now: Instant) -> io::Result<()> {
        // Drive the steady-cadence activity sampling before either view branch, so the
        // sparklines keep advancing even while the log view is open. The model gets
        // `now` as data; the cadence gate (a pure decision) lives here in the shell.
        if bucket_due(self.anchor, now, self.sampled_bucket, SAMPLE_CADENCE) {
            // Quantize the sampled instant onto the cadence grid: hand the model the
            // canonical bucket boundary, not the jittered loop `now`, so a continuously
            // busy service measures exactly `SAMPLE_CADENCE` per interval (ADR-0036). The
            // recorded bucket and the boundary instant come from the *same* index so they
            // stay in lockstep for the next `bucket_due` check.
            let bucket = sample_bucket(self.anchor, now, SAMPLE_CADENCE);
            model.sample_activity(bucket_boundary(self.anchor, bucket, SAMPLE_CADENCE));
            self.sampled_bucket = bucket;
        }
        // Deepen every card's sparkline ring to the live Activity width (a high-water grow,
        // ADR-0036). Symmetric with the sampling above: the shell owns the terminal and hands
        // a plain capacity into the pure model. In `draw` (not `draw_list`) so a resize while
        // the log/info view is open still deepens the rings — the history is there when the
        // user returns to the list.
        let term_w = self.terminal.size()?.width;
        let service_w = service_col_width(model);
        model.set_ring_capacity(ring_capacity_for(term_w, service_w));
        if model.is_info_view() {
            return self.draw_info(model, now);
        }
        if model.is_tree_view() {
            return self.draw_tree(model, now);
        }
        if model.is_log_view() {
            return self.draw_log(model, now);
        }
        self.draw_list(model, now)
    }

    /// Whether the 1 Hz idle heartbeat is due at `now`: a new floored-second bucket has
    /// begun since the last sample. The drive loop reads this to paint at most once per
    /// wall-second when nothing else changed. It reads the **same** clock
    /// (`anchor`/`sampled_bucket`/[`SAMPLE_CADENCE`]) that [`draw`](Shell::draw) samples
    /// on, so a due heartbeat forces the paint that then takes the on-schedule sample —
    /// the repaint and the sample are one clock, never two out-of-phase ones. Trivial
    /// effect-free glue over the tested [`bucket_due`]; touches no terminal (the shell
    /// stays the lone effectful module).
    pub fn heartbeat_due(&self, now: Instant) -> bool {
        bucket_due(self.anchor, now, self.sampled_bucket, SAMPLE_CADENCE)
    }

    /// Render the **list** view (the default, and the log/info fallback). Resolves the
    /// table geometry shell-side and threads it into the pure layer as data (ADR-0036):
    /// the content-sized `service_w` (from the model) and, from it and the terminal width,
    /// the flexing `activity_w`. The sparkline is sized to `activity_w` and the `Service`
    /// `Constraint` uses the same `service_w`, so the cell width the chart is rendered
    /// against and the column the table lays out can never drift.
    fn draw_list(&mut self, model: &DashboardModel, now: Instant) -> io::Result<()> {
        let term_w = self.terminal.size()?.width;
        let service_w = service_col_width(model);
        let activity_w = activity_col_width(term_w, service_w);
        // Geometry is resolved here; the layout still owns the vertical flex/pin.
        let view = list_view(model, now, self.style, activity_w);
        // The run state drives the header dot accent (color path only).
        let run_state = model.run_state;
        let color = self.color;
        // Sync ratatui's TableState selection from the model's selection (the layout
        // already clamped it to the visible set) — model stays the source of truth.
        self.table_state.select(view.selected);
        let table_state = &mut self.table_state;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_list(
                frame,
                &view,
                term_w,
                service_w,
                table_state,
                run_state,
                color,
            );
            render_overlays(frame, overlay, color);
        })?;
        Ok(())
    }

    /// Redraw the per-service log view (ADR-0027). Measures the body geometry from the
    /// terminal size, stamps that viewport height onto the model (so scroll math
    /// clamps right), then lays out and renders the neutral [`LogView`].
    fn draw_log(&mut self, model: &mut DashboardModel, now: Instant) -> io::Result<()> {
        // The content geometry: the pinned title eats a row and the footer eats however
        // many rows its (possibly wrapped) legend takes at this width; what is left is the
        // log body. The footer height is computed from the exact legend `render_log` will
        // render, through the same pure `footer_rows`, so the stamped viewport and the drawn
        // body cannot disagree. A scrollbar rides the last content column, so the line
        // content width is one narrower. Both helpers saturate, so a tiny terminal floors to
        // 0 rather than underflowing.
        let size = self.terminal.size()?;
        let following = model.ui.log_scroll().is_following();
        let footer_h = footer_rows(
            &logview::footer(following, model.ui.log_from_tree()),
            size.width,
            size.height,
        )
        .len() as u16;
        let body_h = log_body_height(size.height, footer_h);
        let content_w = log_content_width(size.width);
        model.set_log_viewport(body_h);
        // Stamp the render width too (ADR-0042): the physical-row eviction math in
        // `apply_log` needs it to count how many rows a dropped line occupied. The
        // physical-row geometry itself is produced by `log_view` from this same width.
        model.set_log_content_width(content_w);
        // If the logged service vanished (cannot happen with a stable seed) fall back
        // to the list rather than drawing nothing.
        let Some(view) = log_view(model, now, body_h, content_w) else {
            return self.draw_list(model, now);
        };
        let color = self.color;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_log(frame, &view, color);
            render_overlays(frame, overlay, color);
        })?;
        Ok(())
    }

    /// Redraw the per-service info/detail view (ADR-0030). A static detail page — no
    /// viewport stamping or scrollbar geometry, unlike [`draw_log`](Self::draw_log).
    /// If the detailed service vanished (cannot happen with a stable seed) it falls back
    /// to the list rather than drawing nothing, exactly as `draw_log` does.
    fn draw_info(&mut self, model: &mut DashboardModel, now: Instant) -> io::Result<()> {
        let Some(view) = info_view(model, now) else {
            return self.draw_list(model, now);
        };
        let color = self.color;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_info(frame, &view, color);
            render_overlays(frame, overlay, color);
        })?;
        Ok(())
    }

    /// Redraw the per-service run-tree view (ADR-0068). Measures the body geometry from
    /// the terminal size, stamps that viewport height onto the model (so the cursor
    /// re-clamp math clamps right), then lays out and renders the neutral [`TreeView`].
    /// Mirrors [`draw_log`](Self::draw_log) — the footer height comes from the same pure
    /// `footer_rows` the render uses, so the stamped viewport and the drawn body agree —
    /// but has no scrollbar gutter (the cursor-anchored window keeps navigation usable).
    fn draw_tree(&mut self, model: &mut DashboardModel, now: Instant) -> io::Result<()> {
        let size = self.terminal.size()?;
        let following = model.ui.tree_scroll().is_following();
        let footer_h =
            footer_rows(&treeview::footer(following), size.width, size.height).len() as u16;
        let body_h = log_body_height(size.height, footer_h);
        model.set_tree_viewport(body_h);
        // The civil clock the ticking TOOK is measured against, read once (like the list's
        // `now: Instant`), and the render width the rail is laid out to — both threaded into
        // the pure layer as data so it stays clock-free.
        let tree_now = self.clock.now_local();
        // If the tree's service vanished (cannot happen with a stable seed) fall back to
        // the list rather than drawing nothing, exactly as `draw_log` does.
        let Some(view) = treeview::tree_view(model, body_h, tree_now, size.width as usize) else {
            return self.draw_list(model, now);
        };
        let color = self.color;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_tree(frame, &view, color);
            render_overlays(frame, overlay, color);
        })?;
        Ok(())
    }

    /// Poll for a key for up to `timeout`, translating it to a [`Control`]. The surface
    /// flags all come from the model (`is_help_open`/`is_filter_typing`/`is_log_view`/
    /// `is_info_view`/`is_tree_view`) — the single source of truth for which surface owns the keys; the
    /// shell holds no parallel flag. The capturing help overlay (`is_help`) takes
    /// precedence over the base views. `/` begins filter typing; while typing, characters
    /// feed the filter and Enter confirms / Esc cancels. With no key (or a not-yet-wired
    /// one) it returns [`Control::Continue`].
    pub fn poll_control(
        &mut self,
        timeout: Duration,
        is_help: bool,
        is_typing: bool,
        is_log: bool,
        is_info: bool,
        is_tree: bool,
    ) -> io::Result<Control> {
        if !event::poll(timeout)? {
            return Ok(Control::Continue);
        }
        match event::read()? {
            Event::Key(key) => Ok(translate_key(
                is_help, is_typing, is_log, is_info, is_tree, key,
            )),
            // Resize/mouse/paste/focus: nothing actionable, just redraw next tick.
            _ => Ok(Control::Continue),
        }
    }
}

/// Whether ANSI color is suppressed by the `NO_COLOR` convention (no-color.org): color
/// is disabled iff the variable is **present and non-empty**; unset or empty leaves it
/// on. **Pure** — it takes the value as data (so `enter` reads the env, this stays
/// unit-testable without touching the process environment).
fn no_color_disables(var: Option<&OsStr>) -> bool {
    matches!(var, Some(v) if !v.is_empty())
}

/// Whether to emit color this session. `run -i` already owns an interactive
/// alternate-screen terminal, so the only gate is [`no_color_disables`]; resolved once
/// at [`Shell::enter`]. `var_os` keeps a non-UTF8 `NO_COLOR` counting as "present".
fn color_enabled() -> bool {
    !no_color_disables(std::env::var_os("NO_COLOR").as_deref())
}

/// The accent style for a badge's `state` cell. The bold/dim **baseline** is applied
/// unconditionally (`crashed` bolds; `stopped` dims) so the no-color render still carries
/// the signal. When `color`, the palette fg is layered on **additively** (the modifier
/// stays): the live/transitional states (`starting`/`busy`/`stopping`) are bright white,
/// `crashed` is red, `stopped` is dark-gray, and `idle` stays neutral. All `Color`
/// decisions live here, never on the neutral `Row`.
fn badge_style(badge: Badge, color: bool) -> Style {
    let base = match badge {
        // `crashed` is the alarm — bold so it reads even with color off.
        Badge::Crashed => Style::default().add_modifier(Modifier::BOLD),
        // A voluntarily `stopped` service reads dimmed.
        Badge::Stopped => Style::default().add_modifier(Modifier::DIM),
        _ => Style::default(),
    };
    if !color {
        return base;
    }
    match badge {
        // The active/transitional states pop in bright white against the dimmed table.
        Badge::Starting | Badge::Busy | Badge::Stopping => base.fg(Color::White),
        Badge::Crashed => base.fg(Color::Red),
        Badge::Stopped => base.fg(Color::DarkGray),
        Badge::Idle => base,
    }
}

/// The `State`-cell for a `badge`: its glyph + label, styled by [`badge_style`]. Shared by a
/// service row and a **crashed** group header (which renders [`Badge::Crashed`]), so the two
/// state cells can never drift (ADR-0064). Owns its strings (`glyph().to_string()`; `label()`
/// is `'static`), so the cell borrows nothing from the row.
fn badge_cell(badge: Badge, color: bool) -> Cell<'static> {
    let state = Line::from(vec![
        Span::raw(badge.glyph().to_string()),
        Span::raw(" "),
        Span::raw(badge.label()),
    ]);
    Cell::from(state).style(badge_style(badge, color))
}

/// The accent style for the header status dot, by run state (the palette's header
/// element). Plain when `color` is off — the dot **glyph** alone carries the state, as
/// today — so the no-color title is unchanged.
fn header_accent_style(run_state: RunState, color: bool) -> Style {
    if !color {
        return Style::default();
    }
    let fg = match run_state {
        RunState::Running => Color::Green,
        RunState::Stopped => Color::DarkGray,
        RunState::Quitting => Color::Cyan,
    };
    Style::default().fg(fg)
}

/// The style for the header's `top <version>` skew segment: **dim** when `color` is on,
/// plain when off. afkd patch-bumps on every commit, so a skewed client is the normal
/// steady state, not an alarm — the segment stays dim (never a status fg), and degrades
/// under `NO_COLOR` to plain legible text like the rest of the header.
fn skew_style(color: bool) -> Style {
    if !color {
        return Style::default();
    }
    Style::default().add_modifier(Modifier::DIM)
}

/// Split a key-legend string into styled spans, whitening each bracketed key while
/// keeping the brackets and the surrounding prose in `base`. This is the lone seam that
/// turns the pure builders' `[key] label` strings into the accented legend (the key
/// glyph pops in `Color::White`, matching [`badge_style`]) without the builders ever
/// touching a `ratatui` type.
///
/// - `!color` → a single `Span::styled(s, base)`, byte-identical to the pre-accent legend
///   (brackets included) — the graceful NO_COLOR fallback where the `[ ]` still delimit
///   the key with no white.
/// - `color` → the text outside `[…]` and the bracket glyphs themselves render `base`; the
///   run **between** a `[` and its matching `]` renders bright `Color::White` (no DIM, so
///   the key pops against the dim label), whitened as a whole so a compound token
///   (`ctrl-r`, `k/j or ↑↓`) is one accent.
///
/// A stray `[` with no closing `]` falls through as `base` prose — no panic, no `unwrap`.
fn legend_spans(s: &str, base: Style, color: bool) -> Vec<Span<'static>> {
    if !color {
        return vec![Span::styled(s.to_string(), base)];
    }
    // Bright white, DIM dropped, so the key reads as an accent over the dim label.
    let key = Style::default().fg(Color::White);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        // A `[` with no closing `]` is not a key — leave the remainder (including the `[`)
        // as base prose and stop scanning.
        let Some(close_rel) = rest[open + 1..].find(']') else {
            break;
        };
        let close = open + 1 + close_rel;
        // Prose before the key plus the opening bracket, in base.
        spans.push(Span::styled(rest[..=open].to_string(), base));
        // The key glyph(s) between the brackets, whitened as one unit.
        spans.push(Span::styled(rest[open + 1..close].to_string(), key));
        // The closing bracket, back to base.
        spans.push(Span::styled(rest[close..=close].to_string(), base));
        rest = &rest[close + 1..];
    }
    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_string(), base));
    }
    spans
}

/// Render a key-legend footer line (the log/info footers). The whole line's base tone is
/// DIM — the calm legend baseline — and [`legend_spans`] whitens each bracketed key on
/// top when `color`. With color off it is one DIM span, byte-identical to today's NO_COLOR
/// footer (brackets included). The log/info footers are pure static legends with no dynamic
/// data, so they are safe to scan wholesale (the list footer is not — see
/// [`styled_list_footer`]).
fn footer_line(footer: &str, color: bool) -> Line<'static> {
    Line::from(legend_spans(
        footer,
        Style::default().add_modifier(Modifier::DIM),
        color,
    ))
}

/// Render the **list** footer, whitening only its key-legend region (the list footer is the
/// one surface that interpolates dynamic text). When `is_legend` is false the footer is a
/// prompt / flash / drain message and is rendered as one DIM span, **never scanned** — so a
/// `[…]` a user typed into a filter needle, or one sitting in a flash, is never dressed up
/// as a key.
///
/// When it is a legend, the footer is `▸ N name · state   {hints}[· /needle (esc)]` (or just
/// the hints for the no-selection footer). The dynamic parts are peeled off and rendered
/// base, leaving only the hints middle to scan: the trailing `· /needle (esc)` affordance
/// (its needle is user text) and the `▸ N name · state   ` prefix (its name is dynamic) are
/// isolated by the fixed structural separators [`crate::layout`] guarantees. The split is
/// defensive — a missing separator degrades to scanning the safe remainder, never panics.
fn styled_list_footer(footer: &str, is_legend: bool, color: bool) -> Line<'static> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    if !is_legend {
        return Line::from(Span::styled(footer.to_string(), dim));
    }
    // Peel the trailing `· /needle (esc)` filter affordance, if present — the needle is
    // user text, so it renders base and is never scanned.
    let (body, affordance) = if footer.ends_with("(esc)") {
        match footer.rfind(" · /") {
            Some(pos) => (&footer[..pos], &footer[pos..]),
            None => (footer, ""),
        }
    } else {
        (footer, "")
    };
    // Peel the `▸ N name · state   ` prefix up to and including the fixed 3-space
    // prose→hints gap — the service name is dynamic, so it too renders base. Absent for the
    // no-selection footer, which begins directly at the hints.
    let (prefix, hints) = match body.find("   ") {
        Some(pos) => body.split_at(pos + 3),
        None => ("", body),
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix.to_string(), dim));
    }
    spans.extend(legend_spans(hints, dim, color));
    if !affordance.is_empty() {
        spans.push(Span::styled(affordance.to_string(), dim));
    }
    Line::from(spans)
}

/// Render the neutral [`ListView`] into the frame: a pinned header line, the flexing
/// service table, and a pinned footer hint — no outer frame. The
/// header is pinned by a `Constraint::Length(TITLE_ROWS)` band (title + blank spacer) and
/// the footer by a `Constraint::Length` chunk; the table fills the
/// `Constraint::Min(0)` chunk, so with fewer services the area below the last row is
/// simply left blank (no filler rows). With more services than fit, the table body
/// scrolls within that chunk.
fn render_list(
    frame: &mut ratatui::Frame,
    view: &ListView,
    term_w: u16,
    service_w: u16,
    table_state: &mut TableState,
    run_state: RunState,
    color: bool,
) {
    // The global header line, pinned as the top row (no outer box). The leading status
    // dot is split off its first space and tinted by run state (color path only); the rest
    // renders plain. `split_once` falls back to the whole header if there is no space, so no
    // `unwrap` is introduced — and with color off the dot span is plain, leaving the title
    // byte-for-byte today's.
    let mut prefix = vec![Span::raw(format!("afkd {} · ", view.version))];
    // On version skew the client build follows the daemon token as a dim `top <ver> · `
    // segment (the daemon stays the unlabeled leading token). Absent otherwise, so an
    // equal-version header is byte-for-byte unchanged.
    if let Some(client) = &view.top_version {
        prefix.push(Span::styled(format!("top {client} · "), skew_style(color)));
    }
    let title = match view.header.split_once(' ') {
        Some((dot, rest)) => {
            let mut spans = prefix;
            spans.push(Span::styled(
                dot.to_string(),
                header_accent_style(run_state, color),
            ));
            spans.push(Span::raw(format!(" {rest} ")));
            Line::from(spans)
        }
        None => {
            let mut spans = prefix;
            spans.push(Span::raw(format!("{} ", view.header)));
            Line::from(spans)
        }
    };

    // The footer wraps to as many lines as its legend needs at this width (ADR-0036:
    // geometry resolved shell-side), capped so the table keeps its body floor; the table
    // flexes against whatever height that takes.
    let area = frame.area();
    let footer_rows = footer_rows(&view.footer, area.width, area.height);

    // title band(pinned, TITLE_ROWS: title + spacer) · table(flex) · footer(pinned, 1..N rows)
    let chunks = Layout::vertical([
        Constraint::Length(TITLE_ROWS),
        Constraint::Min(0),
        Constraint::Length(footer_rows.len() as u16),
    ])
    .split(area);

    frame.render_widget(Paragraph::new(title), chunks[0]);

    // The visible column set at this width ([`visible_columns`]: `Runs`/`Errors` drop out at
    // or below `NARROW_MAX_WIDTH`). The header labels, the width `Constraint`s, the body
    // cells, and the `activity_col_width` the sparklines were sized against are four
    // projections of this one set, so none can drift from what the table lays out.
    let cols: Vec<Column> = visible_columns(term_w).collect();

    // Column widths: every narrow cell is a fixed `Length` ([the named `*_COL_WIDTH`
    // consts]), the Service column is sized to its content (`service_w`, passed in so it
    // matches the value `activity_col_width` budgeted against), and the Activity column is
    // the lone flex sink — leftover terminal width lands there, not in the name column.
    let widths: Vec<Constraint> = cols
        .iter()
        .map(|c| column_constraint(*c, service_w))
        .collect();

    let header = TableRow::new(cols.iter().map(|c| Cell::from(c.label())))
        .style(Style::default().add_modifier(Modifier::BOLD));

    // Each row is dimmed unless it is the selected one, which bolds (and brightens under
    // color) so the selection is unmistakable — the per-cell `badge_style` still patches
    // the state cell's fg on top, so the badge accent survives a dimmed row.
    let body: Vec<TableRow> = view
        .rows
        .iter()
        .enumerate()
        .map(|(i, r)| render_row(r, &cols, Some(i) == view.selected, color))
        .collect();

    // The cursor marker is the ASCII `>` ([`SELECTION_MARKER`]): width-1 and never
    // mistaken for the busy state glyph `▶`, so the selection and a service's state never
    // read as the same role (see the const's doc for the ASCII-override rationale).
    // `HighlightSpacing::Always` reserves the marker gutter on every frame, even when the
    // model resolves no selection (an empty filter match set) — so the leading `Service`
    // column never shifts left as the filter changes, honoring the invariant
    // `SELECTION_MARKER_WIDTH` promises. Without it ratatui's default (`WhenSelected`) drops
    // the gutter when
    // `selected()` is `None`.
    let table = Table::new(body, widths)
        .header(header)
        .column_spacing(COLUMN_SPACING)
        .highlight_symbol(SELECTION_MARKER)
        .highlight_spacing(HighlightSpacing::Always);

    frame.render_stateful_widget(table, chunks[1], table_state);

    // Each wrapped line is styled independently: line 1 keeps the `▸ … state   ` prefix
    // peel, continuation lines are pure hints `legend_spans` whitens, and the trailing
    // `(esc)` affordance — the last token — lands on the last line where its peel fires.
    let footer: Vec<Line> = footer_rows
        .iter()
        .map(|l| styled_list_footer(l, view.footer_is_legend, color))
        .collect();
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

/// Render the neutral [`LogView`] into the frame (ADR-0027): a pinned title line, the
/// visible log lines on the left with a `░`/`█` scrollbar pinned to the right column, and
/// a pinned footer of log-view keys — no outer frame. Mirrors [`render_list`]'s pinning
/// discipline: the title band is `Constraint::Length(TITLE_ROWS)` (title + blank spacer) and
/// the footer a `Constraint::Length` chunk; the body (`Constraint::Min(0)`) flexes between
/// them.
fn render_log(frame: &mut ratatui::Frame, view: &LogView, color: bool) {
    let area = frame.area();
    let footer = footer_rows(&view.footer, area.width, area.height);

    // title band(pinned, TITLE_ROWS: title + spacer) · body(flex) · footer(pinned, 1..N rows)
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
    let body = chunks[1];

    // Split the body into the line content and a 1-col scrollbar gutter on the right.
    let cols = Layout::horizontal([Constraint::Min(0), Constraint::Length(1)]).split(body);
    let text_area = cols[0];
    let bar_area = cols[1];

    let lines: Vec<Line> = view.lines.iter().map(|l| Line::from(l.clone())).collect();
    frame.render_widget(Paragraph::new(lines), text_area);

    // The scrollbar: `░` track, `█` thumb (ADR-0027), one glyph per body row.
    if let Some(bar) = view.scrollbar {
        let rows = bar_area.height as usize;
        let bar_lines: Vec<Line> = (0..rows)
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

    let footer: Vec<Line> = footer.iter().map(|l| footer_line(l, color)).collect();
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

/// Render the neutral [`InfoView`] into the frame (ADR-0030): a pinned title line, the
/// labelled detail rows as aligned `label  value` lines, and a pinned footer of info-view
/// keys — no outer frame. Mirrors [`render_log`]'s pinning discipline (title band is
/// `Constraint::Length(TITLE_ROWS)` — title + blank spacer — the footer a `Constraint::Length`
/// chunk; the body flexes via `Constraint::Min(0)`) but has no scrollbar
/// gutter — the info view is a static detail page. The label column is padded to the widest
/// label so the values align (pure formatting, owned by the shell).
fn render_info(frame: &mut ratatui::Frame, view: &InfoView, color: bool) {
    let area = frame.area();
    let footer = footer_rows(&view.footer, area.width, area.height);

    // title band(pinned, TITLE_ROWS: title + spacer) · body(flex) · footer(pinned, 1..N rows)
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

    // Pad every label to the widest so the values line up; the label run is dimmed and
    // the value runs at full intensity (under color) for a quiet-label/clear-value read.
    let label_w = view
        .rows
        .iter()
        .map(|(l, _)| l.chars().count())
        .max()
        .unwrap_or(0);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let lines: Vec<Line> = view
        .rows
        .iter()
        .map(|(label, value)| {
            Line::from(vec![
                Span::styled(format!("{label:<label_w$}   "), dim),
                Span::raw(value.clone()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), chunks[1]);

    let footer: Vec<Line> = footer.iter().map(|l| footer_line(l, color)).collect();
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

/// Render the neutral [`TreeView`] into the frame (ADR-0068): a pinned title line, the
/// visible run-tree rows — each a **single** full-width line of `gutter label … OUT TOOK
/// ST` spans (the OUT/TOOK/ST metadata rail right-flushed after a pad) — and a pinned
/// footer of tree-view keys. Mirrors [`render_log`]'s pinning discipline (title/footer
/// `Constraint::Length`, body flexing via `Constraint::Min(0)`). Unlike the old two-column
/// split, the whole row is one `Paragraph` so the rail can sit flush-right *after* the
/// budget-truncated label the pure layer produced; per-cell hues (`ST` the only colour)
/// come from [`status_style`]/[`out_style`]/[`took_style`].
fn render_tree(frame: &mut ratatui::Frame, view: &TreeView, color: bool) {
    let area = frame.area();
    let footer = footer_rows(&view.footer, area.width, area.height);

    // title band(pinned, TITLE_ROWS: title + spacer) · body(flex) · footer(pinned, 1..N rows)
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
    let body = chunks[1];
    let pane_w = body.width as usize;

    let rows: Vec<Line> = view
        .rows
        .iter()
        .map(|row| match row {
            TreeVisibleRow::Node(node) => tree_row_line(node, pane_w, color),
            TreeVisibleRow::Body(body) => tree_body_line(body, color),
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), body);

    let footer: Vec<Line> = footer.iter().map(|l| footer_line(l, color)).collect();
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

/// Assemble one run-tree row (ADR-0068) as a single full-width [`Line`]: the dim
/// [`gutter`](crate::treeview::gutter) (guides/connector/chevron/icon), the label
/// ([`tree_label_style`] — normal, bold+white when selected — the pure layer already
/// budget-truncated it), a pad span carrying the same label selection style (so no dim
/// gutter runs through a selected row's band), then the right-flushed rail cells
/// (`OUT`/`TOOK` dim, brightening with the label when selected; `ST` the only hue). The
/// rail is measured from the very spans that draw it and the pad
/// fills `pane_w − gutter − label − rail`, so `ST` lands on the fixed right column and the
/// label can never overwrite the rail (the budget floored it short).
fn tree_row_line(row: &TreeRow, pane_w: usize, color: bool) -> Line<'static> {
    let gutter = gutter(row);
    let gutter_w = UnicodeWidthStr::width(gutter.as_str());
    let label_w = UnicodeWidthStr::width(row.label.as_str());
    let rail = tree_rail_spans(row, color);
    let rail_w: usize = rail
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let pad = pane_w.saturating_sub(gutter_w + label_w + rail_w);
    let mut spans = vec![
        Span::styled(gutter, gutter_style(color)),
        Span::styled(row.label.clone(), tree_label_style(row.selected, color)),
        Span::styled(" ".repeat(pad), tree_label_style(row.selected, color)),
    ];
    spans.extend(rail);
    Line::from(spans)
}

/// Assemble one run-tree **body** row (ADR-0068): a leaf node's own output line, indented
/// under it. The dim continuation guides + `▏ ` bar (from [`body_gutter`], the same string
/// the pure budget measured), then the dim body text — a [`BodyKind::Line`] verbatim
/// (already `…`-truncated by the pure layer) or the [`BodyKind::More`] elision `… N more`.
/// The whole row is dim (bar + text): a body is subordinate detail, and no OUT/TOOK/ST rail.
fn tree_body_line(body: &BodyRow, color: bool) -> Line<'static> {
    let text = match &body.kind {
        BodyKind::Line(text) => text.clone(),
        BodyKind::More(n) => more_text(*n),
    };
    Line::from(vec![
        Span::styled(body_gutter(&body.guides), gutter_style(color)),
        Span::styled(text, gutter_style(color)),
    ])
}

/// The rail spans for a row (ADR-0068): the present `OUT`/`TOOK` cells (empty when the
/// narrow pane shed them) and the always-present `ST` cell, joined by two-space gaps —
/// exactly the layout the pure [`rail_width`](crate::treeview) measured. `OUT`/`TOOK` are
/// dim **unless the row is selected**, when they brighten to the label's band via
/// [`rail_cell_style`]; `ST` carries the one row hue via [`status_cell`] (bolding, but
/// keeping its hue, when selected). So the selected row reads as one bright band.
fn tree_rail_spans(row: &TreeRow, color: bool) -> Vec<Span<'static>> {
    let mut cells: Vec<Span<'static>> = Vec::new();
    if !row.out_cell.is_empty() {
        cells.push(Span::styled(
            row.out_cell.clone(),
            rail_cell_style(row.selected, color),
        ));
    }
    if !row.took_cell.is_empty() {
        cells.push(Span::styled(
            row.took_cell.clone(),
            rail_cell_style(row.selected, color),
        ));
    }
    cells.push(status_cell(row.status, row.recovered, row.selected, color));
    // Join the present cells with the two-space rail gap.
    let mut spans = Vec::with_capacity(cells.len() * 2);
    for (i, cell) in cells.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(cell);
    }
    spans
}

/// The `ST` cell for a row: the [`status_glyph`] styled by [`status_style`] (green/red/
/// yellow, degrading to bold/dim under `NO_COLOR`) — the only coloured cell on the row, so
/// the failing `✗` is the thing the eye lands on (ADR-0068). A `selected` row bolds it
/// (band moves as one) while keeping its hue.
fn status_cell(status: NodeStatus, recovered: bool, selected: bool, color: bool) -> Span<'static> {
    Span::styled(
        status_glyph(status, recovered).to_string(),
        status_style(status, recovered, selected, color),
    )
}

/// Draw the active **capturing overlay** on top of the base frame, if any (the `?` help
/// overlay). Called **last** inside each of the three draw closures (list/log/info) — and
/// both list-fallback frames — so the overlay layers over the base render in *every* mode
/// (a second `terminal.draw` cannot layer over the first, and the help flag does not
/// change `ViewMode`, so a single shared helper invoked from all three closures is what
/// makes `?` work in the log/info views, not only the list).
///
/// Each overlay is `Clear` + a bordered `Block` + a `Paragraph`, centered on the frame.
fn render_overlays(frame: &mut ratatui::Frame, model: &DashboardModel, color: bool) {
    // The disconnected overlay outranks help: while detached help cannot be toggled (keys
    // are swallowed), but if it was already open when the daemon died, the lost-connection
    // notice is what the operator must see.
    if model.is_disconnected() {
        let lines = vec![
            Line::from(DISCONNECTED_LINE),
            Line::from(""),
            Line::from(RECONNECTING_LINE),
        ];
        render_popup(frame, "disconnected", lines, color);
    } else if model.is_help_open() {
        // Each help line is a legend row: the bracketed key cell whitens, the `!` orphan
        // sigil row carries no brackets and so stays bare (the scanner naturally excludes it).
        let lines: Vec<Line> = help_lines(model.ui.view(), model.is_quitting())
            .into_iter()
            .map(|l| Line::from(legend_spans(l, Style::default(), color)))
            .collect();
        render_popup(frame, "help", lines, color);
    }
}

/// Draw a centered overlay popup: `Clear` the cells under it, then a bordered `Block`
/// titled `title` wrapping `lines`. The box is sized to its content (clamped to the
/// frame). The title bolds under color; the body inherits the default style so it reads
/// clearly over the cleared region. Shared by the disconnected notice and the `?` help
/// overlay so both center and frame identically.
fn render_popup(frame: &mut ratatui::Frame, title: &str, lines: Vec<Line<'_>>, color: bool) {
    let content_w = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(title.chars().count());
    // +2 for the borders, +2 for one column of horizontal breathing room each side.
    let width = (content_w as u16).saturating_add(4);
    let height = (lines.len() as u16).saturating_add(2); // +2 for the borders
    let area = centered_rect(width, height, frame.area());
    let title_style = if color {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(format!(" {title} "), title_style));
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Center a `width`×`height` rect within `area`, clamped to it (a popup never overflows
/// the frame). Uses ratatui's [`Flex::Center`] on each axis.
fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let [row] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);
    let [cell] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(row);
    cell
}

/// The row-level style by selection (point 1): a non-selected row is **dimmed**; the
/// selected row is **bold**, and under color also white-fg for extra pop. Under
/// `NO_COLOR` it degrades to bold-vs-dim — still obviously distinguishable (the gitui
/// fallback). The per-cell `badge_style` cascades over this, so the state-cell accent
/// survives a dimmed row. **Pure** — unit-tested without a terminal.
fn row_style(selected: bool, color: bool) -> Style {
    if selected {
        let base = Style::default().add_modifier(Modifier::BOLD);
        if color {
            base.fg(Color::White)
        } else {
            base
        }
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

/// The whole-row line style: [`row_style`]'s per-selection emphasis with a **color-only**
/// state tint layered on top, so a crashed/stopped service reads across the *entire* line,
/// not just its `state` cell. Selection stays carried by the modifier (BOLD selected / DIM
/// unselected) — independent of the fg — so a selected crashed row is BOLD+Red and an
/// unselected one DIM+Red, still distinct by weight; an idle row is unchanged from today.
///
/// When `color`, the signal states layer their hue as the row **fg**, overriding the
/// selection's White so the tint reads on every cell that sets no fg of its own (the
/// per-cell `badge_style`/`fails_style`/`tag_style` still patch their own hue over it):
///   - `crashed` → [`Color::Red`] (the alarm),
///   - `stopped` → [`Color::DarkGray`] (drained/quiet),
///   - `idle`/`starting`/`busy`/`stopping` → **no tint** (idle and the live/transitional
///     states stay neutral — the table is not painted everywhere).
///
/// When `!color` it is exactly [`row_style`]: the whole-row hue is strictly additive, so
/// the `NO_COLOR` render is byte-for-byte today's (the state signal still lives in the
/// badge cell's bold/dim + glyph). **Pure** — unit-tested without a terminal.
fn row_line_style(badge: Badge, selected: bool, color: bool) -> Style {
    let base = row_style(selected, color);
    if !color {
        return base;
    }
    match badge {
        Badge::Crashed => base.fg(Color::Red),
        Badge::Stopped => base.fg(Color::DarkGray),
        // idle and the live/transitional states stay neutral — don't paint everything.
        Badge::Starting | Badge::Idle | Badge::Busy | Badge::Stopping => base,
    }
}

/// One cell of a rendered [`Row`], keyed by its [`Column`] — the projection of the column
/// vocabulary onto the body, beside [`Column::label`]'s onto the header and
/// [`column_constraint`]'s onto the widths. The per-cell styles (`badge_style` for the
/// state cell, `fails_style` for the error count) live here; they cascade over the row's
/// own line style. Cells borrow their strings from `row` (no per-frame clones).
fn row_cell(row: &Row, col: Column, color: bool) -> Cell<'_> {
    match col {
        // A service row's state cell is its badge glyph + label. A group header surfaces
        // **only** a crash (ADR-0064): the `✕ Crashed` badge when any member is crashed — the
        // one state that must survive a collapse — and nothing in the resting/healthy case
        // (no busy/idle/stopped aggregate).
        Column::State => match row.kind {
            RowKind::Service { badge, .. } => badge_cell(badge, color),
            RowKind::Group { crashed: true, .. } => badge_cell(Badge::Crashed, color),
            RowKind::Group { crashed: false, .. } => Cell::from(""),
        },
        // A service cell carries the name (tree-connector-prefixed) plus a single trailing
        // ADR-0028 reconcile sigil (`!` orphan) when set — bound directly to the name with no
        // separating space, styled additively so with color off the literal glyph carries the
        // meaning and the hue is purely redundant when on. A group cell carries its
        // icon-prefixed name raw (no sigil).
        Column::Service => match row.kind {
            RowKind::Service { orphan, .. } => {
                let mut service = vec![Span::raw(row.service.as_str())];
                if orphan {
                    service.push(Span::styled("!", tag_style(color, Color::Gray)));
                }
                Cell::from(Line::from(service))
            }
            RowKind::Group { .. } => Cell::from(row.service.as_str()),
        },
        Column::Trigger => Cell::from(row.trigger.as_str()),
        Column::Runs => Cell::from(row.runs.as_str()),
        Column::Errors => Cell::from(row.fails.as_str()).style(fails_style(row.fail_count, color)),
        Column::Activity => Cell::from(row.activity.as_str()),
        Column::Elapsed => Cell::from(row.elapsed.as_str()),
    }
}

/// One neutral [`Row`] → a `ratatui` table row over the visible `cols`, styled by whether
/// it is `selected` (point 1) and tinted by its service state. The line carries
/// [`row_line_style`]: the selection emphasis plus a color-only whole-row state hue
/// (crashed red, stopped dark-gray, idle/live neutral), so a signal state reads across the
/// whole line. The per-cell styles ([`row_cell`]) still **cascade over** it — the badge is
/// the single source for the `state` cell (its `badge_style` fg patches over the row tint),
/// and `fails_style`/`tag_style` keep their own accents; every other cell inherits the row
/// tint. The `Row` stays fully populated at every width: `cols` alone decides which cells
/// are emitted.
fn render_row<'a>(row: &'a Row, cols: &[Column], selected: bool, color: bool) -> TableRow<'a> {
    // A service row takes its badge-tinted whole-line style; a group header has no badge, so
    // it takes the neutral selection style (no state tint), ADR-0066.
    let line_style = match row.kind {
        RowKind::Service { badge, .. } => row_line_style(badge, selected, color),
        RowKind::Group { .. } => row_style(selected, color),
    };
    TableRow::new(cols.iter().map(|c| row_cell(row, *c, color))).style(line_style)
}

/// The content-derived fixed width for the `Service` column: the widest service *cell*
/// over the **whole tree** (every card and every group header, collapse- and
/// filter-independent — see [`DashboardModel::measure_rows`]), padded and clamped to
/// [`SERVICE_COL_MIN`]/[`SERVICE_COL_MAX`]. It is a function of the config alone (never the
/// terminal width, never the view), so the column moves only on a reload or a resize — a
/// folded group's longest name keeps paying for its column, so collapsing or filtering it
/// away does not reflow the table (ADR-0066: a view preference never leaves the client).
/// The flex slack lands in the Activity column instead.
/// Computed shell-side from the model so it can be resolved **before** [`list_view`] (the
/// Activity width [`activity_col_width`] depends on it), then passed to both that helper
/// and [`render_list`], so the two surfaces can never drift. The measured cell is the full
/// content [`render_row`] draws: the name **plus** the one-cell `!` orphan sigil when
/// orphan, so the sigil is never clipped — but while quitting the sigil is suppressed (the
/// drain frame, mirroring [`list_view`]), so the bare name is measured then.
/// `chars().count()` (afkd service names are ASCII/BMP) matches this file's existing width
/// convention. **Pure** — unit-tested without a terminal.
fn service_col_width(model: &DashboardModel) -> u16 {
    // While quitting, `list_view` suppresses the orphan sigil, so the rendered cell is the
    // bare name then — measure the same way the row will render.
    let quitting = model.is_quitting();
    // Measure over the whole tree (ADR-0066): a group header cell is `icon + space + name`,
    // a service cell is the `├─ ` indent + icon + space + name + the optional orphan sigil.
    // Both are part of the same content-sized column, so the widest of *either* sets its
    // width. `measure_rows` is the config (every card, every group expanded), not the view,
    // so a collapse or filter never narrows the column.
    let widest = model
        .measure_rows()
        .into_iter()
        .map(|row| match row {
            VisibleRow::Group { name, .. } => {
                // A group cell leads with the collapse chevron (`⊟`/`⊞`, both BMP width-1)
                // plus its space — `+ 2` — then 📜/📦 (two cells, measured with
                // `unicode-width`, not hardcoded, so a future per-group custom icon has a
                // safe path), a space, and the name.
                2 + UnicodeWidthStr::width(group_icon(name)) as u16
                    + 1
                    + name.chars().count() as u16
            }
            VisibleRow::Service {
                card, top_level, ..
            } => {
                // The `<icon> ` prefix sits between the indent and the name, measured with
                // `unicode-width` (the same measure `list_view` renders and `validate`
                // caps against), so a multi-cell icon reserves exactly its rendered width. A
                // top-level (`group none`) row has no `├─ ` connector, so it reserves no
                // indent — the measure branches on `top_level` exactly as the render does.
                let indent = if top_level { 0 } else { SERVICE_INDENT_WIDTH };
                let mut cells = indent
                    + UnicodeWidthStr::width(card_icon(card)) as u16
                    + 1
                    + card.name.chars().count() as u16;
                // One trailing `!` orphan sigil — a single cell.
                if !quitting && card.orphan {
                    cells += 1;
                }
                cells
            }
        })
        .max()
        .unwrap_or(0);
    (widest + SERVICE_COL_PAD).clamp(SERVICE_COL_MIN, SERVICE_COL_MAX)
}

/// The resolved render width of the flexing `Activity` column (ADR-0036): the terminal
/// width minus everything [`render_list`] reserves around it — the selection marker
/// ([`SELECTION_MARKER_WIDTH`], always reserved since the list always carries a selection),
/// one [`COLUMN_SPACING`] cell between each of the [`column_count`] columns, and every
/// reserved column width ([`column_width`], which folds in the content-sized `service_w`).
/// Both the reserve and the gap count are taken over [`visible_columns`], the same set
/// [`render_list`] builds its `widths` from — so a narrow terminal budgets for six columns
/// exactly when the table draws six. The table lays out edge-to-edge (no outer frame), so
/// the full `term_w` is budgeted. Because `Activity` is the **sole** `Constraint::Min`
/// column and every other column is a fixed `Constraint::Length`, ratatui resolves it to
/// exactly this remainder on any terminal wide enough for the budget (a narrower terminal
/// squeezes columns toward [`ACTIVITY_COL_MIN`] — a documented, panic-free edge).
/// Saturating throughout, so a tiny terminal yields `0` rather than underflowing.
/// **Pure** — unit-tested (and calibrated against a real `TestBackend` render) without a
/// terminal.
fn activity_col_width(term_w: u16, service_w: u16) -> usize {
    let fixed_cols = visible_columns(term_w)
        .filter_map(|c| column_width(c, service_w))
        .fold(0, u16::saturating_add);
    let spacing = COLUMN_SPACING * column_count(term_w).saturating_sub(1);
    let reserved = SELECTION_MARKER_WIDTH
        .saturating_add(spacing)
        .saturating_add(fixed_cols);
    term_w.saturating_sub(reserved) as usize
}

/// The densest sparkline packing — the Braille style's **2 samples per cell** (the top of
/// the degradation ladder, [`SparkStyle::Braille`](crate::sparkline::SparkStyle)). Sizing
/// the ring against the max over the ladder makes it deep enough to fill the Activity column
/// under **any** style, so the capacity need not be plumbed from the live `self.style`.
const SAMPLES_PER_CELL_MAX: usize = 2;

/// The sparkline-ring capacity that fills an Activity column `activity_col_width(term_w,
/// service_w)` cells wide (ADR-0036): `cells × SAMPLES_PER_CELL_MAX`, floored at
/// [`RING_CAPACITY_FLOOR`]. `2 × cells` is exactly the `width × samples_per_cell` a full
/// Braille column consumes, so a full ring supplies real data across the whole column with no
/// baseline-pad region left over; the floor preserves the minimum window on a narrow terminal.
/// Reuses [`activity_col_width`]'s column arithmetic (no new geometry). **Pure** —
/// unit-tested without a terminal.
fn ring_capacity_for(term_w: u16, service_w: u16) -> usize {
    let cells = activity_col_width(term_w, service_w);
    cells
        .saturating_mul(SAMPLES_PER_CELL_MAX)
        .max(RING_CAPACITY_FLOOR)
}

/// The body-row floor for the pathological narrow-and-short terminal: the wrapped footer
/// is capped so at least this many rows are always left for the view's body — room for the
/// list's column-header row + ≥1 data row plus a margin — rather than letting a tall footer
/// swallow the list ([`footer_rows`]). Any legend overflow past the cap reverts to today's
/// horizontal clip; the table never vanishes.
const FOOTER_BODY_FLOOR: u16 = 3;

/// The height of the pinned title band at the top of every title-pinned view (list, log,
/// info, tree): the title line (1) plus one blank spacer row (1) so the dense chrome line
/// and the body's first row (the list's column-header, a log/info/tree first line) don't
/// read as one flush block. This is the single source of the band's height — threaded
/// through each view's vertical split *and* both shared height fns ([`footer_rows`],
/// [`log_body_height`]) so the drawn geometry and the computed geometry cannot drift. The
/// title `Paragraph` is still one `Line`; painted into a `TITLE_ROWS`-tall rect it lands on
/// row 0 and leaves row 1 blank for free (ratatui leaves untouched cells blank).
const TITLE_ROWS: u16 = 2;

/// Split a footer legend into its atomic tokens on runs of **two or more** spaces — the
/// hint separator [`crate::layout`] and [`crate::logview`] join their key hints with. A
/// single space inside a hint (`[s] start`) or a prose phrase (`draining 1 service`) never
/// splits, so every token is a whole `[key] label` hint or an unsplittable prose atom. The
/// drain footer's 3-space prose→hints gap collapses like any wider run. Empty tokens (from a
/// leading/trailing or wider gap) are dropped. **Pure** — unit-tested without a terminal.
fn footer_tokens(footer: &str) -> Vec<&str> {
    footer
        .split("  ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect()
}

/// Wrap a footer legend to lines of at most `width` **display columns**, breaking only on
/// [`footer_tokens`] boundaries so a `[key] label` hint is never split across lines. When
/// the whole legend already fits it is returned unchanged as a single line (byte-for-byte —
/// the fits-case is untouched, preserving every existing footer assertion and the drain
/// footer's 3-space gap). Otherwise tokens are greedily packed, rejoined with two spaces,
/// breaking before a token that would overflow `width`; a lone token wider than `width` takes
/// its own line and is left for the caller's clip. Always returns ≥ 1 line. **Pure** —
/// unit-tested without a terminal.
fn wrap_footer(footer: &str, width: usize) -> Vec<String> {
    if UnicodeWidthStr::width(footer) <= width {
        return vec![footer.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for tok in footer_tokens(footer) {
        if current.is_empty() {
            current.push_str(tok);
            continue;
        }
        // Break before a token that (with its two-space join) would overflow the width;
        // otherwise pack it onto the current line.
        let joined = UnicodeWidthStr::width(current.as_str()) + 2 + UnicodeWidthStr::width(tok);
        if joined > width {
            lines.push(std::mem::take(&mut current));
            current.push_str(tok);
        } else {
            current.push_str("  ");
            current.push_str(tok);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    // A blank/whitespace-only legend still occupies its one line.
    if lines.is_empty() {
        lines.push(footer.to_string());
    }
    lines
}

/// The wrapped footer rows the shell renders — the single source of truth for footer
/// geometry, shared by all three render fns and by [`draw_log`]'s viewport stamp so the
/// stamped body height and the drawn footer height cannot disagree. [`wrap_footer`] to the
/// terminal width, then cap to `term_h - TITLE_ROWS - FOOTER_BODY_FLOOR` rows (min 1) so a
/// footer can never eat past the [`FOOTER_BODY_FLOOR`] the body keeps under the pinned
/// [`TITLE_ROWS`] title band. **Pure** — unit-tested without a terminal.
fn footer_rows(footer: &str, width: u16, term_h: u16) -> Vec<String> {
    let mut rows = wrap_footer(footer, width as usize);
    let cap = term_h.saturating_sub(TITLE_ROWS + FOOTER_BODY_FLOOR).max(1) as usize;
    rows.truncate(cap);
    rows
}

/// The height of the log/info **body** between the pinned title band and footer
/// ([`render_log`]/[`render_info`]): the terminal height minus the [`TITLE_ROWS`] title band
/// (title + spacer) and the `footer_h` footer rows — no outer frame rows. Saturating, so a
/// tiny terminal floors to 0 rather than underflowing. `footer_h` is the wrapped footer's row
/// count ([`footer_rows`]), 1 in the common fits-case. **Pure** — unit-tested without a
/// terminal.
fn log_body_height(term_h: u16, footer_h: u16) -> usize {
    (term_h as usize).saturating_sub(TITLE_ROWS as usize + footer_h as usize) // title(TITLE_ROWS) + footer(footer_h)
}

/// The width of a log line's **content** ([`render_log`]): the terminal width minus the
/// one-column scrollbar gutter on the right — no outer frame columns. Saturating, so a
/// 0-cell terminal floors to 0. **Pure** — unit-tested without a terminal.
fn log_content_width(term_w: u16) -> usize {
    (term_w as usize).saturating_sub(1) // scrollbar(1)
}

/// The style for a reconcile name sigil (`!` orphan, ADR-0028): DIM baseline
/// (so the no-color render reads as a quiet annotation, not an alarm — the literal glyph
/// carries the meaning), with the given hue layered additively only when `color`, where it
/// is a redundant cue. **Pure** — unit-tested without a terminal.
fn tag_style(color: bool, hue: Color) -> Style {
    let base = Style::default().add_modifier(Modifier::DIM);
    if color {
        base.fg(hue)
    } else {
        base
    }
}

/// The style for the `fails` cell. A clean service (`fail_count == 0`) stays **quiet**: a
/// DIM baseline, no hue. A service with failures (`fail_count > 0`) reads as **broken**: a
/// BOLD baseline, plus `Color::Red` layered additively **only when `color`**. Under
/// `NO_COLOR` the hue is dropped, leaving the bold/dim baseline so the cell stays legible
/// (exactly as `tag_style`/`badge_style` degrade). All `Color` decisions live here, never
/// on the neutral `Row`. **Pure** — unit-tested without a terminal.
fn fails_style(fail_count: u64, color: bool) -> Style {
    if fail_count == 0 {
        return Style::default().add_modifier(Modifier::DIM);
    }
    let base = Style::default().add_modifier(Modifier::BOLD);
    if color {
        base.fg(Color::Red)
    } else {
        base
    }
}

/// The accent style for a run-tree row's status glyph (ADR-0068), beside [`badge_style`]
/// and [`fails_style`]. The bold/dim **baseline** carries the signal with color off — a
/// failure (`✗`) or a recovered marker (`↻`) **bolds**, every quieter status **dims** — so
/// the `NO_COLOR` render still reads. When `color`, the hue layers on additively: `Ok`
/// green, `Failed`/`Killed` red, recovered yellow, and `Skipped`/`Running`/`Unknown` a
/// dim gray. All `Color` decisions live here, never on the neutral [`TreeRow`]. A `selected`
/// row also bolds (so the highlighted band moves as one), but keeps its hue. **Pure** —
/// unit-tested without a terminal.
fn status_style(status: NodeStatus, recovered: bool, selected: bool, color: bool) -> Style {
    let loud = recovered || matches!(status, NodeStatus::Failed | NodeStatus::Killed);
    // A selected row bolds `ST` too — so the highlighted band moves as one — but keeps its
    // hue: selection changes weight, never the row's green/red/yellow signal.
    let base = if loud || selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    if !color {
        return base;
    }
    if recovered {
        return base.fg(Color::Yellow);
    }
    match status {
        NodeStatus::Ok => base.fg(Color::Green),
        NodeStatus::Failed | NodeStatus::Killed => base.fg(Color::Red),
        NodeStatus::Skipped | NodeStatus::Running | NodeStatus::Unknown => base.fg(Color::DarkGray),
    }
}

/// The style for a run-tree row's `OUT`/`TOOK` rail cells (ADR-0068). Unselected: **dim**,
/// no hue — the rail's cost/size is quiet metadata. Selected: the label's own selection
/// style ([`tree_label_style`] — **bold**, plus `White` under `color`), so the whole row's
/// brightness moves together and there is no dim gutter through the highlighted band. The
/// `White` is a *selection* brightness (shared with the label), not a status hue: `ST`
/// remains the only cell carrying green/red/yellow (§4).
fn rail_cell_style(selected: bool, color: bool) -> Style {
    if selected {
        tree_label_style(true, color)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

/// The style for a run-tree row's **gutter** (guides/connector/chevron/icon, ADR-0068):
/// **dim**, no hue — the connectors are structural scaffolding, quieter than the label.
fn gutter_style(_color: bool) -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// The style for a run-tree row's **label** (ADR-0068 §4): **normal** unselected (so it
/// reads at full weight against the dim gutter/rail), and **bold** — plus `White` when
/// `color` — under the cursor, so the selection stays visible without the whole-row DIM the
/// list uses. Distinct from [`row_style`], which dims *un*selected rows.
fn tree_label_style(selected: bool, color: bool) -> Style {
    if !selected {
        return Style::default();
    }
    let base = Style::default().add_modifier(Modifier::BOLD);
    if color {
        base.fg(Color::White)
    } else {
        base
    }
}

/// The floored-second bucket `now` falls in, measured from the session `anchor`: how
/// many whole `cadence` intervals have elapsed since enter. A **pure** function of `now`
/// (never of the last sample instant), so interleaved change-driven paints never shift a
/// later bucket's phase. Expressed against `cadence` (not a bare `.as_secs()`) so the
/// `cadence_matches_busy_ceiling` drift guard (`SAMPLE_CADENCE` ↔ `BUSY_CEILING_MS`,
/// ADR-0036) keeps holding.
fn sample_bucket(anchor: Instant, now: Instant, cadence: Duration) -> u64 {
    (now.saturating_duration_since(anchor).as_millis() / cadence.as_millis().max(1)) as u64
}

/// Whether a new sample/heartbeat bucket has begun: the current [`sample_bucket`] is past
/// the last one `sampled`. Pulled out as a pure decision so the cadence gate in
/// [`Shell::draw`] and the loop's [`heartbeat_due`](Shell::heartbeat_due) read one tested
/// clock rather than burying it in the effectful draw (the clock — `now` — is still
/// supplied by the shell).
fn bucket_due(anchor: Instant, now: Instant, sampled: u64, cadence: Duration) -> bool {
    sample_bucket(anchor, now, cadence) > sampled
}

/// The canonical grid `Instant` for `bucket`: `anchor + bucket × cadence`, the inverse of
/// [`sample_bucket`] (`sample_bucket(anchor, bucket_boundary(anchor, b, c), c) == b`). A
/// **pure** function like its neighbours — never reads a live clock — so the cadence gate
/// can quantize the sampled instant onto the grid and cancel draw-instant jitter between
/// consecutive samples (ADR-0036). For any `now` inside the fired bucket the boundary is
/// `≤ now`, so the model's `saturating_duration_since` stays non-negative.
fn bucket_boundary(anchor: Instant, bucket: u64, cadence: Duration) -> Instant {
    anchor + Duration::from_millis(bucket.saturating_mul(cadence.as_millis() as u64))
}

/// Translate a key event to a [`Control`], dispatching on which surface owns the keys.
/// Precedence (highest first): the **help** overlay, then the base views (**log**,
/// **info**, filter **typing**, **list**). The help overlay is *capturing* — while it is
/// up the whole key event routes through its translator, which binds only its own dismiss
/// keys and returns [`Control::Continue`] for everything else. **Pure** (no terminal, no
/// shell state), so it is unit-tested directly. The emitted [`UiIntent`]s are applied to
/// the model by the caller.
fn translate_key(
    is_help: bool,
    is_typing: bool,
    is_log: bool,
    is_info: bool,
    is_tree: bool,
    key: KeyEvent,
) -> Control {
    if is_help {
        // The `?` help overlay captures the surface: only `?`/Esc dismiss it.
        translate_help_key(key)
    } else if is_log {
        // The log view owns the whole key surface while open (ADR-0027); filtering is
        // a list-view concern, so `is_typing` cannot be set here.
        translate_log_key(key)
    } else if is_info {
        // The info view likewise owns its key surface while open (ADR-0030); it is a
        // list-only affordance, so `is_typing` cannot be set here either.
        translate_info_key(key)
    } else if is_tree {
        // The run-tree view owns its key surface while open (ADR-0068); like log/info it
        // is a list-only affordance, so `is_typing` cannot be set here either.
        translate_tree_key(key)
    } else if is_typing {
        translate_filter_key(key)
    } else {
        translate_list_key(key)
    }
}

/// Help-overlay keys: `?` toggles it back off and `Esc` closes it; everything else is
/// captured (returns [`Control::Continue`]) so a key meant to dismiss help never falls
/// through to the base view. The toggles ride the [`UiIntent`] path so they reuse
/// `apply_intent`'s plumbing.
fn translate_help_key(key: KeyEvent) -> Control {
    match key.code {
        KeyCode::Char('?') => Control::Intent(UiIntent::HelpToggle),
        KeyCode::Esc => Control::Intent(UiIntent::HelpClose),
        _ => Control::Continue,
    }
}

/// Info-view keys (ADR-0030): `i`/`Esc` back to the list, `q`/Ctrl-C quit, `Ctrl-R`
/// reload, `?` help. Everything else is inert — the info view is a static detail page
/// with no scroll surface, so it binds nothing but the exit-toggle, quit, reload and
/// help. Emits pure [`UiIntent`]s the caller applies to the model.
fn translate_info_key(key: KeyEvent) -> Control {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Quit,
        // Ctrl-R reloads the config globally, live in every base view.
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Reload,
        KeyCode::Char('q') => Control::Quit,
        // Back to the list: both the toggle key and Esc.
        KeyCode::Char('i') => Control::Intent(UiIntent::InfoToggle),
        KeyCode::Esc => Control::Intent(UiIntent::InfoExit),
        KeyCode::Char('?') => Control::Intent(UiIntent::HelpToggle),
        _ => Control::Continue,
    }
}

/// Run-tree-view keys (ADR-0068): `Esc` back to the list, `q`/Ctrl-C quit, `Ctrl-R`
/// reload, `k`/`↑` and `j`/`↓` move the cursor, `Enter`/`Space` toggle collapse, `h`/`←`
/// collapse (else step to parent), `l`/`→` expand (else step to first child), `g` top,
/// `f` toggle follow, `G` follow the frontier, `E`/`A` expand-all/collapse-all, `?` help.
/// `o` drills into the flat log (at the cursor node, or the whole-service log when the tree
/// is empty — the empty-tree escape). Everything else is inert. The tree is the **default**
/// run view — the open key (`o`) lives in [`translate_list_key`]. Emits pure [`UiIntent`]s
/// the caller applies to the model.
fn translate_tree_key(key: KeyEvent) -> Control {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Quit,
        // Ctrl-R reloads the config globally, live in every base view.
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Reload,
        KeyCode::Char('q') => Control::Quit,
        KeyCode::Esc => Control::Intent(UiIntent::TreeExit),
        KeyCode::Char('k') | KeyCode::Up => Control::Intent(UiIntent::TreeCursorUp),
        KeyCode::Char('j') | KeyCode::Down => Control::Intent(UiIntent::TreeCursorDown),
        KeyCode::Enter | KeyCode::Char(' ') => Control::Intent(UiIntent::TreeToggleCollapse),
        KeyCode::Char('h') | KeyCode::Left => Control::Intent(UiIntent::TreeCollapse),
        KeyCode::Char('l') | KeyCode::Right => Control::Intent(UiIntent::TreeExpand),
        // `o` jumps to the log view anchored at the cursor node's first output line (ADR-0068)
        // — the full, un-elided output the body rows summarise.
        KeyCode::Char('o') => Control::Intent(UiIntent::TreeOpenLogAtNode),
        KeyCode::Char('g') => Control::Intent(UiIntent::TreeFirst),
        // `f` toggles follow; `G` jumps to the frontier and follows (ADR-0068), mirroring
        // the log view's `f`/`G`.
        KeyCode::Char('f') => Control::Intent(UiIntent::TreeFollowToggle),
        KeyCode::Char('G') => Control::Intent(UiIntent::TreeFollowFrontier),
        // Expand-all / collapse-all (`E`/`A`, ADR-0068 divergence from the ADR's `L`/`H`).
        KeyCode::Char('E') => Control::Intent(UiIntent::TreeExpandAll),
        KeyCode::Char('A') => Control::Intent(UiIntent::TreeCollapseAll),
        KeyCode::Char('?') => Control::Intent(UiIntent::HelpToggle),
        _ => Control::Continue,
    }
}

/// Log-view keys (ADR-0027): `o`/`Esc` back to the **tree** the log drilled down from (or
/// the list, ADR-0068 amendment), `q`/Ctrl-C quit, `Ctrl-R`
/// reload, `k`/`↑` and `j`/`↓` scroll a line, `Ctrl-U`/`Ctrl-D` half-page,
/// `PageUp`/`PageDown` page, `g`/`G` top/bottom, `f` toggle follow, `?` help. Everything
/// else is inert. Note `i` is **not** bound here — it does not scroll (the old `i`-scroll
/// was the headline bug). Emits pure [`UiIntent`]s the caller applies to the model — no
/// scroll state lives in the shell.
fn translate_log_key(key: KeyEvent) -> Control {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Quit,
        // Ctrl-U/Ctrl-D page half a viewport; checked before the bare-char arms below so
        // their control-modified forms route to paging, not a bare `u`/`d`.
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            Control::Intent(UiIntent::LogHalfPageUp)
        }
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            Control::Intent(UiIntent::LogHalfPageDown)
        }
        // Ctrl-R reloads the config globally, live in every base view.
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Reload,
        KeyCode::Char('q') => Control::Quit,
        // Back to the origin — the tree the log drilled down from, else the list (both the
        // toggle key `o`, ADR-0066 moved it off `l`, and Esc; routed by `log_from_tree`).
        KeyCode::Char('o') => Control::Intent(UiIntent::LogToggle),
        KeyCode::Esc => Control::Intent(UiIntent::LogExit),
        // Scroll: k/up older, j/down newer (`i` deliberately does NOT scroll).
        KeyCode::Char('k') | KeyCode::Up => Control::Intent(UiIntent::LogScrollUp),
        KeyCode::Char('j') | KeyCode::Down => Control::Intent(UiIntent::LogScrollDown),
        KeyCode::PageUp => Control::Intent(UiIntent::LogPageUp),
        KeyCode::PageDown => Control::Intent(UiIntent::LogPageDown),
        KeyCode::Char('g') => Control::Intent(UiIntent::LogTop),
        KeyCode::Char('G') => Control::Intent(UiIntent::LogBottom),
        KeyCode::Char('f') => Control::Intent(UiIntent::LogFollowToggle),
        KeyCode::Char('?') => Control::Intent(UiIntent::HelpToggle),
        _ => Control::Continue,
    }
}

/// List-mode keys (not typing): quit (`q`/Ctrl-C), start/stop the selected service
/// (`s`/`x`, ADR-0026), fire the selected idle service (`t`), restart the selected
/// service (`r`) / reload the config
/// (`Ctrl-R`, ADR-0028), selection movement (`↑`/`k`, `↓`/`j`), first/last (`g`/`G`),
/// `Enter`/`Space` to toggle the selected group's collapse and `h`/`←`/`l`/`→` to
/// collapse/expand it directionally (ADR-0066), `/` to begin filtering, Esc to
/// clear an active filter, and `?` for the help overlay. `s`/`x`/`r` are emitted
/// unconditionally here (the app gates/resolves them by the selected service's state);
/// `o` drills into the selected service's run tree — the default run view (ADR-0068
/// amendment; the flat log is a drill-down from a tree node, the old `e` open retired) —
/// and `i` opens its info/detail view (ADR-0030).
///
/// Quit is a single key (`q`/`Ctrl-C`). Reload is `Ctrl-R` (global, also live in the
/// log/info tables); the bare `r` restarts the selected service — both list-mode only.
fn translate_list_key(key: KeyEvent) -> Control {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Quit,
        // Ctrl-R reloads the config (ADR-0028); checked before the bare `r` restart arm.
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => Control::Reload,
        // q = quit (raises the graceful drain).
        KeyCode::Char('q') => Control::Quit,
        // s = start, x = stop the selected service (distinct keys, ADR-0026).
        KeyCode::Char('s') => Control::StartSelected,
        KeyCode::Char('x') => Control::StopSelected,
        // t = fire the selected service, forcing one run whatever its kind. The app
        // gates it to an idle service; a `t` on a non-idle service is a silent no-op.
        KeyCode::Char('t') => Control::FireSelected,
        // r = restart the selected service (ADR-0028).
        KeyCode::Char('r') => Control::RestartSelected,
        // o = drill into the selected service's run tree — the default run view since the
        // ADR-0068 amendment (the flat log is a drill-down reached from a tree node; the old
        // peer `e` open is retired). Unconditional: `TreeOpen` needs no trace.
        KeyCode::Char('o') => Control::Intent(UiIntent::TreeOpen),
        // i = open the selected service's info/detail view (ADR-0030).
        KeyCode::Char('i') => Control::Intent(UiIntent::InfoToggle),
        KeyCode::Up | KeyCode::Char('k') => Control::Intent(UiIntent::SelectUp),
        KeyCode::Down | KeyCode::Char('j') => Control::Intent(UiIntent::SelectDown),
        // g/G jump to the first/last visible row.
        KeyCode::Char('g') => Control::Intent(UiIntent::SelectFirst),
        KeyCode::Char('G') => Control::Intent(UiIntent::SelectLast),
        // Enter/Space toggle the selected group's collapse state (ADR-0066); a no-op on a
        // service row (`selected_card()` is `Some` there, so the model ignores it).
        KeyCode::Enter | KeyCode::Char(' ') => Control::Intent(UiIntent::ToggleCollapse),
        // h/← collapse, l/→ expand the selected group (ADR-0066). On a service row these
        // resolve to its parent group and the selection follows to the header — see
        // `selected_group_target`; never a no-op on a leaf.
        KeyCode::Char('h') | KeyCode::Left => Control::Intent(UiIntent::GroupCollapse),
        KeyCode::Char('l') | KeyCode::Right => Control::Intent(UiIntent::GroupExpand),
        KeyCode::Char('/') => Control::Intent(UiIntent::FilterBegin),
        KeyCode::Char('?') => Control::Intent(UiIntent::HelpToggle),
        // Esc with no typing in progress clears an Active filter (a no-op if Off).
        KeyCode::Esc => Control::Intent(UiIntent::FilterClear),
        _ => Control::Continue,
    }
}

/// Filter-typing keys: Ctrl-C still quits (mirror list mode — it must not insert a
/// `c`); a **control-modified char other than Ctrl-C is inert** (so `Ctrl-R` while
/// typing does not insert a literal `r` — the interpretation's "Ctrl-R inert mid-typing"
/// rule); printable characters build the filter, Backspace edits, Enter confirms (stay
/// filtered, leave typing), Esc cancels (clear the filter, leave typing).
fn translate_filter_key(key: KeyEvent) -> Control {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c') if control => Control::Quit,
        // Any other control combo (e.g. Ctrl-R) is inert while typing — never a literal
        // char in the filter.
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
    use super::*;
    // The default style the `list_view` unit tests below render with; the shell's
    // own `style` now comes from config (see `Shell::enter`), so this is test-only.
    use crate::layout::DEFAULT_ICON;
    use crate::sparkline::DEFAULT_SPARK_STYLE;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Translate in list mode (the common case): no overlay, not typing, not in the
    /// log/info/tree view.
    fn list(key: KeyEvent) -> Control {
        translate_key(false, false, false, false, false, key)
    }

    /// Translate while the model reports it is mid-filter-typing.
    fn typing(key: KeyEvent) -> Control {
        translate_key(false, true, false, false, false, key)
    }

    /// Translate while the log view is open (ADR-0027).
    fn logview(key: KeyEvent) -> Control {
        translate_key(false, false, true, false, false, key)
    }

    /// Translate while the info view is open (ADR-0030).
    fn infoview(key: KeyEvent) -> Control {
        translate_key(false, false, false, true, false, key)
    }

    /// Translate while the run-tree view is open (ADR-0068).
    fn treeview(key: KeyEvent) -> Control {
        translate_key(false, false, false, false, true, key)
    }

    /// Translate while the `?` help overlay is open: the capturing surface.
    fn help(key: KeyEvent) -> Control {
        translate_key(true, false, false, false, false, key)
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
    fn q_and_ctrl_c_quit() {
        assert_eq!(list(key('q')), Control::Quit);
        assert_eq!(list(ctrl('c')), Control::Quit);
    }

    #[test]
    fn quit_is_a_single_key_and_shift_q_is_inert() {
        // Quit is one key (`q`/Ctrl-C); the old force-quit `Q` is gone. So bare `Q` is
        // inert in every base view.
        assert_eq!(list(key('q')), Control::Quit);
        assert_eq!(list(ctrl('c')), Control::Quit);
        assert_eq!(list(key('Q')), Control::Continue);
        assert_eq!(logview(key('q')), Control::Quit);
        assert_eq!(logview(key('Q')), Control::Continue);
        assert_eq!(infoview(key('q')), Control::Quit);
        assert_eq!(infoview(key('Q')), Control::Continue);
    }

    #[test]
    fn a_printable_char_while_typing_is_filter_input_not_a_command() {
        // While typing a filter, a printable char is filter input, never a command (the
        // routing the filter table guarantees) — e.g. `q`/`?` push rather than quitting
        // or opening help.
        assert_eq!(typing(key('q')), Control::Intent(UiIntent::FilterPush('q')));
        assert_eq!(typing(key('?')), Control::Intent(UiIntent::FilterPush('?')));
    }

    #[test]
    fn ctrl_r_is_inert_while_typing() {
        // The control-modified-char guard: Ctrl-R while typing must NOT insert a literal
        // `r` into the filter (interpretation: Ctrl-R inert mid-typing). Ctrl-C still
        // quits; a printable char still appends.
        assert_eq!(typing(ctrl('r')), Control::Continue);
        assert_eq!(typing(ctrl('c')), Control::Quit);
        assert_eq!(typing(key('?')), Control::Intent(UiIntent::FilterPush('?')));
    }

    #[test]
    fn removed_keys_are_inert() {
        // The old `Q` (force-quit), `S` (stop), and bare `R` (reload) keys are gone — `x`
        // stops and `Ctrl-R` reloads now. Their old carriers are inert in every view.
        assert_eq!(list(key('Q')), Control::Continue);
        assert_eq!(list(key('S')), Control::Continue);
        assert_eq!(list(key('R')), Control::Continue);
        assert_eq!(logview(key('Q')), Control::Continue);
        assert_eq!(infoview(key('Q')), Control::Continue);
    }

    #[test]
    fn help_overlay_captures_keys() {
        // The `?` help overlay captures its surface: `?` toggles it back off, `Esc`
        // closes it, and everything else is inert (does not pass through to the base
        // view) — so `q` while help is open does not quit.
        assert_eq!(help(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(
            help(code(KeyCode::Esc)),
            Control::Intent(UiIntent::HelpClose)
        );
        assert_eq!(help(key('q')), Control::Continue);
        assert_eq!(help(key('j')), Control::Continue);
    }

    #[test]
    fn restore_terminal_is_safe_to_call_repeatedly() {
        // The panic hook and the RAII guard both call `restore_terminal`; it must be
        // idempotent (no panic, no double-restore hazard) even with no terminal entered.
        // Calling it twice in a row stands in for the hook-then-Drop ordering.
        restore_terminal();
        restore_terminal();
    }

    #[test]
    fn panic_guard_install_and_drop_are_balanced() {
        // The PanicGuard's lifecycle must be balanced: `install` moves the previous hook
        // into the terminal-restoring hook, and drop removes that hook (reinstalling the
        // default via `take_hook`'s side effect) — so the restoring hook never outlives
        // the session. We assert install→drop runs cleanly and leaves a callable hook in
        // place (taking it back out does not panic), WITHOUT triggering a real panic —
        // the global panic hook is process-wide, so firing a panic here would race the
        // parallel test harness. The hook's *effect* (restoring the terminal) is covered
        // by `restore_terminal_is_safe_to_call_repeatedly`; this covers the guard's
        // install/drop bookkeeping.
        let before = std::panic::take_hook();
        std::panic::set_hook(before); // put it back; we only needed to prove one exists
        {
            let _guard = PanicGuard::install();
            // The restoring hook is installed here; dropping `_guard` removes it and
            // leaves the default hook in place.
        }
        // A hook is still installed and callable (taking it out and putting it back is a
        // no-panic round-trip) — proof the guard left the slot in a valid state.
        let restored = std::panic::take_hook();
        std::panic::set_hook(restored);
    }

    #[test]
    fn list_r_lower_is_restart_and_ctrl_r_is_reload() {
        // `r` restarts the selected service (list-mode only); `Ctrl-R` is a global cold
        // reload of the config (ADR-0028).
        assert_eq!(list(key('r')), Control::RestartSelected);
        assert_eq!(list(ctrl('r')), Control::Reload);
    }

    #[test]
    fn ctrl_r_maps_to_reload() {
        // `Ctrl-R` reloads the config from every base view (list/log/info) — a global key,
        // not a per-service one.
        assert_eq!(list(ctrl('r')), Control::Reload);
        assert_eq!(logview(ctrl('r')), Control::Reload);
        assert_eq!(infoview(ctrl('r')), Control::Reload);
    }

    #[test]
    fn restart_is_inert_in_the_filter_and_log_tables() {
        // `r` (restart) is list-mode only: while typing a filter it is literal input, and
        // in the log view it is inert (the log key table owns the surface). `Ctrl-R` is
        // inert mid-typing (the control-modified-char guard).
        assert_eq!(typing(key('r')), Control::Intent(UiIntent::FilterPush('r')));
        assert_eq!(typing(ctrl('r')), Control::Continue);
        assert_eq!(logview(key('r')), Control::Continue);
    }

    #[test]
    fn navigation_keys_map_to_selection_intents() {
        assert_eq!(list(code(KeyCode::Up)), Control::Intent(UiIntent::SelectUp));
        assert_eq!(list(key('k')), Control::Intent(UiIntent::SelectUp));
        assert_eq!(
            list(code(KeyCode::Down)),
            Control::Intent(UiIntent::SelectDown)
        );
        assert_eq!(list(key('j')), Control::Intent(UiIntent::SelectDown));
    }

    #[test]
    fn digit_keys_are_no_ops() {
        // The number-jump is gone (the `#` column it mirrored was removed): every digit
        // falls through to `Continue`, doing nothing — not even a silent partial jump.
        assert_eq!(list(key('1')), Control::Continue);
        assert_eq!(list(key('9')), Control::Continue);
        assert_eq!(list(key('0')), Control::Continue);
    }

    #[test]
    fn slash_begins_filter_typing() {
        assert_eq!(list(key('/')), Control::Intent(UiIntent::FilterBegin));
    }

    #[test]
    fn esc_in_list_mode_clears_an_active_filter() {
        // Not typing + Esc → FilterClear (clears an Active filter back to Off; a no-op
        // when already Off).
        assert_eq!(
            list(code(KeyCode::Esc)),
            Control::Intent(UiIntent::FilterClear)
        );
    }

    #[test]
    fn filter_typing_chars_build_and_backspace_edits() {
        assert_eq!(typing(key('d')), Control::Intent(UiIntent::FilterPush('d')));
        assert_eq!(
            typing(code(KeyCode::Backspace)),
            Control::Intent(UiIntent::FilterPop)
        );
        // While typing, 'q' is a literal character, NOT a quit.
        assert_eq!(typing(key('q')), Control::Intent(UiIntent::FilterPush('q')));
    }

    #[test]
    fn ctrl_c_quits_even_while_typing_a_filter() {
        // A Ctrl-C while typing must quit, not insert a 'c'.
        assert_eq!(typing(ctrl('c')), Control::Quit);
    }

    #[test]
    fn enter_confirms_the_filter() {
        assert_eq!(
            typing(code(KeyCode::Enter)),
            Control::Intent(UiIntent::FilterConfirm)
        );
    }

    #[test]
    fn esc_clears_the_filter_while_typing() {
        assert_eq!(
            typing(code(KeyCode::Esc)),
            Control::Intent(UiIntent::FilterClear)
        );
    }

    #[test]
    fn stop_is_x_not_a_bare_destructive_key() {
        // s = start, x = stop the selected service (ADR-0026). The shell emits them
        // neutrally; the app gates by state and resolves the name. The old `S` stop is
        // gone (and `x` is the deliberate stop key, not a destructive accident).
        assert_eq!(list(key('s')), Control::StartSelected);
        assert_eq!(list(key('x')), Control::StopSelected);
        assert_eq!(list(key('t')), Control::FireSelected);
        assert_eq!(list(key('S')), Control::Continue);
    }

    #[test]
    fn other_keys_continue() {
        // An unbound key is inert (`x` is now Stop, so use `z`).
        assert_eq!(list(key('z')), Control::Continue);
        // A bare Ctrl-less 'c' is not quit (only Ctrl-C is).
        assert_eq!(list(key('c')), Control::Continue);
    }

    #[test]
    fn k_is_up_in_list_and_log() {
        // `k`/`j` move up/down everywhere (AC 1/13): selection in the list, scroll in the
        // log view.
        assert_eq!(list(key('k')), Control::Intent(UiIntent::SelectUp));
        assert_eq!(list(key('j')), Control::Intent(UiIntent::SelectDown));
        assert_eq!(logview(key('k')), Control::Intent(UiIntent::LogScrollUp));
        assert_eq!(logview(key('j')), Control::Intent(UiIntent::LogScrollDown));
    }

    #[test]
    fn i_never_scrolls() {
        // AC 2/13: `i` never scrolls the log — it is inert there (the headline bug fix);
        // in the list it opens the info view.
        assert_eq!(logview(key('i')), Control::Continue);
        assert_eq!(list(key('i')), Control::Intent(UiIntent::InfoToggle));
    }

    #[test]
    fn g_and_shift_g_select_first_and_last() {
        // AC 3: list `g`/`G` jump the selection to the first/last visible row.
        assert_eq!(list(key('g')), Control::Intent(UiIntent::SelectFirst));
        assert_eq!(list(key('G')), Control::Intent(UiIntent::SelectLast));
    }

    #[test]
    fn list_keys_map_to_the_new_control_table() {
        // The full list-mode key table after the overhaul: movement, first/last,
        // start/stop/restart, reload, log/info, find, help, quit.
        assert_eq!(list(key('q')), Control::Quit);
        assert_eq!(list(ctrl('c')), Control::Quit);
        assert_eq!(list(key('s')), Control::StartSelected);
        assert_eq!(list(key('x')), Control::StopSelected);
        assert_eq!(list(key('t')), Control::FireSelected);
        assert_eq!(list(key('r')), Control::RestartSelected);
        assert_eq!(list(ctrl('r')), Control::Reload);
        // `o` drills into the run tree now — the default run view (ADR-0068 amendment);
        // `l`/`→` expand a group.
        assert_eq!(list(key('o')), Control::Intent(UiIntent::TreeOpen));
        assert_eq!(list(key('i')), Control::Intent(UiIntent::InfoToggle));
        assert_eq!(list(code(KeyCode::Up)), Control::Intent(UiIntent::SelectUp));
        assert_eq!(list(key('k')), Control::Intent(UiIntent::SelectUp));
        assert_eq!(
            list(code(KeyCode::Down)),
            Control::Intent(UiIntent::SelectDown)
        );
        assert_eq!(list(key('j')), Control::Intent(UiIntent::SelectDown));
        assert_eq!(list(key('g')), Control::Intent(UiIntent::SelectFirst));
        assert_eq!(list(key('G')), Control::Intent(UiIntent::SelectLast));
        assert_eq!(
            list(code(KeyCode::Enter)),
            Control::Intent(UiIntent::ToggleCollapse)
        );
        assert_eq!(list(key(' ')), Control::Intent(UiIntent::ToggleCollapse));
        // h/← collapse, l/→ expand the selected group (ADR-0066).
        assert_eq!(list(key('h')), Control::Intent(UiIntent::GroupCollapse));
        assert_eq!(
            list(code(KeyCode::Left)),
            Control::Intent(UiIntent::GroupCollapse)
        );
        assert_eq!(list(key('l')), Control::Intent(UiIntent::GroupExpand));
        assert_eq!(
            list(code(KeyCode::Right)),
            Control::Intent(UiIntent::GroupExpand)
        );
        assert_eq!(list(key('/')), Control::Intent(UiIntent::FilterBegin));
        assert_eq!(list(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(
            list(code(KeyCode::Esc)),
            Control::Intent(UiIntent::FilterClear)
        );
    }

    #[test]
    fn o_opens_the_tree_view_from_the_list_and_e_is_retired() {
        // ADR-0068 amendment: `o` drills into the run tree — the default run view —
        // from the list. The old peer `e` open is retired: inert in both the list and the
        // tree (`Esc` is the only way back out of the tree).
        assert_eq!(list(key('o')), Control::Intent(UiIntent::TreeOpen));
        assert_eq!(list(key('e')), Control::Continue);
        assert_eq!(treeview(key('e')), Control::Continue);
        // `Esc` returns to the list.
        assert_eq!(
            treeview(code(KeyCode::Esc)),
            Control::Intent(UiIntent::TreeExit)
        );
    }

    #[test]
    fn tree_keys_map_to_their_intents() {
        // ADR-0068: every key in the tree table is bound. Movement, toggle, the
        // directional collapse/expand, first/last, expand-all/collapse-all, help, and the
        // global quit/reload that stay live in every base view.
        assert_eq!(treeview(key('k')), Control::Intent(UiIntent::TreeCursorUp));
        assert_eq!(
            treeview(code(KeyCode::Up)),
            Control::Intent(UiIntent::TreeCursorUp)
        );
        assert_eq!(
            treeview(key('j')),
            Control::Intent(UiIntent::TreeCursorDown)
        );
        assert_eq!(
            treeview(code(KeyCode::Down)),
            Control::Intent(UiIntent::TreeCursorDown)
        );
        assert_eq!(
            treeview(code(KeyCode::Enter)),
            Control::Intent(UiIntent::TreeToggleCollapse)
        );
        assert_eq!(
            treeview(key(' ')),
            Control::Intent(UiIntent::TreeToggleCollapse)
        );
        assert_eq!(treeview(key('h')), Control::Intent(UiIntent::TreeCollapse));
        assert_eq!(
            treeview(code(KeyCode::Left)),
            Control::Intent(UiIntent::TreeCollapse)
        );
        assert_eq!(treeview(key('l')), Control::Intent(UiIntent::TreeExpand));
        assert_eq!(
            treeview(code(KeyCode::Right)),
            Control::Intent(UiIntent::TreeExpand)
        );
        assert_eq!(
            treeview(key('o')),
            Control::Intent(UiIntent::TreeOpenLogAtNode),
            "o jumps to the log anchored at the node (ADR-0068)"
        );
        assert_eq!(treeview(key('g')), Control::Intent(UiIntent::TreeFirst));
        assert_eq!(
            treeview(key('f')),
            Control::Intent(UiIntent::TreeFollowToggle)
        );
        assert_eq!(
            treeview(key('G')),
            Control::Intent(UiIntent::TreeFollowFrontier)
        );
        assert_eq!(treeview(key('E')), Control::Intent(UiIntent::TreeExpandAll));
        assert_eq!(
            treeview(key('A')),
            Control::Intent(UiIntent::TreeCollapseAll)
        );
        assert_eq!(treeview(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(treeview(key('q')), Control::Quit);
        assert_eq!(treeview(ctrl('c')), Control::Quit);
        assert_eq!(treeview(ctrl('r')), Control::Reload);
        // An unbound key is inert (never falls through to the list).
        assert_eq!(treeview(key('z')), Control::Continue);
    }

    #[test]
    fn enter_and_space_toggle_the_selected_group_collapse() {
        // ADR-0066: both `Enter` and `Space` toggle the selected group's collapse state;
        // the model makes them a no-op on a service row.
        assert_eq!(
            list(code(KeyCode::Enter)),
            Control::Intent(UiIntent::ToggleCollapse)
        );
        assert_eq!(list(key(' ')), Control::Intent(UiIntent::ToggleCollapse));
    }

    #[test]
    fn o_opens_the_tree_view_from_the_list() {
        // ADR-0068 amendment: `o` in the list view drills into the selected service's run
        // tree — the default run view (the flat log is a drill-down from a tree node); `l`
        // still expands the selected group.
        assert_eq!(list(key('o')), Control::Intent(UiIntent::TreeOpen));
        assert_eq!(list(key('l')), Control::Intent(UiIntent::GroupExpand));
    }

    #[test]
    fn log_view_keys_map_to_log_intents() {
        // ADR-0027 log-view key table, after the overhaul: k/j (not i) scroll, Ctrl-U/D
        // half-page, PgUp/PgDn page, g/G top/bottom, f follow, ? help — no `i`.
        // `o` pops back to the origin — the tree or the list (ADR-0068 amendment, routed by
        // `log_from_tree`); `l` is now inert here.
        assert_eq!(logview(key('o')), Control::Intent(UiIntent::LogToggle));
        assert_eq!(logview(key('l')), Control::Continue);
        assert_eq!(
            logview(code(KeyCode::Esc)),
            Control::Intent(UiIntent::LogExit)
        );
        assert_eq!(logview(key('k')), Control::Intent(UiIntent::LogScrollUp));
        assert_eq!(
            logview(code(KeyCode::Up)),
            Control::Intent(UiIntent::LogScrollUp)
        );
        assert_eq!(logview(key('j')), Control::Intent(UiIntent::LogScrollDown));
        assert_eq!(
            logview(code(KeyCode::Down)),
            Control::Intent(UiIntent::LogScrollDown)
        );
        assert_eq!(logview(ctrl('u')), Control::Intent(UiIntent::LogHalfPageUp));
        assert_eq!(
            logview(ctrl('d')),
            Control::Intent(UiIntent::LogHalfPageDown)
        );
        assert_eq!(
            logview(code(KeyCode::PageUp)),
            Control::Intent(UiIntent::LogPageUp)
        );
        assert_eq!(
            logview(code(KeyCode::PageDown)),
            Control::Intent(UiIntent::LogPageDown)
        );
        assert_eq!(logview(key('g')), Control::Intent(UiIntent::LogTop));
        assert_eq!(logview(key('G')), Control::Intent(UiIntent::LogBottom));
        assert_eq!(
            logview(key('f')),
            Control::Intent(UiIntent::LogFollowToggle)
        );
        assert_eq!(logview(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(logview(key('q')), Control::Quit);
        assert_eq!(logview(ctrl('c')), Control::Quit);
        // `i` is inert in the log view now (it never scrolls — the headline bug fix).
        assert_eq!(logview(key('i')), Control::Continue);
        // Unrelated keys are inert in the log view (e.g. start/stop are list-only).
        assert_eq!(logview(key('s')), Control::Continue);
    }

    #[test]
    fn i_opens_the_info_view_from_the_list() {
        // ADR-0030: `i` in the list view toggles into the selected service's info page.
        assert_eq!(list(key('i')), Control::Intent(UiIntent::InfoToggle));
    }

    #[test]
    fn info_view_keys_map_to_info_intents() {
        // ADR-0030 info-view key table: `i`/`Esc` exit, `q`/Ctrl-C quit, `Ctrl-R` reload,
        // `?` help; the old `Q` is inert.
        assert_eq!(infoview(key('i')), Control::Intent(UiIntent::InfoToggle));
        assert_eq!(
            infoview(code(KeyCode::Esc)),
            Control::Intent(UiIntent::InfoExit)
        );
        assert_eq!(infoview(key('q')), Control::Quit);
        assert_eq!(infoview(ctrl('c')), Control::Quit);
        assert_eq!(infoview(ctrl('r')), Control::Reload);
        assert_eq!(infoview(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(infoview(key('Q')), Control::Continue);
        // The static detail page binds nothing else (log scroll keys are inert here).
        assert_eq!(infoview(key('j')), Control::Continue);
        assert_eq!(infoview(key('g')), Control::Continue);
        // Both the tree's expand key (`l`) and the log key (`o`) are list-only, inert here.
        assert_eq!(infoview(key('l')), Control::Continue);
        assert_eq!(infoview(key('o')), Control::Continue);
    }

    #[test]
    fn translate_key_routes_to_info_when_in_the_info_view() {
        // With `is_info` set, `i`/`Esc` route through the info table (not the list table).
        assert_eq!(infoview(key('i')), Control::Intent(UiIntent::InfoToggle));
        assert_eq!(
            infoview(code(KeyCode::Esc)),
            Control::Intent(UiIntent::InfoExit)
        );
    }

    #[test]
    fn badge_styling_keeps_the_modifier_baseline_with_color_off() {
        // With color OFF the signal survives in the modifier: crashed bolds, stopped
        // dims, idle plain.
        assert!(badge_style(Badge::Crashed, false)
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(badge_style(Badge::Stopped, false)
            .add_modifier
            .contains(Modifier::DIM));
        assert_eq!(badge_style(Badge::Idle, false), Style::default());
        // No color is layered when off.
        assert_eq!(badge_style(Badge::Busy, false).fg, None);
        assert_eq!(badge_style(Badge::Crashed, false).fg, None);
    }

    #[test]
    fn badge_styling_layers_color_additively_when_on() {
        // With color ON the fg is added but the modifier baseline is RETAINED.
        let crashed = badge_style(Badge::Crashed, true);
        assert_eq!(crashed.fg, Some(Color::Red));
        assert!(
            crashed.add_modifier.contains(Modifier::BOLD),
            "crashed keeps bold under color"
        );
        let stopped = badge_style(Badge::Stopped, true);
        assert_eq!(stopped.fg, Some(Color::DarkGray));
        assert!(
            stopped.add_modifier.contains(Modifier::DIM),
            "stopped keeps dim under color"
        );
        // The live/transitional states pop bright white; stopped dark-gray; idle stays
        // neutral.
        assert_eq!(badge_style(Badge::Starting, true).fg, Some(Color::White));
        assert_eq!(badge_style(Badge::Busy, true).fg, Some(Color::White));
        assert_eq!(badge_style(Badge::Stopping, true).fg, Some(Color::White));
        assert_eq!(badge_style(Badge::Idle, true).fg, None);
    }

    #[test]
    fn header_accent_is_plain_off_and_run_state_colored_on() {
        assert_eq!(
            header_accent_style(RunState::Running, false),
            Style::default()
        );
        assert_eq!(
            header_accent_style(RunState::Running, true).fg,
            Some(Color::Green)
        );
        assert_eq!(
            header_accent_style(RunState::Stopped, true).fg,
            Some(Color::DarkGray)
        );
        assert_eq!(
            header_accent_style(RunState::Quitting, true).fg,
            Some(Color::Cyan)
        );
    }

    #[test]
    fn popup_legends_are_bare_and_tight() {
        // The `?` help overlay marks keys as the centered-popup convention requires —
        // each pressable key wrapped in `[…]` and joined with a tight `/`. The exception is
        // the list help overlay's `!` orphan sigil row, which is not a pressable key and
        // stays bare (no brackets).
        use crate::model::ViewMode;
        for view in [
            ViewMode::List,
            ViewMode::Log {
                service: "svc".into(),
            },
            ViewMode::Info {
                service: "svc".into(),
            },
        ] {
            for line in help_lines(&view, false) {
                // The `!` orphan sigil row is not a key — it stays bare.
                if line.starts_with('!') {
                    assert!(!line.contains('['), "sigil row stays bare: {line:?}");
                    continue;
                }
                // A key row: the bracketed key cell (up to and including the first `]`)
                // carries the brackets and joins tightly (no spaced ` / `).
                let (before, _) = line.split_once(']').expect("a key row is bracketed");
                let key_cell = format!("{before}]");
                assert!(
                    key_cell.contains('[') && key_cell.contains(']'),
                    "help key cell is bracketed: {line:?}"
                );
                assert!(
                    !key_cell.contains(" / "),
                    "help key cell joins tightly: {line:?}"
                );
            }
        }
    }

    #[test]
    fn legend_spans_whiten_the_key_and_keep_prose_base() {
        // With color on, the glyph(s) between the brackets carry `Color::White`, while
        // the brackets and the surrounding prose keep the base tone (here DIM) — and
        // concatenating the span texts reproduces the input exactly.
        let base = Style::default().add_modifier(Modifier::DIM);
        let spans = legend_spans("[s] start  [q] quit", base, true);
        let whitened: Vec<&str> = spans
            .iter()
            .filter(|s| s.style.fg == Some(Color::White))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(whitened, vec!["s", "q"], "only the key glyphs whiten");
        // Every non-white span carries the base tone (DIM) and no fg.
        for span in spans.iter().filter(|s| s.style.fg != Some(Color::White)) {
            assert!(
                span.style.add_modifier.contains(Modifier::DIM),
                "prose keeps the base DIM tone: {:?}",
                span.content
            );
            assert_eq!(
                span.style.fg, None,
                "prose carries no fg: {:?}",
                span.content
            );
        }
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "[s] start  [q] quit", "spans reproduce the input");
    }

    #[test]
    fn legend_spans_whiten_a_compound_key_as_one_unit() {
        // A compound key (internal `/`, `or`, spaces) is whitened as a whole inside its
        // single pair of brackets — one White span whose content is exactly the key phrase.
        let base = Style::default().add_modifier(Modifier::DIM);
        let spans = legend_spans("[k/j or ↑↓] scroll", base, true);
        let whitened: Vec<&str> = spans
            .iter()
            .filter(|s| s.style.fg == Some(Color::White))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(whitened, vec!["k/j or ↑↓"], "the whole key is one accent");
    }

    #[test]
    fn legend_spans_keep_a_follow_glyph_out_of_the_key() {
        // In `[f] follow ●` only `f` is the key (inside the brackets) — the live
        // `●`/`○` follow glyph stays in the label, base, so it is free to change with state.
        let base = Style::default().add_modifier(Modifier::DIM);
        for glyph in ['●', '○'] {
            let spans = legend_spans(&format!("[f] follow {glyph}"), base, true);
            let whitened: Vec<&str> = spans
                .iter()
                .filter(|s| s.style.fg == Some(Color::White))
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(
                whitened,
                vec!["f"],
                "only `f` whitens, not the follow glyph"
            );
            let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(joined, format!("[f] follow {glyph}"));
        }
    }

    #[test]
    fn legend_spans_are_one_base_span_with_color_off() {
        // With color off the legend degrades to a single base span, byte-identical to
        // the input (brackets included), with no white — the readable NO_COLOR fallback.
        let base = Style::default().add_modifier(Modifier::DIM);
        let spans = legend_spans("[s] start  [q] quit", base, false);
        assert_eq!(spans.len(), 1, "one span when color is off");
        assert_eq!(spans[0].content.as_ref(), "[s] start  [q] quit");
        assert_eq!(spans[0].style.fg, None, "no white with color off");
    }

    #[test]
    fn legend_spans_leave_a_stray_open_bracket_as_prose() {
        // A `[` with no closing `]` is not a key: the remainder (including the `[`) stays
        // base prose — no panic, no partial-key accent.
        let base = Style::default().add_modifier(Modifier::DIM);
        let spans = legend_spans("draining [1 service", base, true);
        assert!(
            spans.iter().all(|s| s.style.fg != Some(Color::White)),
            "an unclosed bracket introduces no white"
        );
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "draining [1 service");
    }

    #[test]
    fn styled_list_footer_never_whitens_prefix_or_affordance() {
        // A contextual legend footer with an active filter carries dynamic text — the
        // `▸ N name` prefix and the `· /needle (esc)` affordance. Only the hints middle is
        // scanned, so the keys (`[x]`, `[q]`) whiten but the name and the needle never do.
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel, UiIntent};
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("needle", "manual", false)],
        );
        // Make the one service busy (so `[x] stop` is live) and confirm a filter matching it.
        m.apply(
            ServiceEvent::FireStarted {
                service: "needle".into(),
            },
            m.started,
        );
        m.apply_intent(UiIntent::FilterBegin);
        for c in "needle".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        let v = list_view(&m, m.started, DEFAULT_SPARK_STYLE, 16);
        assert!(v.footer_is_legend, "the contextual footer is a legend");
        assert!(
            v.footer.contains("(esc)"),
            "the affordance is present: {:?}",
            v.footer
        );

        let line = styled_list_footer(&v.footer, v.footer_is_legend, true);
        let white: Vec<String> = line
            .spans
            .iter()
            .filter(|s| s.style.fg == Some(Color::White))
            .map(|s| s.content.to_string())
            .collect();
        // The keys whiten…
        assert!(
            white.contains(&"x".to_string()),
            "the stop key whitens: {white:?}"
        );
        assert!(
            white.contains(&"q".to_string()),
            "the quit key whitens: {white:?}"
        );
        // …but no dynamic text does: the service name / needle and the `▸` prefix never do.
        for w in &white {
            assert!(
                !w.contains("needle") && !w.contains('▸'),
                "dynamic text is never whitened: {w:?}"
            );
        }
        // The rendered spans still reproduce the footer byte-for-byte.
        let joined: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(joined, v.footer);
    }

    #[test]
    fn message_footer_is_not_scanned() {
        // A non-legend footer (a flash / prompt / drain message) is rendered as one
        // base span and never scanned — a literal `[x]` in dynamic text is not a key, so no
        // white is introduced.
        let line = styled_list_footer("reloaded [x] configs", false, true);
        assert_eq!(line.spans.len(), 1, "a message is one span, unscanned");
        assert_eq!(line.spans[0].style.fg, None, "no white in a message footer");
        assert_eq!(line.spans[0].content.as_ref(), "reloaded [x] configs");
    }

    /// The one-service model with its service armed to `Idle`, so the contextual footer
    /// advertises the full legend (the idle service's `[t] trigger`/`[r] restart` plus every
    /// global key) — the long legend the wrap tests exercise.
    fn idle_service_model() -> crate::model::DashboardModel {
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

    /// The contextual list footer for the armed one-service model — the long legend the
    /// wrap tests exercise.
    fn contextual_footer() -> String {
        use crate::layout::list_view;
        let m = idle_service_model();
        list_view(&m, m.started, DEFAULT_SPARK_STYLE, 16).footer
    }

    #[test]
    fn footer_wraps_on_hint_boundaries_never_mid_key() {
        let footer = contextual_footer();
        let lines = wrap_footer(&footer, 40);
        assert!(lines.len() > 1, "a 40-col legend wraps: {lines:?}");

        // Every hint token lands intact on exactly one line — no line breaks inside a hint.
        for hint in [
            "[ctrl-r] reload",
            "[o] tree",
            "[i] info",
            "[/] find",
            "[?] help",
            "[q] quit",
            "[t] trigger",
            "[r] restart",
        ] {
            let count = lines.iter().filter(|l| l.contains(hint)).count();
            assert_eq!(count, 1, "hint {hint:?} sits intact on one line: {lines:?}");
        }
        // No line dangles an open bracket at its edge (a split key), and none overflows the
        // width (every token fits 40 cols here).
        for l in &lines {
            assert!(
                !l.ends_with('['),
                "no line ends on a dangling bracket: {l:?}"
            );
            assert!(
                UnicodeWidthStr::width(l.as_str()) <= 40,
                "no wrapped line overflows the width: {l:?}",
            );
        }
    }

    #[test]
    fn wrap_footer_is_identity_when_it_fits() {
        // Regression guard: when the legend already fits, the wrap is byte-for-byte a no-op
        // — one line equal to the original, so every existing footer assertion is untouched.
        let footer = contextual_footer();
        assert_eq!(
            wrap_footer(&footer, 200),
            vec![footer.clone()],
            "a fitting legend is returned unchanged as one line",
        );
        // The bare drain footer survives the fits-case verbatim.
        let drain = "Quitting…  draining 1 service";
        assert_eq!(wrap_footer(drain, 200), vec![drain.to_string()]);
    }

    #[test]
    fn non_legend_footer_stays_one_line() {
        // A filter prompt / flash has no two-space hint boundary, so it tokenizes as one
        // atom and never wraps mid-word — an over-wide one stays a single (clipped) line,
        // exactly as today.
        let prompt = "/ filter: a_long_needle_being_typed_right_now_";
        assert_eq!(
            wrap_footer(prompt, 20),
            vec![prompt.to_string()],
            "a needle prompt never breaks mid-word",
        );
    }

    #[test]
    fn footer_rows_caps_at_the_body_floor() {
        // The pathological guard: on a short terminal the footer is capped so at least
        // `FOOTER_BODY_FLOOR` rows are left for the body, even when the legend would wrap to
        // more. At h = 8 the cap is `8 - TITLE_ROWS - 3 = 3`.
        let footer = contextual_footer();
        assert!(
            wrap_footer(&footer, 20).len() > 3,
            "the legend wraps past the cap at 20 cols",
        );
        assert_eq!(
            footer_rows(&footer, 20, 8).len(),
            3,
            "the footer is capped to term_h - TITLE_ROWS - FOOTER_BODY_FLOOR rows",
        );
        // The cap never falls below one row, even on a 1-cell-tall terminal.
        assert_eq!(footer_rows(&footer, 20, 1).len(), 1);
    }

    #[test]
    fn list_footer_wraps_and_keeps_all_keys() {
        // AC "applies to list": at a narrow width the list footer spans >1 row and the
        // buffer carries `quit` — a key a single-row footer would have truncated away.
        let (w, h) = (40u16, 24u16);
        let footer = contextual_footer();
        assert!(
            footer_rows(&footer, w, h).len() > 1,
            "the list footer wraps at 40 cols",
        );
        let terminal = render_list_buf(&idle_service_model(), w, h, false);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            whole.contains("quit"),
            "the wrapped footer keeps the last key visible: {whole:?}",
        );
        assert!(
            whole.contains("trigger"),
            "a mid-legend key stays visible too: {whole:?}",
        );
    }

    #[test]
    fn the_tree_paints_a_group_header_and_indented_members() {
        // Observed on a real `TestBackend`: a file-derived group header (📜 + name + member
        // count) is drawn, and its two members sit beneath it with `├─`/`└─` connectors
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
            card.group = "web.conf".to_string();
        }
        // Groups default to collapsed (ADR-0066); expand the header so its members render.
        m.select_initial(); // row 0 — the web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, false);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        // The `📜` occupies two cells; `TestBackend` paints its continuation cell as a space,
        // so scan the icon and name separately rather than pinning the exact gap.
        assert!(
            whole.contains("📜"),
            "the scroll icon is painted: {whole:?}"
        );
        // The collapse chevron now leads the Service cell, in front of the scroll icon (the
        // `#` column that used to hold it is gone) — `⊟ 📜`.
        assert!(
            whole.contains("⊟ 📜"),
            "the chevron leads the scroll icon: {whole:?}"
        );
        assert!(
            whole.contains("web.conf"),
            "the group name is painted: {whole:?}",
        );
        assert!(
            whole.contains("2 services"),
            "the member count is painted: {whole:?}",
        );
        // The wide emoji occupies two cells, so the buffer dump reads a placeholder space
        // after it — assert the connector + default icon prefix, not the name adjacency.
        assert!(
            whole.contains("├─ 🔹"),
            "the first member's connector + default icon is painted: {whole:?}",
        );
        assert!(
            whole.contains("└─ 🔹"),
            "the last member's connector + default icon is painted: {whole:?}",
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
        m.cards[0].group = "lunchbox.conf".to_string();
        m.cards[1].group = "lunchbox.conf".to_string();
        m.cards[2].group = "infra.conf".to_string();
        // A crashed member of lunchbox.conf; the group is collapsed by default (ADR-0066),
        // so the crash must ride the header alone.
        m.cards[1].badge = Badge::Crashed;

        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, true);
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
    fn a_group_row_paints_summed_errors_red() {
        // The group header's Errors cell shows the member-summed failure count, red when
        // > 0 — the same per-cell `fails_style` a service row takes.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("a", "manual", false),
                CardModel::seed("b", "manual", false),
            ],
        );
        for c in &mut m.cards {
            c.group = "web.conf".to_string();
        }
        // Failures sum to 7 with zero fires, so `7` is the only such digit on the group row
        // (member count is 2, runs 0, elapsed blank — no colliding `7`).
        m.cards[0].fail = 3;
        m.cards[1].fail = 4;
        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, true);
        let buf = terminal.backend().buffer();
        let gy = (0..h)
            .find(|&y| row_text(buf, y, w).contains("web.conf"))
            .expect("the group header row renders");
        let ex = (0..w)
            .find(|&x| glyph(buf, x, gy) == "7")
            .expect("the summed errors digit renders on the group row");
        assert_eq!(
            cell_fg(buf, ex, gy),
            Some(Color::Red),
            "the summed errors cell is red: {:?}",
            row_text(buf, gy, w),
        );
    }

    #[test]
    fn a_narrow_terminal_drops_the_group_counts_without_misaligning() {
        // At 80 cols `visible_columns` drops Runs/Errors, so a group's summed counts
        // vanish WITH those columns (a decision, not an oversight); at 120 they render. The
        // group row still aligns — icon/name/connectors intact, no panic.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy", "manual", false),
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for c in &mut m.cards {
            c.group = "web.conf".to_string();
        }
        m.cards[0].fires = 100;
        m.cards[1].fires = 57; // sum 157 — the unique count needle
                               // Groups default to collapsed (ADR-0066); expand so a member connector renders.
        m.select_initial(); // row 0 — the web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let h = 12u16;

        let wide = render_list_buf(&m, 120, h, false);
        let wide_buf = whole_buf(wide.backend().buffer(), 120, h);
        for label in ["Runs", "Errors"] {
            assert!(
                wide_buf.contains(label),
                "the {label} header shows at 120: {wide_buf:?}",
            );
        }
        // Search the group row, not the whole buffer: the header status line carries the
        // version (`afkd 0.1.157`), which can alias a bare count needle like `157`.
        let group_row = |t: &Terminal<ratatui::backend::TestBackend>, w: u16| {
            let buf = t.backend().buffer();
            (0..h)
                .find(|&y| row_text(buf, y, w).contains("web.conf"))
                .map(|y| row_text(buf, y, w))
                .expect("the group header row renders")
        };
        assert!(
            group_row(&wide, 120).contains("157"),
            "the summed runs count shows at 120: {:?}",
            group_row(&wide, 120),
        );

        let narrow = render_list_buf(&m, 80, h, false);
        let narrow_buf = whole_buf(narrow.backend().buffer(), 80, h);
        for label in ["Runs", "Errors"] {
            assert!(
                !narrow_buf.contains(label),
                "the {label} header is dropped at 80: {narrow_buf:?}",
            );
        }
        assert!(
            !group_row(&narrow, 80).contains("157"),
            "the summed count vanishes with its column at 80: {:?}",
            group_row(&narrow, 80),
        );
        // The group row still aligns: the icon, name, and a member connector all render.
        assert!(
            narrow_buf.contains("📜"),
            "the group icon still renders at 80: {narrow_buf:?}",
        );
        assert!(
            narrow_buf.contains("web.conf"),
            "the group name still renders at 80: {narrow_buf:?}",
        );
        assert!(
            narrow_buf.contains("├─ 🔹") || narrow_buf.contains("└─ 🔹"),
            "a member connector still renders at 80: {narrow_buf:?}",
        );
    }

    #[test]
    fn footer_never_swallows_the_list() {
        // AC "guard the pathological case": on a tiny terminal the footer is capped and the
        // table keeps its floor — the list does not vanish.
        use crate::layout::list_view;
        let (w, h) = (20u16, 8u16);
        let m = idle_service_model();
        let view = list_view(&m, m.started, DEFAULT_SPARK_STYLE, 16);
        assert!(
            wrap_footer(&view.footer, w as usize).len()
                > (h - TITLE_ROWS - FOOTER_BODY_FLOOR) as usize,
            "the legend would wrap past the cap here",
        );
        assert_eq!(
            footer_rows(&view.footer, w, h).len(),
            (h - TITLE_ROWS - FOOTER_BODY_FLOOR) as usize,
            "the footer is capped at the body floor",
        );
        let terminal = render_list_buf(&m, w, h, false);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            whole.contains("svc"),
            "the table still shows its service row — the list did not vanish: {whole:?}",
        );
    }

    #[test]
    fn log_footer_wraps_at_eighty_columns() {
        // AC "applies to log": the real (long) log legend wraps to two rows at 80 cols with
        // `[q] quit` still visible, and the stamped body height shrinks by the extra footer
        // row so the drawn body and the viewport agree.
        use ratatui::backend::TestBackend;
        let (w, h) = (80u16, 24u16);
        let footer = crate::logview::footer(true, false);
        let rows = footer_rows(&footer, w, h);
        assert_eq!(rows.len(), 2, "the log legend wraps to two rows at 80 cols");
        assert_eq!(
            log_body_height(h, rows.len() as u16),
            20,
            "a two-row footer shrinks the body by one row",
        );
        let view = LogView {
            title: "afkd › svc · idle · — · 1–2/2".to_string(),
            lines: vec!["alpha".to_string(), "beta".to_string()],
            scrollbar: None,
            footer,
        };
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log(frame, &view, false))
            .unwrap();
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            whole.contains("quit"),
            "the wrapped log footer keeps `[q] quit` visible: {whole:?}",
        );
    }

    #[test]
    fn info_footer_wraps_when_narrow() {
        // AC "applies to info": a width that overflows the info legend wraps it to two rows,
        // both `back` and `quit` staying visible.
        use ratatui::backend::TestBackend;
        let view = InfoView {
            title: "afkd › svc · idle".to_string(),
            rows: vec![("state".to_string(), "idle".to_string())],
            footer: "[i/esc] back  [?] help  [q] quit".to_string(),
        };
        let (w, h) = (16u16, 12u16);
        assert!(
            footer_rows(&view.footer, w, h).len() > 1,
            "the info footer wraps at 16 cols",
        );
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, false))
            .unwrap();
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            whole.contains("back"),
            "the info footer keeps `back`: {whole:?}"
        );
        assert!(
            whole.contains("quit"),
            "the info footer keeps `quit`: {whole:?}"
        );
    }

    #[test]
    fn row_style_dims_unselected_and_bolds_selected() {
        // Unselected → DIM (both color values); selected → BOLD, with a White fg only
        // when color is on. Under NO_COLOR the selection is still bold-vs-dim.
        for color in [false, true] {
            let unsel = row_style(false, color);
            assert!(
                unsel.add_modifier.contains(Modifier::DIM),
                "unselected dims"
            );
            assert!(!unsel.add_modifier.contains(Modifier::BOLD));
            assert_eq!(unsel.fg, None, "unselected adds no fg");

            let sel = row_style(true, color);
            assert!(sel.add_modifier.contains(Modifier::BOLD), "selected bolds");
            assert!(!sel.add_modifier.contains(Modifier::DIM));
        }
        // Color on → the selected row also brightens to White; color off → no fg.
        assert_eq!(row_style(true, true).fg, Some(Color::White));
        assert_eq!(row_style(true, false).fg, None);
    }

    #[test]
    fn row_line_style_tints_signal_states_and_preserves_selection() {
        // The whole-row tint composes over `row_style`: under color a signal state sets the
        // row fg (crashed red, stopped dark-gray), while idle and the live/transitional
        // states stay neutral — the "don't paint everything" assumption.
        assert_eq!(
            row_line_style(Badge::Crashed, false, true).fg,
            Some(Color::Red)
        );
        assert_eq!(
            row_line_style(Badge::Stopped, false, true).fg,
            Some(Color::DarkGray)
        );
        for neutral in [Badge::Starting, Badge::Busy, Badge::Stopping] {
            assert_eq!(
                row_line_style(neutral, false, true).fg,
                None,
                "the live/transitional states carry no whole-row tint"
            );
        }

        // Selection stays distinct under the tint: bold-vs-dim carries it, independent of
        // the state fg. A selected crashed row is BOLD+Red; an unselected one DIM+Red.
        let sel_crashed = row_line_style(Badge::Crashed, true, true);
        assert!(sel_crashed.add_modifier.contains(Modifier::BOLD));
        assert_eq!(sel_crashed.fg, Some(Color::Red));
        let unsel_crashed = row_line_style(Badge::Crashed, false, true);
        assert!(unsel_crashed.add_modifier.contains(Modifier::DIM));
        assert_eq!(unsel_crashed.fg, Some(Color::Red));

        // An idle row is unchanged from today: selected keeps White, unselected adds no fg.
        assert_eq!(
            row_line_style(Badge::Idle, true, true).fg,
            Some(Color::White)
        );
        assert_eq!(row_line_style(Badge::Idle, false, true).fg, None);

        // NO_COLOR equivalence: for every badge and selection, the row line style is exactly
        // `row_style` — the tint is color-only, so the no-color render is unchanged.
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            for selected in [false, true] {
                assert_eq!(
                    row_line_style(badge, selected, false),
                    row_style(selected, false),
                    "NO_COLOR carries no whole-row tint"
                );
            }
        }
    }

    #[test]
    fn reconcile_tag_style_is_dim_baseline_with_optional_hue() {
        // ADR-0028 orphan tag: DIM baseline (no-color quiet annotation), hue layered only
        // under color — the modifier is retained either way.
        let off = tag_style(false, Color::Gray);
        assert!(off.add_modifier.contains(Modifier::DIM));
        assert_eq!(off.fg, None, "no hue without color");
        let on = tag_style(true, Color::Gray);
        assert!(
            on.add_modifier.contains(Modifier::DIM),
            "DIM retained under color"
        );
        assert_eq!(on.fg, Some(Color::Gray));
    }

    #[test]
    fn fails_style_is_neutral_for_zero_and_red_for_failures() {
        // Zero failures: a quiet DIM cell with no hue, in both modes.
        for color in [false, true] {
            let zero = fails_style(0, color);
            assert!(
                zero.add_modifier.contains(Modifier::DIM),
                "a clean service stays dim"
            );
            assert_eq!(zero.fg, None, "no hue when there are no failures");
        }
        // Failures under color: red accent, bold baseline retained.
        let on = fails_style(3, true);
        assert_eq!(on.fg, Some(Color::Red));
        assert!(
            on.add_modifier.contains(Modifier::BOLD),
            "a failing cell bolds under color"
        );
        // Failures under NO_COLOR: hue dropped, bold baseline kept so it stays legible.
        let off = fails_style(3, false);
        assert_eq!(off.fg, None, "no hue without color");
        assert!(
            off.add_modifier.contains(Modifier::BOLD),
            "bold baseline retained under NO_COLOR"
        );
    }

    #[test]
    fn fails_cell_fits_its_column() {
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};

        // A fixed-`Length` `Table` cell is truncated without an ellipsis, so the layout's
        // widest Fails cell — now the bare failure count — must fit FAILS_COL_WIDTH or the
        // count is silently clipped on screen. Drive the model to a multi-digit fail count;
        // a diagnostic also fires to prove it never re-introduces a suffix.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let t = m.started;
        for _ in 0..99 {
            m.apply(
                ServiceEvent::FireStarted {
                    service: "svc".into(),
                },
                t,
            );
            m.apply(
                ServiceEvent::FireFailed {
                    service: "svc".into(),
                    reason: "boom".into(),
                    elapsed: Duration::ZERO,
                },
                t,
            );
            m.apply(
                ServiceEvent::Errored {
                    service: "svc".into(),
                    reason: "afkd: board unreachable".into(),
                },
                t,
            );
        }
        let v = list_view(&m, t, DEFAULT_SPARK_STYLE, 16);
        // The bare seed has no group, so `svc` is a top-level row; find it and read the count.
        let row = v
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Service { .. }))
            .unwrap();
        let fails = &row.fails;
        assert_eq!(fails, "99", "the bare failure count, no `· err` suffix");
        assert!(
            fails.chars().count() as u16 <= FAILS_COL_WIDTH,
            "the Fails cell {fails:?} ({} cols) must fit FAILS_COL_WIDTH ({FAILS_COL_WIDTH}) \
             or ratatui clips the count",
            fails.chars().count(),
        );
        // The `Errors` header must itself fit the column, or the title clips instead.
        assert!(
            Column::Errors.label().chars().count() as u16 <= FAILS_COL_WIDTH,
            "the {:?} header must fit FAILS_COL_WIDTH ({FAILS_COL_WIDTH})",
            Column::Errors.label(),
        );
    }

    #[test]
    fn selection_marker_is_ascii_width_one() {
        // The marker glyph (without its trailing space) is a single ASCII byte and is
        // NOT the busy state glyph `▶` — the marker-side analogue of the glyph pin.
        let glyph = SELECTION_MARKER.trim();
        assert_eq!(glyph.len(), 1, "marker glyph is one byte");
        assert!(glyph.is_ascii(), "marker glyph is ASCII");
        assert_ne!(glyph, "▶", "marker is distinct from the busy state glyph");
    }

    #[test]
    fn sample_bucket_is_anchored_and_monotonic() {
        // AC #6: the sample clock is a pure, anchored function of `now` — no phase drift
        // from change-driven paints in between.
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        assert_eq!(sample_bucket(anchor, anchor, cad), 0, "at the anchor → 0");
        assert_eq!(
            sample_bucket(anchor, anchor + Duration::from_millis(999), cad),
            0,
            "just under one cadence → still 0"
        );
        assert_eq!(
            sample_bucket(anchor, anchor + Duration::from_secs(1), cad),
            1,
            "one cadence → 1"
        );
        assert_eq!(
            sample_bucket(anchor, anchor + Duration::from_secs(5), cad),
            5,
            "five cadences → 5"
        );
        // Purely a function of `now`: querying an intermediate instant never shifts a
        // later bucket (calling it at 2.5 s does not perturb the 5 s answer).
        let _ = sample_bucket(anchor, anchor + Duration::from_millis(2500), cad);
        assert_eq!(
            sample_bucket(anchor, anchor + Duration::from_secs(5), cad),
            5
        );
        // A `now` before the anchor (clock jitter) saturates to bucket 0.
        assert_eq!(
            sample_bucket(anchor + Duration::from_secs(1), anchor, cad),
            0
        );
    }

    #[test]
    fn heartbeat_fires_once_per_wall_second() {
        // AC #1: stepping `now` in 100 ms increments across 3 s, taking a sample (advancing
        // the bucket) on each due tick, fires exactly one heartbeat/paint per wall-second.
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        let mut sampled = 0u64;
        let mut fires = 0;
        for step in 1..=30 {
            let now = anchor + Duration::from_millis(100 * step);
            if bucket_due(anchor, now, sampled, cad) {
                fires += 1;
                sampled = sample_bucket(anchor, now, cad);
            }
        }
        assert_eq!(fires, 3, "one heartbeat/paint per wall-second over 3 s");
    }

    #[test]
    fn heartbeat_and_sample_share_one_bucket() {
        // AC #5: once a bucket fires and `sampled` is advanced, the predicate is false for
        // every `now` within that same bucket and true again only at the next boundary —
        // the loop's read and the draw's gate are one clock, never double-firing in a
        // second.
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        // First bucket (1 s) fires; advance `sampled` as `draw` would.
        let at_one = anchor + Duration::from_secs(1);
        assert!(bucket_due(anchor, at_one, 0, cad));
        let sampled = sample_bucket(anchor, at_one, cad);
        assert_eq!(sampled, 1);
        // Within the same bucket: not due at any sub-cadence instant.
        assert!(!bucket_due(anchor, at_one, sampled, cad));
        assert!(!bucket_due(
            anchor,
            at_one + Duration::from_millis(500),
            sampled,
            cad
        ));
        // Only the next boundary is due again.
        assert!(bucket_due(
            anchor,
            anchor + Duration::from_secs(2),
            sampled,
            cad
        ));
    }

    #[test]
    fn no_color_rule_follows_the_no_color_org_convention() {
        // Unset or empty → color stays on; any non-empty value → color off. Tested as a
        // pure mapping, without touching the process environment.
        assert!(!no_color_disables(None), "unset → color on");
        assert!(!no_color_disables(Some(OsStr::new(""))), "empty → color on");
        assert!(
            no_color_disables(Some(OsStr::new("1"))),
            "non-empty → color off"
        );
        assert!(
            no_color_disables(Some(OsStr::new("anything"))),
            "non-empty → color off"
        );
    }

    /// A deliberately short group name for [`width_model`]: `📦 g` measures four cells, well
    /// under `SERVICE_COL_MIN`, so the group header never dominates the measured width — the
    /// service *cells* set it, keeping the short/medium/long name cases meaningful (ADR-0066).
    const WIDTH_GROUP: &str = "g";

    /// Seed a model from `(name, orphan)` pairs, for the width helper. Every card is stamped
    /// into one short [`WIDTH_GROUP`] so the tree's group header stays out of the way of the
    /// name being measured. The orphan flag is applied via the fold so the cards render
    /// exactly as a live one would (the helper measures the same content [`render_row`] draws).
    fn width_model(cards: &[(&str, bool)]) -> DashboardModel {
        use crate::event::ServiceEvent;
        use crate::model::CardModel;
        let seeded = cards
            .iter()
            .map(|(name, _)| CardModel::seed(*name, "manual", false))
            .collect();
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), seeded);
        for card in &mut m.cards {
            card.group = WIDTH_GROUP.to_string();
        }
        for (name, orphan) in cards {
            if *orphan {
                m.apply(
                    ServiceEvent::Orphaned {
                        service: (*name).into(),
                    },
                    m.started,
                );
            }
        }
        m
    }

    #[test]
    fn service_col_width_tracks_visible_content_within_bounds() {
        // The Service column is a pure function of the VISIBLE cards: it tracks the widest
        // rendered cell, padded, clamped to [SERVICE_COL_MIN, SERVICE_COL_MAX].

        // The default icon 🔹 measures two cells; the rendered service cell is the 3-cell
        // tree indent + the icon + a space + the name, so `service_col_width` reserves all of
        // it (the same measurement `list_view` renders).
        let icon_w = UnicodeWidthStr::width(DEFAULT_ICON) as u16;

        // No cards: the floor holds so the "Service" header never clips.
        assert_eq!(service_col_width(&width_model(&[])), SERVICE_COL_MIN);

        // A very short name still measures indent + icon + space + name: `db` is
        // `3 + 2 + 1 + 2 = 8`, exactly the floor once padded lands on it.
        let short = width_model(&[("db", false)]);
        assert_eq!(
            service_col_width(&short),
            (SERVICE_INDENT_WIDTH + icon_w + 1 + 2 + SERVICE_COL_PAD).max(SERVICE_COL_MIN)
        );

        // A medium name (12 chars) tracks the longest visible service cell: the tree indent +
        // icon + space + the name + PAD.
        let medium = width_model(&[("deploy_stage", false)]);
        assert_eq!(
            service_col_width(&medium),
            SERVICE_INDENT_WIDTH + icon_w + 1 + 12 + SERVICE_COL_PAD
        );

        // A pathological 40-char name clamps to the ceiling, defeating single-name sprawl.
        let long_name = "x".repeat(40);
        let long = width_model(&[(long_name.as_str(), false)]);
        assert_eq!(service_col_width(&long), SERVICE_COL_MAX);

        // A long GROUP header is measured too — with short service cells, the header
        // sets the width. Chevron + space (2) + `📦` (2) + space + a 15-char group = 20
        // cells → 20 + PAD, still under the ceiling, so the header is neither clipped nor
        // clamped here.
        let mut group_dominant = width_model(&[("svc", false)]);
        let long_group = "g".repeat(15);
        for card in &mut group_dominant.cards {
            card.group = long_group.clone();
        }
        assert_eq!(
            service_col_width(&group_dominant),
            2 + UnicodeWidthStr::width("📦") as u16 + 1 + 15 + SERVICE_COL_PAD
        );
    }

    #[test]
    fn service_col_width_includes_the_orphan_sigil_then_drops_it_while_quitting() {
        // The one-cell `!` orphan sigil widens the measured cell by exactly one, so it is
        // never clipped. But while quitting the sigil is suppressed (the drain frame), so
        // the bare name is measured — exactly mirroring `list_view`'s suppression. A name
        // above the floor (`deploy_stage`, 12) is used so both the sigil-bearing width and
        // the quitting bare width clear SERVICE_COL_MIN and stay distinct: the test proves
        // the sigil adds one cell *and* that quitting removes it.
        let icon_w = UnicodeWidthStr::width(DEFAULT_ICON) as u16;
        let mut orphan = width_model(&[("deploy_stage", true)]);
        assert_eq!(
            service_col_width(&orphan),
            SERVICE_INDENT_WIDTH + icon_w + 1 + 12 + 1 + SERVICE_COL_PAD
        );

        // Quitting drops the sigil → indent + icon + space + bare name + PAD, one cell narrower.
        orphan.begin_quitting();
        assert_eq!(
            service_col_width(&orphan),
            SERVICE_INDENT_WIDTH + icon_w + 1 + 12 + SERVICE_COL_PAD
        );
    }

    #[test]
    fn service_col_width_measures_a_pathological_wide_icon() {
        // The one part of the card that can silently break other terminals: a custom icon is
        // arbitrary user text, so the column must MEASURE it, never assume two cells. A
        // 6-cell `🧩🧩🧩` on a short name reserves indent + its real measured width + a space
        // + the name — proving the reservation tracks the icon, not a hardcoded 2.
        let mut m = width_model(&[("svc", false)]);
        let wide = "🧩🧩🧩";
        let wide_w = UnicodeWidthStr::width(wide) as u16;
        assert_eq!(wide_w, 6, "the pathological icon measures six cells");
        for card in &mut m.cards {
            card.icon = wide.to_string();
        }
        assert_eq!(
            service_col_width(&m),
            SERVICE_INDENT_WIDTH + wide_w + 1 + 3 + SERVICE_COL_PAD
        );
    }

    /// Seed a model from `(name, group)` pairs, stamping each card into its named group so
    /// the tree buckets into several groups (unlike [`width_model`], which forces one short
    /// group). For the whole-tree width tests: the measured column must not depend on which
    /// of these groups is collapsed or filtered away.
    fn grouped_model(cards: &[(&str, &str)]) -> DashboardModel {
        use crate::model::CardModel;
        let seeded = cards
            .iter()
            .map(|(name, _)| CardModel::seed(*name, "manual", false))
            .collect();
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), seeded);
        for (card, (_, group)) in m.cards.iter_mut().zip(cards) {
            card.group = (*group).to_string();
        }
        m
    }

    #[test]
    fn service_col_width_ignores_collapse() {
        // The Service column is measured over the WHOLE tree, so folding away the group that
        // holds the longest name must not narrow it — column geometry is a property of the
        // config, not of the current view (ADR-0066: a collapse never leaves the client).
        let mut m = grouped_model(&[
            ("deploy_stage", "aaa.conf"), // the longest name, in the first group (row 0)
            ("watch", "bbb.conf"),
        ]);
        // Groups default collapsed (ADR-0066), so the long-named member is already folded
        // out of the view at seed.
        let collapsed = service_col_width(&m);
        let hidden = !m
            .visible_rows()
            .iter()
            .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "deploy_stage"));
        assert!(hidden, "the long-named member is folded out of the view");
        // Expanding the first group (its header is row 0) reveals the long name but must not
        // change the width — it was measured over the whole tree all along.
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::ToggleCollapse);
        assert!(
            m.visible_rows().iter().any(
                |r| matches!(r, VisibleRow::Service { card, .. } if card.name == "deploy_stage")
            ),
            "expanding reveals the long-named member",
        );
        assert_eq!(
            service_col_width(&m),
            collapsed,
            "expand is a no-op on the width"
        );
        // Collapsing again narrows nothing — the width was never a property of the view.
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(
            service_col_width(&m),
            collapsed,
            "a collapse does not narrow the Service column"
        );
    }

    #[test]
    fn service_col_width_ignores_filter() {
        // Same invariant for the `/` filter: a needle that hides the longest-name card does
        // not narrow the column — the measure reads the full card set, ignoring the needle.
        let mut m = grouped_model(&[("deploy_stage", "aaa.conf"), ("watch", "bbb.conf")]);
        let unfiltered = service_col_width(&m);
        // A needle matching only the other group filters the long-named card out of the view.
        m.apply_intent(UiIntent::FilterBegin);
        for c in "bbb".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        let hidden = !m
            .visible_rows()
            .iter()
            .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "deploy_stage"));
        assert!(hidden, "the long-named card is filtered out of the view");
        assert_eq!(
            service_col_width(&m),
            unfiltered,
            "a filter does not narrow the Service column"
        );
    }

    #[test]
    fn group_header_width_survives_a_filtered_out_group() {
        // Group headers are measured from the full group set: a group whose name and every
        // member fall outside the needle (so its header row is gone entirely) still reserves
        // its header width. Before the fix this was read off the visible rows, so a vanished
        // header stopped paying for the column.
        let long_group = "billing_svc.conf"; // its header dominates the column
        let mut m = grouped_model(&[("x", long_group), ("y", "b.conf")]);
        let unfiltered = service_col_width(&m);
        m.apply_intent(UiIntent::FilterBegin);
        for c in "b.conf".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        let gone = !m
            .visible_rows()
            .iter()
            .any(|r| matches!(r, VisibleRow::Group { name, .. } if *name == long_group));
        assert!(
            gone,
            "the filtered-out group's header is absent from the view"
        );
        assert_eq!(
            service_col_width(&m),
            unfiltered,
            "a filtered-out group still holds its header width"
        );
    }

    #[test]
    fn service_col_width_grows_on_reload() {
        // A reload that adds a longer name IS allowed to move the column — that is a config
        // change, exactly when a table should relayout (ADR-0028 added seam).
        use crate::event::ServiceEvent;
        let mut m = grouped_model(&[("db", "aaa.conf")]);
        let before = service_col_width(&m);
        m.apply(
            ServiceEvent::Added {
                service: "reconciled_job".into(),
                trigger_label: "manual".into(),
                trigger_detail: "manual".into(),
                confined: false,
                group: "aaa.conf".into(),
                icon: DEFAULT_ICON.into(),
            },
            m.started,
        );
        assert!(
            service_col_width(&m) > before,
            "a reload that adds a longer name widens the column"
        );
    }

    #[test]
    fn collapse_does_not_ratchet_the_ring() {
        // The consequence that motivates the card: `service_w` sizes the sparkline history
        // ring, a high-water ratchet that never shrinks. Before the fix, collapsing the
        // longest-name group narrowed `service_w` → widened Activity → deepened the ring, and
        // expanding did not undo it. A stable whole-tree `service_w` keeps the ring put.
        const W: u16 = 200;
        let mut m = grouped_model(&[("deploy_stage", "aaa.conf"), ("watch", "bbb.conf")]);
        // The shell's per-frame update (`draw`): size the ring off the measured column.
        m.set_ring_capacity(ring_capacity_for(W, service_col_width(&m)));
        let expanded_ring = m.ring_capacity;
        // Collapse the longest-name group, then run the same per-frame update again.
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::ToggleCollapse);
        m.set_ring_capacity(ring_capacity_for(W, service_col_width(&m)));
        assert_eq!(
            m.ring_capacity, expanded_ring,
            "a collapse/expand cycle does not ratchet the ring depth"
        );
    }

    #[test]
    fn activity_width_stable_across_collapse() {
        // The rendered Activity column is identical whether a group is expanded or collapsed:
        // with `service_w` fixed, no column right of Service slides. Measured from the header
        // offsets on a real `TestBackend`, as `resolved_activity_width_matches_the_table_layout`
        // does, not by counting glyphs.
        let (w, h) = (120u16, 12u16);
        let mut m = grouped_model(&[("deploy_stage", "aaa.conf"), ("watch", "bbb.conf")]);
        let activity = |m: &DashboardModel| {
            let terminal = render_list_buf(m, w, h, false);
            let buf = terminal.backend().buffer();
            let start = header_x(buf, w, h, "Activity").expect("Activity header");
            let end = header_x(buf, w, h, "Elapsed").expect("Elapsed header");
            end - start - COLUMN_SPACING as usize
        };
        let expanded = activity(&m);
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(
            activity(&m),
            expanded,
            "the Activity column width is identical expanded vs collapsed"
        );
    }

    #[test]
    fn a_wide_icon_row_does_not_shift_the_other_columns() {
        // AC: `"!"` and a multi-char icon render without shifting any other column. Within one
        // table the Service column is a single shared width (the widest measured cell), so a
        // plain-icon row (`"!"`, 1 cell) and a wide-icon row (`🧩🧩🧩`, 6 cells) both land
        // their Trigger cell — and thus every column after it — at the SAME x. The wide icon
        // widens the column for the whole table rather than overrunning its own row.
        let (w, h) = (120u16, 8u16);
        let mut m = width_model(&[("plainsvc", false), ("widesvc", false)]);
        m.cards[0].icon = "!".to_string();
        m.cards[1].icon = "🧩🧩🧩".to_string();
        // Groups default collapsed (ADR-0066); expand so both member rows render.
        m.select_initial(); // row 0 — the group header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let terminal = render_list_buf(&m, w, h, false);
        let buf = terminal.backend().buffer();
        // The x where the `manual` Trigger cell begins on every service row.
        let trigger_xs: Vec<u16> = (0..h)
            .filter_map(|y| {
                (0..w).find(|&x| {
                    let read: String = (x..w).map(|c| glyph(buf, c, y)).collect();
                    read.starts_with("manual")
                })
            })
            .collect();
        assert_eq!(
            trigger_xs.len(),
            2,
            "both service rows render a Trigger cell"
        );
        assert_eq!(
            trigger_xs[0], trigger_xs[1],
            "the Trigger column aligns across the plain- and wide-icon rows",
        );
    }

    #[test]
    fn activity_col_width_is_the_remainder() {
        // Pure arithmetic: the Activity column is the terminal width minus the selection
        // marker, the inter-column spacing, the fixed columns, and the content-sized Service
        // column (no outer frame — the table is edge-to-edge). A wider terminal yields a
        // wider Activity sink, and a tiny terminal saturates to 0 (no underflow).
        let service_w = SERVICE_COL_MIN;
        let fixed = STATE_COL_WIDTH
            + TRIGGER_COL_WIDTH
            + RUNS_COL_WIDTH
            + FAILS_COL_WIDTH
            + ELAPSED_COL_WIDTH;
        let reserved =
            SELECTION_MARKER_WIDTH + COLUMN_SPACING * (column_count(120) - 1) + fixed + service_w;
        assert_eq!(
            activity_col_width(120, service_w),
            (120 - reserved) as usize,
            "Activity is exactly the remainder"
        );
        assert!(
            activity_col_width(160, service_w) > activity_col_width(120, service_w),
            "a wider terminal yields a wider Activity sink"
        );
        assert_eq!(
            activity_col_width(10, service_w),
            0,
            "a tiny terminal saturates to 0"
        );
    }

    #[test]
    fn wide_terminal_keeps_every_column() {
        // Above the boundary nothing moves. The `Activity` budget is checked against the
        // seven-column formula spelled out longhand — the literal the folded
        // `visible_columns` arithmetic replaced — so the two can be compared, not assumed
        // equal. The 100/140/300-column render tests are the regression net for the bytes.
        assert!(
            visible_columns(NARROW_MAX_WIDTH + 1).eq(COLUMN_ORDER),
            "one cell above the boundary every column is visible"
        );
        assert_eq!(column_count(NARROW_MAX_WIDTH + 1), 7);

        let fixed = STATE_COL_WIDTH
            + TRIGGER_COL_WIDTH
            + RUNS_COL_WIDTH
            + FAILS_COL_WIDTH
            + ELAPSED_COL_WIDTH;
        for term_w in [87u16, 100, 140, 300] {
            for service_w in [SERVICE_COL_MIN, 16, SERVICE_COL_MAX] {
                let reserved = SELECTION_MARKER_WIDTH + COLUMN_SPACING * 6 + fixed + service_w;
                assert_eq!(
                    activity_col_width(term_w, service_w),
                    term_w.saturating_sub(reserved) as usize,
                    "the wide budget at {term_w}×{service_w} is today's seven-column formula"
                );
            }
        }
    }

    #[test]
    fn narrow_activity_clears_its_floor_at_every_service_width() {
        // The assertion that would have caught the starvation bug: at the boundary the
        // narrow layout leaves the flex sink above its floor for *every* name length — the
        // worst case (`SERVICE_COL_MAX`) still resolves 21 cells.
        for service_w in SERVICE_COL_MIN..=SERVICE_COL_MAX {
            let cells = activity_col_width(NARROW_MAX_WIDTH, service_w);
            assert!(
                cells >= ACTIVITY_COL_MIN as usize,
                "at {NARROW_MAX_WIDTH} cols a {service_w}-wide Service column leaves \
                 Activity {cells} cells, below ACTIVITY_COL_MIN ({ACTIVITY_COL_MIN})"
            );
        }
        assert_eq!(activity_col_width(NARROW_MAX_WIDTH, SERVICE_COL_MAX), 21);

        // And the counter-assertion that pins *why* the threshold is 86 rather than, say,
        // 74: one cell wider the seven-column layout (47 fixed cells) genuinely starves
        // inside the ~75–91 band (4 cells, squeezed by ratatui) — 86 still sits inside it.
        // Widening the band is a second breakpoint — deliberately out of scope; this locks
        // the boundary as a choice, not a guess.
        assert!(
            activity_col_width(NARROW_MAX_WIDTH + 1, SERVICE_COL_MAX) < ACTIVITY_COL_MIN as usize,
            "86 is inside the starvation band on purpose"
        );
    }

    #[test]
    fn ring_capacity_for_floors_at_the_minimum() {
        // A narrow terminal (zero Activity cells) keeps the floor window — never less.
        let service_w = SERVICE_COL_MIN;
        assert_eq!(activity_col_width(10, service_w), 0, "no Activity cells");
        assert_eq!(ring_capacity_for(10, service_w), RING_CAPACITY_FLOOR);
    }

    #[test]
    fn ring_capacity_for_fills_a_wide_column() {
        // On a wide terminal the ring is deep enough that a full ring can supply the
        // `width × samples_per_cell` a full Braille column consumes.
        let service_w = SERVICE_COL_MIN;
        let cells = activity_col_width(300, service_w);
        assert!(cells > 0, "the wide terminal has Activity cells");
        assert!(
            ring_capacity_for(300, service_w) >= SAMPLES_PER_CELL_MAX * cells,
            "a full ring fills the whole Braille column"
        );
    }

    #[test]
    fn ring_capacity_for_grows_with_width() {
        // Past the floor, a wider terminal yields a ring no shallower than a narrower one
        // (resize-wider deepens the window; it is monotonic non-decreasing in width).
        let service_w = SERVICE_COL_MIN;
        let mut last = ring_capacity_for(40, service_w);
        for w in (60..=400).step_by(40) {
            let cap = ring_capacity_for(w, service_w);
            assert!(cap >= last, "capacity is non-decreasing in width at {w}");
            last = cap;
        }
        // And a genuinely wide terminal clears the floor (the window really does deepen).
        assert!(ring_capacity_for(400, service_w) > RING_CAPACITY_FLOOR);
    }

    #[test]
    fn cadence_matches_busy_ceiling() {
        // The drift guard (ADR-0036): `BUSY_CEILING_MS` (in the pure sparkline layer) and
        // `SAMPLE_CADENCE` (here in the shell) must agree, so one per-sample interval of
        // sustained busy work reads as fully busy. They live in different layers, so this
        // pins them together.
        assert_eq!(
            SAMPLE_CADENCE.as_millis() as u32,
            crate::sparkline::BUSY_CEILING_MS,
        );
    }

    #[test]
    fn bucket_boundary_is_the_inverse_of_sample_bucket() {
        // AC #1: the instant the gate hands the model is the canonical grid instant for a
        // bucket — the inverse of `sample_bucket` — and is never later than a `now` inside
        // that bucket (so the model's `saturating_duration_since` stays non-negative).
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        for bucket in [0u64, 1, 5] {
            assert_eq!(
                sample_bucket(anchor, bucket_boundary(anchor, bucket, cad), cad),
                bucket,
                "bucket_boundary is the inverse of sample_bucket at {bucket}"
            );
        }
        // Bucket 0's boundary is the anchor itself.
        assert_eq!(bucket_boundary(anchor, 0, cad), anchor);
        // For any jittered `now` inside a fired bucket, the boundary is ≤ now.
        for jitter_ms in [0u64, 137, 500, 999] {
            let now = anchor + Duration::from_millis(3000 + jitter_ms);
            let bucket = sample_bucket(anchor, now, cad);
            assert!(
                bucket_boundary(anchor, bucket, cad) <= now,
                "boundary is ≤ now for jitter {jitter_ms} ms"
            );
        }
    }

    #[test]
    fn continuous_busy_pushes_flat_ceiling_despite_jitter() {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};

        // AC #3 (regression lock): a service busy across every cadence interval must push
        // `delta == SAMPLE_CADENCE` on *every* sample and render a flat top row (`▇`), even
        // though the drive loop wakes at jittered off-grid instants. This mirrors the exact
        // gate→boundary→sample sequence `Shell::draw` runs (draw itself needs a live
        // Terminal, so it can't be unit-tested directly — the same approach as the
        // `heartbeat_*` tests).
        let cad = SAMPLE_CADENCE;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let anchor = m.started;
        // A fire held open across every interval, so each interval accrues a full cadence.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            anchor,
        );

        // Off-grid draw jitter per bucket (ms into the bucket): chosen so the *raw* `now`
        // deltas (`1000 + jitter_k − jitter_{k-1}`) dip below a Block band on several
        // intervals — the fix must erase those dips, so a grid-exact test can't pass
        // vacuously (the single most important design point of this test).
        let jitter_ms = [120u64, 20, 130, 30, 150, 10, 160, 40];

        // Drive the gate exactly as `draw` does, but sampling at the quantized boundary.
        let mut sampled_bucket = 0u64;
        for (k, &j) in jitter_ms.iter().enumerate() {
            let bucket = k as u64 + 1;
            let now = anchor + Duration::from_millis(bucket * 1000 + j);
            assert!(
                bucket_due(anchor, now, sampled_bucket, cad),
                "the gate is due for bucket {bucket}"
            );
            let due = sample_bucket(anchor, now, cad);
            m.sample_activity(bucket_boundary(anchor, due, cad));
            sampled_bucket = due;
        }

        let vals: Vec<u32> = m
            .cards
            .iter()
            .find(|c| c.name == "svc")
            .unwrap()
            .ring
            .iter()
            .copied()
            .collect();
        assert_eq!(vals.len(), jitter_ms.len(), "one sample per busy interval");
        assert!(
            vals.iter().all(|&v| v == 1000),
            "every busy interval measures exactly one cadence: {vals:?}"
        );

        // The Block sparkline is a flat top row — every cell is the top ramp glyph, no dip.
        let width = vals.len();
        let bar: Vec<char> = crate::sparkline::sparkline(&vals, SparkStyle::Block, width, true)
            .chars()
            .collect();
        assert!(
            bar.iter().all(|&c| c == '▇'),
            "continuous busy reads a flat top row: {bar:?}"
        );

        // Guard against a vacuous pass: the raw draw instants (the pre-fix behaviour) would
        // have pushed sub-cadence deltas that dip a band, so the injected jitter genuinely
        // distinguishes the fixed path from the buggy one.
        let mut raw_vals = Vec::with_capacity(jitter_ms.len());
        let mut prev = 0u64;
        for (k, &j) in jitter_ms.iter().enumerate() {
            let elapsed = (k as u64 + 1) * 1000 + j;
            raw_vals.push((elapsed - prev) as u32);
            prev = elapsed;
        }
        let raw_bar: Vec<char> =
            crate::sparkline::sparkline(&raw_vals, SparkStyle::Block, width, true)
                .chars()
                .collect();
        assert!(
            raw_bar.iter().any(|&c| c != '▇'),
            "the raw jittered instants would have dipped a band: {raw_bar:?}"
        );
    }

    #[test]
    fn multi_bucket_skip_pushes_one_sample_covering_the_gap() {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};

        // AC #4: when the loop stalls across several buckets, the single sample still covers
        // the whole elapsed gap (no lost/duplicated buckets), and `sampled_bucket` advances
        // to the current bucket so the next gate check stays correct.
        let cad = SAMPLE_CADENCE;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let anchor = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            anchor,
        );

        let ring_len =
            |m: &DashboardModel| m.cards.iter().find(|c| c.name == "svc").unwrap().ring.len();
        let last_delta = |m: &DashboardModel| {
            m.cards
                .iter()
                .find(|c| c.name == "svc")
                .unwrap()
                .ring
                .iter()
                .last()
                .copied()
        };

        // Establish a baseline sample at bucket 1 (busy_sampled = 1000 ms).
        let mut sampled_bucket = 0u64;
        let now1 = anchor + Duration::from_millis(1000);
        assert!(bucket_due(anchor, now1, sampled_bucket, cad));
        let b1 = sample_bucket(anchor, now1, cad);
        m.sample_activity(bucket_boundary(anchor, b1, cad));
        sampled_bucket = b1;
        assert_eq!(sampled_bucket, 1);
        let before = ring_len(&m);

        // The loop then stalls: the next draw lands deep inside bucket 4 (4300 ms).
        let now2 = anchor + Duration::from_millis(4300);
        assert!(bucket_due(anchor, now2, sampled_bucket, cad));
        let b2 = sample_bucket(anchor, now2, cad);
        assert_eq!(b2, 4, "the newest due bucket is 4");
        m.sample_activity(bucket_boundary(anchor, b2, cad));
        sampled_bucket = b2;

        // Exactly ONE push covered the stall, and its delta is the full gap from the
        // bucket-1 baseline to the bucket-4 boundary: (4 − 1) cadences = 3000 ms.
        assert_eq!(
            ring_len(&m),
            before + 1,
            "the multi-bucket stall pushed one sample"
        );
        assert_eq!(
            last_delta(&m),
            Some(3000),
            "delta covers the whole 3-cadence gap"
        );
        // `sampled_bucket` advanced to the current bucket, so the next gate is correct.
        assert_eq!(sampled_bucket, 4);
        assert!(!bucket_due(anchor, now2, sampled_bucket, cad));
    }

    #[test]
    fn activity_column_fills_available_width() {
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        use std::time::Duration;

        // Count the Braille (Activity) glyphs in the body row carrying `service`. Every
        // emitted Braille cell — full or blank — is in U+2800..=U+28FF, so the count is the
        // rendered Activity-cell width, which calibrates `activity_col_width` against
        // ratatui's real flex resolution (the marker/spacing/border terms).
        fn activity_cells(buf: &ratatui::buffer::Buffer, w: u16, h: u16, service: &str) -> usize {
            (0..h)
                .find_map(|y| {
                    let cells: Vec<&str> = (0..w)
                        .map(|x| buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(""))
                        .collect();
                    if cells.concat().contains(service) {
                        Some(
                            cells
                                .iter()
                                .filter(|s| {
                                    s.chars()
                                        .next()
                                        .is_some_and(|c| (0x2800..=0x28FF).contains(&(c as u32)))
                                })
                                .count(),
                        )
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
        }

        // A busy card with a full sample ring (every sample at the busy ceiling → every
        // Braille cell full), so the chart fills whatever width the column resolves to.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let start = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            start,
        );
        for i in 1..=300 {
            m.sample_activity(start + Duration::from_secs(i));
        }
        let now = start + Duration::from_secs(300);

        let render_at = |w: u16| {
            let service_w = service_col_width(&m);
            let activity_w = activity_col_width(w, service_w);
            // Pinned to Braille: this counts the Braille lane's cells, not the
            // (now Block) default.
            let view = list_view(&m, now, SparkStyle::Braille, activity_w);
            let mut state = TableState::default();
            let mut terminal = Terminal::new(TestBackend::new(w, 24)).unwrap();
            terminal
                .draw(|frame| {
                    render_list(
                        frame,
                        &view,
                        w,
                        service_w,
                        &mut state,
                        RunState::Running,
                        false,
                    )
                })
                .unwrap();
            terminal
        };

        // At two wide widths (both clearing the budget), the rendered Activity cell width
        // equals `activity_col_width` exactly — the hand-computed remainder matches ratatui.
        let service_w = service_col_width(&m);
        for w in [100u16, 140] {
            let terminal = render_at(w);
            let expected = activity_col_width(w, service_w);
            let got = activity_cells(terminal.backend().buffer(), w, 24, "svc");
            assert_eq!(
                got, expected,
                "rendered Activity width matches the budget at {w}"
            );
        }

        // A wider terminal yields a strictly wider Activity chart (the flex sink grows).
        let narrow = activity_cells(render_at(100).backend().buffer(), 100, 24, "svc");
        let wide = activity_cells(render_at(140).backend().buffer(), 140, 24, "svc");
        assert!(
            wide > narrow,
            "wider terminal ⇒ wider Activity chart ({wide} > {narrow})"
        );
    }

    /// The Braille (Activity-lane) glyphs in the body row carrying `service`, left → right.
    /// Every Activity cell — full, baseline-pad, or blank — is in U+2800..=U+28FF, and no
    /// other column emits Braille, so this isolates the lane.
    fn activity_glyphs(buf: &ratatui::buffer::Buffer, w: u16, h: u16, service: &str) -> Vec<char> {
        (0..h)
            .find_map(|y| {
                let cells: Vec<&str> = (0..w)
                    .map(|x| buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(""))
                    .collect();
                if cells.concat().contains(service) {
                    Some(
                        cells
                            .iter()
                            .filter_map(|s| s.chars().next())
                            .filter(|c| (0x2800..=0x28FF).contains(&(*c as u32)))
                            .collect(),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_wide_full_ring_leaves_no_baseline_pad_after_grow() {
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        use std::time::Duration;

        // A busy card whose ring is grown to a WIDE Activity column and then filled with
        // ceiling samples. The renderer left-pads an alive SHORT lane, so the region the
        // deepened ring must reach is the older-LEFT end: at the old 256 cap a WIDE column
        // could be supplied with at most 128 real cells (right-aligned), leaving the left
        // `cells - 128` as baseline pad. Only the deepened ring flips those left cells to real
        // data — the assertion that discriminates the fix.
        const WIDE: u16 = 300;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let start = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            start,
        );
        let service_w = service_col_width(&m);
        let cap = ring_capacity_for(WIDE, service_w);
        m.set_ring_capacity(cap);
        // Fill the deepened ring with ceiling (1000 ms/sample) busy magnitudes.
        for i in 1..=cap {
            m.sample_activity(start + Duration::from_secs(i as u64));
        }
        let now = start + Duration::from_secs(cap as u64);

        let activity_w = activity_col_width(WIDE, service_w);
        // Pinned to Braille: the baseline-pad/full-cell lane behavior asserted below is
        // a Braille-style property (the default is now Block).
        let view = list_view(&m, now, SparkStyle::Braille, activity_w);
        let mut state = TableState::default();
        let mut terminal = Terminal::new(TestBackend::new(WIDE, 24)).unwrap();
        terminal
            .draw(|frame| {
                render_list(
                    frame,
                    &view,
                    WIDE,
                    service_w,
                    &mut state,
                    RunState::Running,
                    false,
                )
            })
            .unwrap();

        let lane = activity_glyphs(terminal.backend().buffer(), WIDE, 24, "svc");
        assert_eq!(lane.len(), activity_w, "the lane spans the whole column");
        assert!(
            !lane.contains(&'\u{28C0}'),
            "no baseline-pad cells remain — real history reaches the whole column: {lane:?}"
        );
        assert_eq!(
            lane.first(),
            Some(&'\u{28FF}'),
            "the older-LEFT cell now carries real busy data, not pad"
        );
    }

    #[test]
    fn grown_underfilled_alive_lane_is_continuous() {
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        use std::time::Duration;

        // Immediately after a grow, with the ring still under-filled relative to the now-wider
        // column, an alive IDLE lane renders a continuous baseline-padded full-width line: the
        // existing left-pad fills the refill window — every cell is Braille, the
        // leading cells are the baseline pad `U+28C0`, none blank, the baseline unbroken.
        const WIDE: u16 = 300;
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let start = m.started;
        // A handful of idle (0 ms) samples — far fewer than the deepened ring can hold.
        for i in 1..=3 {
            m.sample_activity(start + Duration::from_secs(i));
        }
        let service_w = service_col_width(&m);
        m.set_ring_capacity(ring_capacity_for(WIDE, service_w));
        let now = start + Duration::from_secs(3);

        let activity_w = activity_col_width(WIDE, service_w);
        // Pinned to Braille: the continuous baseline-pad lane asserted below is a
        // Braille-style property (the default is now Block).
        let view = list_view(&m, now, SparkStyle::Braille, activity_w);
        let mut state = TableState::default();
        let mut terminal = Terminal::new(TestBackend::new(WIDE, 24)).unwrap();
        terminal
            .draw(|frame| {
                render_list(
                    frame,
                    &view,
                    WIDE,
                    service_w,
                    &mut state,
                    RunState::Running,
                    false,
                )
            })
            .unwrap();

        let lane = activity_glyphs(terminal.backend().buffer(), WIDE, 24, "svc");
        assert_eq!(lane.len(), activity_w, "the lane fills the whole column");
        assert!(
            lane.iter().all(|&c| c == '\u{28C0}'),
            "an under-filled alive idle lane is an unbroken baseline-pad line: {lane:?}"
        );
    }

    /// Read buffer row `y` (0..w) into a String; the header row is ASCII, so a char
    /// offset into it equals its terminal column.
    fn row_text(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> String {
        (0..w)
            .map(|x| buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(""))
            .collect()
    }

    /// The x-column where a given header label begins (its column is its byte offset for
    /// ASCII), searching every row for the row that carries the column headers. The
    /// header-row predicate holds in both column modes: `Service` and `Trigger` are visible
    /// at every width.
    fn header_x(buf: &ratatui::buffer::Buffer, w: u16, h: u16, label: &str) -> Option<usize> {
        (0..h)
            .map(|y| row_text(buf, y, w))
            .find(|line| line.contains("Service") && line.contains("Trigger"))
            .and_then(|line| line.find(label))
    }

    #[test]
    fn service_column_does_not_stretch_with_terminal_width() {
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;

        let m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("svc", "manual", false),
                CardModel::seed("db", "manual", false),
            ],
        );
        let now = m.started;

        let render_at = |w: u16| {
            let service_w = service_col_width(&m);
            let activity_w = activity_col_width(w, service_w);
            let view = list_view(&m, now, DEFAULT_SPARK_STYLE, activity_w);
            let mut state = TableState::default();
            let mut terminal = Terminal::new(TestBackend::new(w, 24)).unwrap();
            terminal
                .draw(|frame| {
                    render_list(
                        frame,
                        &view,
                        w,
                        service_w,
                        &mut state,
                        RunState::Running,
                        false,
                    )
                })
                .unwrap();
            terminal
        };

        // Invariance is asserted between two widths that both clear the table's ~84-cell
        // minimum budget (every fixed column at natural width + the 12-cell Activity floor).
        // The Trigger header sits at a terminal-width-independent offset once Service is a
        // fixed Length, so an equal offset at 100 and 160 proves Service did NOT absorb the
        // extra ~60 cells of slack — it went to the Activity flex sink instead. (At 80, below
        // the budget, ratatui squeezes columns to fit; that case is checked separately for
        // name/header presence, not offset, since the squeeze is width-dependent by nature.)
        let wide_a = render_at(100);
        let wide_b = render_at(160);
        let xa = header_x(wide_a.backend().buffer(), 100, 24, "Trigger");
        let xb = header_x(wide_b.backend().buffer(), 160, 24, "Trigger");
        assert!(xa.is_some(), "Trigger header is present");
        assert_eq!(
            xa, xb,
            "the Service column must not stretch with terminal width"
        );

        // At 80 cols (the classic narrow terminal) the short names and the Service header
        // still render — criteria 2 and 4: names fit and the table stays readable, no worse
        // than the baseline.
        let narrow = render_at(80);
        let buf = narrow.backend().buffer();
        let whole: String = (0..24).map(|y| row_text(buf, y, 80)).collect();
        assert!(
            whole.contains("Service"),
            "the Service header renders at 80 cols"
        );
        assert!(
            whole.contains("svc"),
            "the full service name renders at 80 cols"
        );
        assert!(
            whole.contains("db"),
            "the second service name renders at 80 cols"
        );
    }

    /// The rendered header row of the list at `w` columns.
    fn header_row(m: &crate::model::DashboardModel, w: u16) -> String {
        let terminal = render_list_buf(m, w, 24, false);
        let buf = terminal.backend().buffer();
        (0..24)
            .map(|y| row_text(buf, y, w))
            .find(|line| line.contains("Service") && line.contains("Trigger"))
            .expect("the header row renders")
    }

    #[test]
    fn narrow_terminal_hides_runs_and_errors() {
        // The off-by-one is the feature, so both sides are pinned. First the pure set, where
        // the inclusive boundary lives: 86 hides, 87 shows.
        assert!(
            visible_columns(NARROW_MAX_WIDTH).eq([
                Column::Service,
                Column::State,
                Column::Trigger,
                Column::Activity,
                Column::Elapsed,
            ]),
            "at the boundary the list is `Service State Trigger Activity Elapsed`"
        );
        assert!(visible_columns(NARROW_MAX_WIDTH + 1).eq(COLUMN_ORDER));
        assert_eq!(column_count(NARROW_MAX_WIDTH), 5);
        assert_eq!(column_count(NARROW_MAX_WIDTH + 1), 7);

        // Then the header the table actually draws. The service is `svc`, so no body text
        // can spell `Runs` or `Errors` and pass the check by accident.
        let m = one_service_model();
        let narrow = header_row(&m, NARROW_MAX_WIDTH);
        for label in ["Service", "State", "Trigger", "Activity", "Elapsed"] {
            assert!(
                narrow.contains(label),
                "{label:?} renders at 86: {narrow:?}"
            );
        }
        assert!(!narrow.contains("Runs"), "Runs is hidden at 86: {narrow:?}");
        assert!(
            !narrow.contains("Errors"),
            "Errors is hidden at 86: {narrow:?}"
        );

        let wide = header_row(&m, NARROW_MAX_WIDTH + 1);
        for label in COLUMN_ORDER.map(Column::label) {
            assert!(wide.contains(label), "{label:?} renders at 87: {wide:?}");
        }

        // The sparkline ring is sized off `activity_col_width`, so the mode flip could in
        // principle resize it. Confirmed, not assumed: both sides resolve well under the
        // floor's 128-cell break-even (33 and 20 cells), so capacity is unchanged and
        // `ring_capacity_for_grows_with_width`'s monotonicity survives the boundary.
        assert_eq!(
            ring_capacity_for(NARROW_MAX_WIDTH, SERVICE_COL_MIN),
            ring_capacity_for(NARROW_MAX_WIDTH + 1, SERVICE_COL_MIN),
            "the mode flip does not resize the sparkline ring"
        );
    }

    #[test]
    fn resolved_activity_width_matches_the_table_layout() {
        // The drift guard, in *both* modes: the width `activity_col_width` budgets (and the
        // sparkline is rendered against) must equal the width the table lays out. Measured
        // from the header offsets — `Elapsed`'s x minus `Activity`'s, less the gap — not by
        // counting sparkline glyphs: the lane is *built from* the budget, so a glyph count
        // would happily agree with a wrong one. Updating only the `widths` array (or only
        // the arithmetic) fails this symmetrically.
        let m = one_service_model();
        let service_w = service_col_width(&m);
        for w in [NARROW_MAX_WIDTH, NARROW_MAX_WIDTH + 1] {
            let terminal = render_list_buf(&m, w, 24, false);
            let buf = terminal.backend().buffer();
            let start = header_x(buf, w, 24, "Activity").expect("Activity header");
            let end = header_x(buf, w, 24, "Elapsed").expect("Elapsed header");
            let laid_out = end - start - COLUMN_SPACING as usize;
            assert_eq!(
                laid_out,
                activity_col_width(w, service_w),
                "at {w} cols the table lays out {laid_out} Activity cells"
            );
        }
    }

    #[test]
    fn narrow_render_truncates_no_cell() {
        use crate::model::{CardModel, DashboardModel};

        // A `Constraint::Length` cell clips with **no** ellipsis, so a too-narrow column
        // fails silently. At the boundary, with the longest Service column afkd allows, the
        // name and every visible header must render in full.
        const LONG: &str = "a_very_long_service_name"; // exactly SERVICE_COL_MAX cells
        assert_eq!(LONG.chars().count() as u16, SERVICE_COL_MAX);
        let m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(LONG, "manual", false)],
        );
        assert_eq!(service_col_width(&m), SERVICE_COL_MAX);
        assert_eq!(activity_col_width(NARROW_MAX_WIDTH, SERVICE_COL_MAX), 21);

        let terminal = render_list_buf(&m, NARROW_MAX_WIDTH, 24, false);
        let buf = terminal.backend().buffer();
        let whole: String = (0..24)
            .map(|y| row_text(buf, y, NARROW_MAX_WIDTH))
            .collect();
        assert!(whole.contains(LONG), "the full service name is not clipped");
        for label in visible_columns(NARROW_MAX_WIDTH).map(Column::label) {
            assert!(whole.contains(label), "the {label:?} header is not clipped");
        }
    }

    #[test]
    fn info_view_keeps_runs_and_failures_when_narrow() {
        use crate::infoview::info_view;
        use crate::model::UiIntent;
        use ratatui::backend::TestBackend;

        // The list-side hiding must not leak into the detail page — that non-lossiness is
        // what licenses dropping the two columns. `info_view` takes no width at all, so one
        // narrow render is proof for every terminal width.
        let mut m = one_service_model();
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(NARROW_MAX_WIDTH, 24)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, false))
            .unwrap();
        let buf = terminal.backend().buffer();
        let whole: String = (0..24)
            .map(|y| row_text(buf, y, NARROW_MAX_WIDTH))
            .collect();
        assert!(whole.contains("Runs"), "Runs stays on the info view at 86");
        assert!(
            whole.contains("Failures"),
            "Failures stays on the info view at 86"
        );
    }

    #[test]
    fn whole_row_is_tinted_by_state_not_just_the_state_cell() {
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;

        // Locate the cell where `service`'s name begins (a NON-state cell — the `state`
        // badge column sits to its right), so reading its fg proves the row tint reaches
        // cells beyond `state`. The name is ASCII, so its byte offset equals its column.
        fn name_cell(buf: &ratatui::buffer::Buffer, w: u16, h: u16, service: &str) -> (u16, u16) {
            (0..h)
                .find_map(|y| {
                    let line: String = (0..w)
                        .map(|x| buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(""))
                        .collect();
                    line.find(service).map(|x| (x as u16, y))
                })
                .expect("the service name renders somewhere in the table")
        }

        // Two services: `crashy` (seeded first → the selected row 0) driven to `crashed`,
        // and `calm` left idle. Distinct names so neither collides with the `crashed` label.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("crashy", "manual", false),
                CardModel::seed("calm", "manual", false),
            ],
        );
        m.apply(
            ServiceEvent::Crashed {
                service: "crashy".into(),
                reason: "init failed: boom".into(),
            },
            m.started,
        );
        let now = m.started;

        let render_at = |color: bool| {
            let service_w = service_col_width(&m);
            let activity_w = activity_col_width(100, service_w);
            let view = list_view(&m, now, DEFAULT_SPARK_STYLE, activity_w);
            let mut state = TableState::default();
            let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
            terminal
                .draw(|frame| {
                    render_list(
                        frame,
                        &view,
                        100,
                        service_w,
                        &mut state,
                        RunState::Running,
                        color,
                    )
                })
                .unwrap();
            terminal
        };

        // Under color: the crashed row's NON-state name cell is red — the tint reaches the
        // whole line, not just the `state` cell — while the idle row stays neutral (the
        // table is not painted everywhere).
        let colored = render_at(true);
        let buf = colored.backend().buffer();
        let (cx, cy) = name_cell(buf, 100, 24, "crashy");
        assert_eq!(
            buf.cell((cx, cy)).unwrap().fg,
            Color::Red,
            "the crashed row's name cell carries the state tint"
        );
        let (kx, ky) = name_cell(buf, 100, 24, "calm");
        assert_eq!(
            buf.cell((kx, ky)).unwrap().fg,
            Color::Reset,
            "the idle row's name cell stays neutral"
        );

        // Under NO_COLOR: the crashed row's name cell carries no row hue (the tint is a
        // color-only feature; the state signal stays in the badge cell's bold/dim + glyph).
        let plain = render_at(false);
        let buf = plain.backend().buffer();
        let (cx, cy) = name_cell(buf, 100, 24, "crashy");
        assert_eq!(
            buf.cell((cx, cy)).unwrap().fg,
            Color::Reset,
            "NO_COLOR carries no whole-row tint"
        );
    }

    // ---- the outer frame is gone (no `Borders::ALL` around the whole UI) -----

    /// The box-drawing glyphs an outer `Borders::ALL` frame would draw.
    fn is_box_glyph(s: &str) -> bool {
        matches!(s, "┌" | "┐" | "└" | "┘" | "─" | "│")
    }

    /// The symbol at `(x, y)` in a render buffer (empty string off the grid).
    fn glyph(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> String {
        buf.cell((x, y))
            .map(|c| c.symbol().to_string())
            .unwrap_or_default()
    }

    /// The foreground colour at `(x, y)` in a render buffer (`None` off the grid).
    fn cell_fg(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> Option<Color> {
        buf.cell((x, y)).map(|c| c.fg)
    }

    /// Whether any cell on the four terminal edges (row 0, last row, col 0, last col)
    /// holds a box-drawing glyph — i.e. an outer frame survives.
    fn edges_have_box_glyph(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> bool {
        (0..w).any(|x| is_box_glyph(&glyph(buf, x, 0)) || is_box_glyph(&glyph(buf, x, h - 1)))
            || (0..h)
                .any(|y| is_box_glyph(&glyph(buf, 0, y)) || is_box_glyph(&glyph(buf, w - 1, y)))
    }

    /// A one-service list model for the render tests (selection on row 0).
    fn one_service_model() -> crate::model::DashboardModel {
        use crate::model::{CardModel, DashboardModel};
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        )
    }

    /// A three-service list model for the first-open filter render tests.
    fn multi_service_model() -> crate::model::DashboardModel {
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

    /// Render the list view of `m` to a `TestBackend` of `w`×`h`, with a fresh
    /// [`TableState`] (the common case).
    fn render_list_buf(
        m: &crate::model::DashboardModel,
        w: u16,
        h: u16,
        color: bool,
    ) -> Terminal<ratatui::backend::TestBackend> {
        let mut state = TableState::default();
        render_list_buf_with_state(m, w, h, color, &mut state)
    }

    /// Like [`render_list_buf`] but threads a caller-provided [`TableState`], mirroring the
    /// drive loop's persistent `shell.table_state` — the lone piece of cross-frame render
    /// state (selection + scroll offset). Lets a test render successive frames (e.g. two
    /// `/`-opens) through the *same* state and prove they carry no first-run divergence.
    fn render_list_buf_with_state(
        m: &crate::model::DashboardModel,
        w: u16,
        h: u16,
        color: bool,
        state: &mut TableState,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use crate::layout::list_view;
        use ratatui::backend::TestBackend;
        let now = m.started;
        let service_w = service_col_width(m);
        let view = list_view(
            m,
            now,
            DEFAULT_SPARK_STYLE,
            activity_col_width(w, service_w),
        );
        // Mirror the model's selection into ratatui's state each frame, as `draw_list`
        // does, so the `> ` selection marker renders (it rides the reserved column-0
        // gutter). Only the scroll offset persists across frames; the model stays the
        // source of truth for the selection.
        state.select(view.selected);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_list(frame, &view, w, service_w, state, RunState::Running, color))
            .unwrap();
        terminal
    }

    #[test]
    fn render_tree_paints_connectors_chevrons_and_the_failure_glyph() {
        // A real run-tree renders the shared `⊟` chevron (the same
        // const `list_view` uses), a `└─` connector under the root, the `wf` kind icon, and
        // the failing command's `✗` status glyph — with the pinned title + footer legend.
        use crate::model::{CardModel, DashboardModel, UiIntent};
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
        m.apply_trace(
            "svc",
            TraceEvent::Closed {
                id: 2,
                status: EngineNodeStatus::Failed,
                elapsed_ms: 1,
                out: Some(OutSize::Lines(0)),
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        // Open the tree view (svc is boot-selected at row 0).
        m.apply_intent(UiIntent::TreeOpen);
        assert!(m.is_tree_view(), "`e` opened the run-tree view");

        let view = treeview::tree_view(&m, 20, stamp, 60).expect("a tree view in the tree mode");
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        terminal
            .draw(|frame| render_tree(frame, &view, true))
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen = whole_buf(buf, 60, 24);
        assert!(
            screen.contains('⊟'),
            "an expanded chevron renders: {screen}"
        );
        assert!(
            screen.contains("wf"),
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
        assert!(
            screen.contains("afkd › svc"),
            "the pinned title renders: {screen}"
        );
        assert!(
            screen.contains("[esc] back"),
            "the footer legend renders: {screen}"
        );
    }

    #[test]
    fn render_tree_paints_a_failed_leafs_auto_expanded_body() {
        // A `Failed` `Cmd` leaf auto-expands, and its own tagged output
        // renders beneath it behind the dim `▏` body bar — the whole point of the view.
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
        m.apply_trace("svc", open(1, None, NodeKind::Workflow, "greet"));
        m.apply_trace("svc", open(2, Some(1), NodeKind::Cmd, "tools/bcx"));
        // Node 2's own output line, tagged, plus its failing close.
        m.apply_log(LogLine {
            service: "svc".into(),
            stream: LogStream::Stdout,
            stamp,
            line: "thread panicked at ConnectionRefused".into(),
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
        m.apply_intent(UiIntent::TreeOpen);

        let view = treeview::tree_view(&m, 20, stamp, 70).expect("a tree view");
        let mut terminal = Terminal::new(TestBackend::new(70, 24)).unwrap();
        terminal
            .draw(|frame| render_tree(frame, &view, true))
            .unwrap();
        let screen = whole_buf(terminal.backend().buffer(), 70, 24);
        assert!(
            screen.contains('▏'),
            "the body bar renders under the failed leaf: {screen}"
        );
        assert!(
            screen.contains("thread panicked at ConnectionRefused"),
            "the failed leaf's own output renders beneath it: {screen}"
        );
    }

    #[test]
    fn render_tree_lands_with_agents_collapsed_and_the_skeleton_expanded() {
        // A `wf ▸ agent ▸ tool` tree opens with the workflow's
        // expanded `⊟`, the agent's collapsed `⊞`, and NO tool row — the deep tool detail is
        // hidden behind the closed agent. Expanding the agent then paints the tool.
        use crate::model::{CardModel, DashboardModel, UiIntent};
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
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
        m.apply_trace("svc", open(1, None, NodeKind::Workflow, "greet"));
        m.apply_trace("svc", open(2, Some(1), NodeKind::Agent, "builder"));
        m.apply_trace("svc", open(3, Some(2), NodeKind::Tool, "Bash-the-tool"));
        m.apply_intent(UiIntent::TreeOpen);

        let render = |m: &DashboardModel| {
            // Stamp the viewport as `draw_tree` does, so the follow resolver reads the same
            // height the window slices to (else a `Following` tree resolves against a `1`-row
            // viewport and jumps to the frontier, scrolling the workflow row off screen).
            let mut m = m.clone();
            m.set_tree_viewport(20);
            let view = treeview::tree_view(&m, 20, stamp, 60).expect("a tree view");
            let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
            terminal
                .draw(|frame| render_tree(frame, &view, true))
                .unwrap();
            whole_buf(terminal.backend().buffer(), 60, 24)
        };

        let screen = render(&m);
        assert!(
            screen.contains('⊟'),
            "the workflow renders expanded: {screen}"
        );
        assert!(
            screen.contains('⊞'),
            "the agent renders collapsed by default: {screen}"
        );
        assert!(
            !screen.contains("Bash-the-tool"),
            "the agent's tool detail is hidden until expanded: {screen}"
        );

        // Step onto the agent and expand it — its tool now paints.
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::TreeExpand);
        let screen = render(&m);
        assert!(
            screen.contains("Bash-the-tool"),
            "expanding the agent reveals its tool: {screen}"
        );
    }

    #[test]
    fn the_run_tree_follows_the_live_frontier_and_the_footer_shows_it() {
        // A live tree taller than the viewport opens
        // **following** — the viewport has auto-scrolled toward the frontier (the `root`
        // row scrolled off the top) and the footer shows `[f] follow ●`. Pressing `g`
        // disengages and jumps to the top: `root` is back on screen and the footer flips to
        // `[f] follow ○`.
        use crate::model::{CardModel, DashboardModel, UiIntent};
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let open = |id, parent, label: String| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind: if parent.is_none() {
                    NodeKind::Workflow
                } else {
                    NodeKind::Cmd
                },
                label,
                detail: String::new(),
            },
            at: tree_stamp(),
        };
        m.apply_trace("svc", open(1, None, "root".into()));
        for c in 2..=31u64 {
            m.apply_trace("svc", open(c, Some(1), format!("child-{c}")));
        }
        m.apply_intent(UiIntent::TreeOpen);
        let (w, h) = (60u16, 24u16);
        // Stamp the viewport like `draw_tree` would, so a later manual move re-clamps against
        // the same height (one-frame-lag, as in production).
        m.set_tree_viewport(h as usize);
        let screen = whole_buf(render_tree_buf(&m, w, h, true).backend().buffer(), w, h);
        assert!(
            screen.contains("follow ●"),
            "the footer shows follow engaged: {screen}"
        );
        assert!(
            !screen.contains("root"),
            "following auto-scrolled the root off the top toward the frontier: {screen}"
        );
        // `g` disengages follow and jumps to the top — the root is back, the footer flips.
        m.apply_intent(UiIntent::TreeFirst);
        let screen = whole_buf(render_tree_buf(&m, w, h, true).backend().buffer(), w, h);
        assert!(
            screen.contains("follow ○"),
            "g disengaged follow — the footer shows it: {screen}"
        );
        assert!(
            screen.contains("root"),
            "g jumped back to the top — the root row is visible again: {screen}"
        );
    }

    /// A fixed civil `now` for the run-tree rail render tests.
    fn tree_stamp() -> afkd_engine::logclock::StampTime {
        afkd_engine::logclock::StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 0,
        }
    }

    /// Seed a one-service model, fold each `(kind, id, parent, label)` node as an `Opened`
    /// then a `Closed` (`Ok`, `elapsed_ms`, `Lines`/cost per kind), and open the run-tree
    /// view — the shared fixture for the metadata-rail render tests.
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
        m
    }

    /// Render the run-tree view of `m` to a `TestBackend` of `w`×`h` at the fixed
    /// [`tree_stamp`] `now`, mirroring [`Shell::draw_tree`]'s hand-off into `tree_view`.
    fn render_tree_buf(
        m: &crate::model::DashboardModel,
        w: u16,
        h: u16,
        color: bool,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use ratatui::backend::TestBackend;
        // Mirror `draw_tree`'s per-frame viewport stamp so the follow resolver reads the
        // same height the window slices to (production stamps `set_tree_viewport` before
        // `tree_view`; without it a `Following` tree resolves against a `1`-row viewport
        // and jumps to the frontier).
        let mut m = m.clone();
        m.set_tree_viewport(h as usize);
        let view =
            treeview::tree_view(&m, h as usize, tree_stamp(), w as usize).expect("a tree view");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_tree(frame, &view, color))
            .unwrap();
        terminal
    }

    /// The rightmost column of row `y` holding `g`, or `None` — used to prove the rail's
    /// `ST` glyph lands on the same screen column at every depth.
    fn glyph_col(buf: &ratatui::buffer::Buffer, y: u16, w: u16, g: &str) -> Option<u16> {
        (0..w).rev().find(|&x| glyph(buf, x, y) == g)
    }

    #[test]
    fn the_rail_st_lands_on_one_column_at_every_depth() {
        // A depth-5 chain plus a depth-1 sibling — the `ST` glyph (`✓`) lands on the
        // same screen column on the depth-1 and the depth-5 row (the rail is right-flushed).
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let m = tree_model(&[
            (Workflow, 1, None, "root"),
            (Cmd, 2, Some(1), "d1"),
            (Cmd, 3, Some(2), "d2"),
            (Cmd, 4, Some(3), "d3"),
            (Cmd, 5, Some(4), "d4"),
            (Cmd, 6, Some(5), "d5"),
            (Cmd, 7, Some(1), "d1-sibling"),
        ]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, true);
        let buf = term.backend().buffer();
        // Body rows start at y=2 (after the pinned title and its blank spacer). Pre-order:
        // 1,2,3,4,5,6,7 → node 2 (depth 1) at y=3, node 6 (depth 5) at y=7.
        let ok = status_glyph(NodeStatus::Ok, false);
        let d1 = glyph_col(buf, 3, w, ok).expect("a status glyph on the depth-1 row");
        let d5 = glyph_col(buf, 7, w, ok).expect("a status glyph on the depth-5 row");
        assert_eq!(d1, d5, "ST lands on the same column at depth 1 and depth 5");
        assert_eq!(d1, w - 1, "the rail is right-flushed to the pane edge");
    }

    #[test]
    fn the_rail_st_lands_on_one_column_across_kinds() {
        // A root with one child of each kind whose icon width differs — the width-2
        // `🤖` (Agent) and the VS15-forced width-1 `⚙`/`✎`/`⬢` (Cmd/Fs/Sandbox). The `ST`
        // glyph lands on the *same* right-flushed column on every row regardless of which
        // kind icon it carries (measured == painted, so the pad math holds for all).
        use afkd_engine::trace::NodeKind::{Agent, Cmd, Fs, Sandbox, Workflow};
        let m = tree_model(&[
            (Workflow, 1, None, "root"),
            (Agent, 2, Some(1), "agent"),
            (Cmd, 3, Some(1), "cmd"),
            (Fs, 4, Some(1), "fs"),
            (Sandbox, 5, Some(1), "sandbox"),
        ]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, true);
        let buf = term.backend().buffer();
        // Pre-order 1,2,3,4,5 → the four children on consecutive rows y=3..7.
        let ok = status_glyph(NodeStatus::Ok, false);
        let cols: Vec<u16> = (3..7)
            .map(|y| glyph_col(buf, y, w, ok).expect("a status glyph on each kind's row"))
            .collect();
        assert!(
            cols.iter().all(|&c| c == w - 1),
            "ST is right-flushed on every kind's row: {cols:?}"
        );
    }

    #[test]
    fn a_long_label_elides_and_never_overwrites_the_rail() {
        // A 200-char label on a depth-5 node elides with `…`, and the rail cells
        // (a `16 ln` OUT, a `47.2s` TOOK, the `✓` ST) still render at their right-flushed
        // columns — the label never overran them.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let long = "x".repeat(200);
        let m = tree_model(&[
            (Workflow, 1, None, "root"),
            (Cmd, 2, Some(1), "d1"),
            (Cmd, 3, Some(2), "d2"),
            (Cmd, 4, Some(3), "d3"),
            (Cmd, 5, Some(4), "d4"),
            (Cmd, 6, Some(5), &long),
        ]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, true);
        let buf = term.backend().buffer();
        let row = (0..w).map(|x| glyph(buf, x, 7)).collect::<String>();
        assert!(row.contains('…'), "the long label elides: {row:?}");
        // The rail survived: its OUT/TOOK/ST cells still render on this row.
        assert!(
            row.contains("16 ln"),
            "the OUT cell survives the long label: {row:?}"
        );
        assert!(row.contains("47.2s"), "the TOOK cell survives: {row:?}");
        assert_eq!(
            glyph_col(buf, 7, w, status_glyph(NodeStatus::Ok, false)),
            Some(w - 1),
            "the ST glyph is right-flushed, unmoved by the long label"
        );
    }

    #[test]
    fn the_rail_sheds_out_then_took_but_never_st_across_widths() {
        // At a wide pane the `$` cost renders; narrowing sheds OUT (no
        // `$`) then TOOK, but the `✓` ST survives at every width.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        for (w, want_cost, want_took) in
            [(80u16, true, true), (54, false, true), (34, false, false)]
        {
            let term = render_tree_buf(&m, w, 24, true);
            let buf = term.backend().buffer();
            let screen = whole_buf(buf, w, 24);
            assert_eq!(
                screen.contains('$'),
                want_cost,
                "OUT (cost) visibility at width {w}: {screen}"
            );
            assert_eq!(
                screen.contains('s') && screen.contains("47.2"),
                want_took,
                "TOOK visibility at width {w}: {screen}"
            );
            assert!(
                screen.contains('✓'),
                "ST is never shed (width {w}): {screen}"
            );
        }
    }

    #[test]
    fn the_rail_cells_are_dim_and_only_st_carries_a_hue() {
        // On an *un*selected row, OUT/TOOK are dim with no fg for either color value;
        // ST is the only cell that takes a fg, and only when color is on — under NO_COLOR
        // it degrades to bold/dim. (A selected row brightens the band — see the selection
        // tests — but the White it takes is a selection brightness, not a status hue.)
        for color in [false, true] {
            assert_eq!(
                rail_cell_style(false, color).fg,
                None,
                "OUT/TOOK never set a fg"
            );
            assert!(rail_cell_style(false, color)
                .add_modifier
                .contains(Modifier::DIM));
        }
        // ST (unselected): a fg only under color; a failure still bolds under NO_COLOR.
        assert_eq!(status_style(NodeStatus::Ok, false, false, false).fg, None);
        assert_eq!(
            status_style(NodeStatus::Ok, false, false, true).fg,
            Some(Color::Green),
            "ST is the one coloured cell"
        );
        assert!(
            status_style(NodeStatus::Failed, false, false, false)
                .add_modifier
                .contains(Modifier::BOLD),
            "a failure stays distinguishable under NO_COLOR"
        );
    }

    /// The style `Modifier` at `(x, y)` in a render buffer — twin of [`cell_fg`], reading
    /// weight (`BOLD`/`DIM`) so the selection tests can prove the band moves by brightness.
    fn cell_mod(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> Modifier {
        buf.cell((x, y))
            .map(|c| c.modifier)
            .unwrap_or_else(Modifier::empty)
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
    fn selected_rail_matches_selected_label_brightness() {
        // On the selected row, the OUT (`$`) and TOOK (`47.2s`) rail cells render at the
        // same brightness as the selected label — BOLD, not DIM, sharing the label's White fg
        // — while a non-selected row's rail cells stay dim.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, true);
        let buf = term.backend().buffer();
        // Pre-order 1,2 → the root (selected by default) at y=2, the child at y=3.
        let label_x = text_col(buf, 2, w, "root").expect("a label on the selected row");
        let out_x = first_glyph_col(buf, 2, w, "$").expect("an OUT `$` on the selected row");
        let took_x = first_glyph_col(buf, 2, w, "4").expect("a TOOK `47.2s` on the selected row");
        for (name, x) in [("OUT", out_x), ("TOOK", took_x)] {
            assert!(
                cell_mod(buf, x, 2).contains(Modifier::BOLD),
                "the selected {name} cell is bold"
            );
            assert!(
                !cell_mod(buf, x, 2).contains(Modifier::DIM),
                "the selected {name} cell is not dim"
            );
            assert_eq!(
                cell_fg(buf, x, 2),
                cell_fg(buf, label_x, 2),
                "the selected {name} cell shares the label's brightness (White)"
            );
        }
        // The non-selected child row's rail cells stay dim (a Cmd leaf carries no `$` cost,
        // so probe its always-present TOOK `47.2s`).
        let child_took = first_glyph_col(buf, 3, w, "4").expect("a TOOK on the child row");
        assert!(
            cell_mod(buf, child_took, 3).contains(Modifier::DIM),
            "a non-selected row's TOOK cell stays dim"
        );
    }

    #[test]
    fn selected_st_keeps_hue_and_bolds() {
        // The selected row's ST keeps its hue and bolds; the unselected ST dims.
        assert_eq!(
            status_style(NodeStatus::Ok, false, true, true).fg,
            Some(Color::Green),
            "a selected Ok ST keeps its green hue"
        );
        assert!(
            status_style(NodeStatus::Ok, false, true, true)
                .add_modifier
                .contains(Modifier::BOLD),
            "a selected ST bolds"
        );
        assert!(
            status_style(NodeStatus::Ok, false, false, true)
                .add_modifier
                .contains(Modifier::DIM),
            "an unselected quiet ST dims"
        );
        // Render check: the selected row's `✓` is green + bold, a non-selected `✓` is dim.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, true);
        let buf = term.backend().buffer();
        let ok = status_glyph(NodeStatus::Ok, false);
        let sel_st = glyph_col(buf, 2, w, ok).expect("the selected row's ST");
        let unsel_st = glyph_col(buf, 3, w, ok).expect("the child row's ST");
        assert_eq!(
            cell_fg(buf, sel_st, 2),
            Some(Color::Green),
            "ST keeps its hue"
        );
        assert!(
            cell_mod(buf, sel_st, 2).contains(Modifier::BOLD)
                && !cell_mod(buf, sel_st, 2).contains(Modifier::DIM),
            "the selected ST bolds"
        );
        assert!(
            cell_mod(buf, unsel_st, 3).contains(Modifier::DIM),
            "the non-selected ST dims"
        );
    }

    #[test]
    fn selected_rail_visible_under_no_color() {
        // Under NO_COLOR the selected row's OUT/TOOK/ST read by weight — all
        // BOLD with no fg — while the non-selected row's stay DIM.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, false);
        let buf = term.backend().buffer();
        let ok = status_glyph(NodeStatus::Ok, false);
        let out_x = first_glyph_col(buf, 2, w, "$").expect("an OUT `$` on the selected row");
        let took_x = first_glyph_col(buf, 2, w, "4").expect("a TOOK on the selected row");
        let st_x = glyph_col(buf, 2, w, ok).expect("the selected row's ST");
        for (name, x) in [("OUT", out_x), ("TOOK", took_x), ("ST", st_x)] {
            assert!(
                cell_mod(buf, x, 2).contains(Modifier::BOLD),
                "the selected {name} cell is bold under NO_COLOR"
            );
            assert_eq!(
                cell_fg(buf, x, 2),
                Some(Color::Reset),
                "the selected {name} cell sets no fg under NO_COLOR"
            );
        }
        let child_took = first_glyph_col(buf, 3, w, "4").expect("a TOOK on the child row");
        assert!(
            cell_mod(buf, child_took, 3).contains(Modifier::DIM),
            "a non-selected row's rail stays dim under NO_COLOR"
        );
    }

    #[test]
    fn cursor_move_moves_whole_highlight() {
        // Moving the cursor moves the whole highlight — in each frame the selected row's
        // label AND rail are bold while every unselected row's label is default and its rail
        // dim. No row ever shows a bright label with a dim rail, and the band follows the
        // cursor from the root (y=2) to the child (y=3).
        use crate::model::UiIntent;
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let mut m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let (w, h) = (80u16, 24u16);
        let ok = status_glyph(NodeStatus::Ok, false);
        // (selected-row-y across the two frames): frame 0 selects the root, frame 1 the child.
        for (frame, sel_y) in [(0u16, 2u16), (1, 3)] {
            if frame == 1 {
                m.apply_intent(UiIntent::TreeCursorDown);
            }
            let term = render_tree_buf(&m, w, h, true);
            let buf = term.backend().buffer();
            for y in [2u16, 3u16] {
                let label = if y == 2 { "root" } else { "step" };
                let label_x = text_col(buf, y, w, label).expect("a label");
                let st_x = glyph_col(buf, y, w, ok).expect("an ST");
                // The always-present TOOK `47.2s` is the rail probe (a Cmd leaf has no `$`).
                let rail_x = first_glyph_col(buf, y, w, "4").expect("a TOOK on the rail");
                if y == sel_y {
                    assert!(
                        cell_mod(buf, label_x, y).contains(Modifier::BOLD),
                        "frame {frame}: the selected row's label is bold"
                    );
                    assert!(
                        cell_mod(buf, rail_x, y).contains(Modifier::BOLD)
                            && cell_mod(buf, st_x, y).contains(Modifier::BOLD),
                        "frame {frame}: the selected row's rail is bold with its label"
                    );
                } else {
                    assert!(
                        !cell_mod(buf, label_x, y).contains(Modifier::BOLD),
                        "frame {frame}: an unselected label is not bold"
                    );
                    assert!(
                        cell_mod(buf, rail_x, y).contains(Modifier::DIM),
                        "frame {frame}: an unselected rail stays dim"
                    );
                }
                // The core invariant: never a bright label over a dim rail.
                let label_bright = cell_mod(buf, label_x, y).contains(Modifier::BOLD);
                let rail_dim = cell_mod(buf, rail_x, y).contains(Modifier::DIM);
                assert!(
                    !(label_bright && rail_dim),
                    "frame {frame} row {y}: a bright label must never sit over a dim rail"
                );
            }
        }
    }

    /// Like [`render_list_buf`] but renders at a caller-chosen `now` (rather than
    /// `m.started`), so a test can prove the `now`-fed cells (elapsed/uptime) hold across
    /// two draws at the same instant and move across two draws at different instants — the
    /// clock-pin freeze proof.
    fn render_list_buf_at(
        m: &crate::model::DashboardModel,
        now: Instant,
        w: u16,
        h: u16,
        color: bool,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use crate::layout::list_view;
        use ratatui::backend::TestBackend;
        let service_w = service_col_width(m);
        let view = list_view(
            m,
            now,
            DEFAULT_SPARK_STYLE,
            activity_col_width(w, service_w),
        );
        let mut state = TableState::default();
        state.select(view.selected);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| {
                render_list(
                    frame,
                    &view,
                    w,
                    service_w,
                    &mut state,
                    RunState::Running,
                    color,
                )
            })
            .unwrap();
        terminal
    }

    /// A sample [`LogView`] with `body` lines and no scrollbar, for the render tests.
    fn sample_log_view() -> LogView {
        LogView {
            title: "afkd › svc · idle · — · 1–2/2".to_string(),
            lines: vec!["alpha".to_string(), "beta".to_string()],
            scrollbar: None,
            footer: "l/esc back  q quit".to_string(),
        }
    }

    /// A sample [`InfoView`] for the render tests.
    fn sample_info_view() -> InfoView {
        InfoView {
            title: "afkd › svc · idle".to_string(),
            rows: vec![
                ("state".to_string(), "idle".to_string()),
                ("runs".to_string(), "3".to_string()),
            ],
            footer: "i/esc back  q quit".to_string(),
        }
    }

    #[test]
    fn base_screens_draw_no_outer_frame() {
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);

        // List.
        let list = render_list_buf(&one_service_model(), w, h, false);
        assert!(
            !edges_have_box_glyph(list.backend().buffer(), w, h),
            "the list view draws no outer frame"
        );

        // Log.
        let view = sample_log_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log(frame, &view, false))
            .unwrap();
        assert!(
            !edges_have_box_glyph(terminal.backend().buffer(), w, h),
            "the log view draws no outer frame"
        );

        // Info.
        let view = sample_info_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, false))
            .unwrap();
        assert!(
            !edges_have_box_glyph(terminal.backend().buffer(), w, h),
            "the info view draws no outer frame"
        );
    }

    #[test]
    fn render_row_emits_name_sigils_not_word_tags() {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let (w, h) = (100u16, 24u16);

        // The table-body rows as one string, for substring scans. The footer (last row) is
        // excluded: a selected orphan service spells the word out *there* by design
        // (`svc (orphan)`), so the no-word assertion is about the row cells, not the footer.
        let body_text = |t: &Terminal<ratatui::backend::TestBackend>| -> String {
            let buf = t.backend().buffer();
            (0..h - 1)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .map(|(x, y)| glyph(buf, x, y))
                .collect()
        };

        // An orphan service renders `svc!`, never the word.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        m.apply(
            ServiceEvent::Orphaned {
                service: "svc".into(),
            },
            m.started,
        );
        let orphan = body_text(&render_list_buf(&m, w, h, false));
        assert!(
            orphan.contains("svc!"),
            "orphan row shows `svc!`: {orphan:?}"
        );
        assert!(
            !orphan.contains("orphan"),
            "no spelled-out word tag in the row: {orphan:?}"
        );
    }

    #[test]
    fn render_row_sigils_carry_new_hues_under_color() {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let (w, h) = (100u16, 24u16);

        // The `fg` of the first body cell holding `sym`, scanning the rows above the footer
        // (row h-1 spells `(orphan)` out for the selected service by design).
        let sigil_fg = |t: &Terminal<ratatui::backend::TestBackend>, sym: &str| -> Option<Color> {
            let buf = t.backend().buffer();
            (0..h - 1)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .find(|&(x, y)| glyph(buf, x, y) == sym)
                .and_then(|(x, y)| cell_fg(buf, x, y))
        };

        // The orphan `!` sigil carries the Gray hue at its call site under color.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        m.apply(
            ServiceEvent::Orphaned {
                service: "svc".into(),
            },
            m.started,
        );
        assert_eq!(
            sigil_fg(&render_list_buf(&m, w, h, true), "!"),
            Some(Color::Gray),
            "orphan `!` sigil renders Gray under color"
        );

        // The three chosen accents are pairwise distinct and distinct from every
        // reserved palette slot, so all can coexist on screen without collision.
        let chosen = [Color::Cyan, Color::Blue, Color::Gray];
        for (i, a) in chosen.iter().enumerate() {
            for b in &chosen[i + 1..] {
                assert_ne!(a, b, "the three new accents must be mutually distinct");
            }
        }
        let reserved = [Color::Green, Color::Red, Color::DarkGray, Color::White];
        for a in &chosen {
            for r in &reserved {
                assert_ne!(a, r, "a new accent collides with a reserved palette slot");
            }
        }
    }

    #[test]
    fn header_prefix_reflects_the_models_version_not_the_compile_time_const() {
        // `afkd top` stamps the daemon's wire version onto the model; the rendered header
        // prefix must read that, not the client binary's `CARGO_PKG_VERSION`. A distinct
        // `9.9.9` (never the real crate version) proves the prefix is data-sourced.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        m.set_version("9.9.9");
        let terminal = render_list_buf(&m, w, h, false);
        let buf = terminal.backend().buffer();
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        assert!(
            row0.starts_with("afkd 9.9.9 · "),
            "the header prefix renders the model's (daemon's) version: {row0:?}"
        );
    }

    #[test]
    fn skew_style_is_dim_and_degrades_under_no_color() {
        // The `top <ver>` skew segment is dim (never a status fg), so a few-patches-apart
        // client — the normal steady state — does not read as an alarm. Under NO_COLOR it
        // degrades to plain, legible text like the rest of the header.
        let dim = skew_style(true);
        assert!(
            dim.add_modifier.contains(Modifier::DIM),
            "the skew segment is dim when color is on"
        );
        assert_eq!(
            dim.fg, None,
            "the skew segment carries no status foreground"
        );
        assert_eq!(
            skew_style(false),
            Style::default(),
            "NO_COLOR degrades the skew segment to plain text"
        );
    }

    #[test]
    fn equal_versions_leave_the_header_without_a_top_segment() {
        // No skew: the model's daemon version equals its client version (a local run, or a
        // matched `afkd top`), so the header is byte-for-byte the plain `afkd <ver>` prefix
        // with no `top` segment.
        let (w, h) = (120u16, 24u16);
        let terminal = render_list_buf(&one_service_model(), w, h, false);
        let buf = terminal.backend().buffer();
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        assert!(
            row0.starts_with(HEADER_PREFIX.trim_end()),
            "an equal-version header keeps the plain prefix: {row0:?}"
        );
        assert!(
            !row0.contains(" top "),
            "no skew segment when versions match: {row0:?}"
        );
    }

    #[test]
    fn version_skew_paints_a_dim_top_segment_at_both_directions() {
        // On skew the daemon token stays the unlabeled leading `afkd <daemon>`; the client
        // build follows as `top <client>`. The client number is the rendering binary's own
        // compile-time version (never re-read from the wire), so it is the crate env even
        // as the daemon token swaps below and above it.
        let (w, h) = (120u16, 24u16);
        let client = env!("CARGO_PKG_VERSION");

        for daemon in ["9.9.9", "0.0.1"] {
            let mut m = one_service_model();
            m.set_version(daemon);
            let terminal = render_list_buf(&m, w, h, false);
            let buf = terminal.backend().buffer();
            let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
            assert!(
                row0.starts_with(&format!("afkd {daemon} · top {client} · ")),
                "daemon token first, then the client build: {row0:?}"
            );
        }
    }

    #[test]
    fn skew_top_segment_renders_dim_under_color() {
        // Whole-buf under color: the `top` label glyph carries the DIM modifier (not a
        // status foreground), proving the styled span reaches the frame.
        let (w, h) = (120u16, 24u16);
        let mut m = one_service_model();
        m.set_version("9.9.9");
        let terminal = render_list_buf(&m, w, h, true);
        let buf = terminal.backend().buffer();
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        let top_col = row0.find("top ").expect("the skew segment is present") as u16;
        let cell = buf.cell((top_col, 0)).expect("cell in bounds");
        assert!(
            cell.modifier.contains(Modifier::DIM),
            "the skew segment paints dim"
        );
        assert_eq!(
            cell.fg,
            Color::Reset,
            "the skew segment carries no status fg"
        );
    }

    #[test]
    fn content_fills_the_reclaimed_edges() {
        let (w, h) = (100u16, 24u16);
        let terminal = render_list_buf(&one_service_model(), w, h, false);
        let buf = terminal.backend().buffer();

        // The title begins at row 0, column 0 — no top/left inset where the frame was.
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        assert!(
            row0.starts_with(HEADER_PREFIX.trim_end()),
            "the header pins to row 0 at col 0: {row0:?}"
        );

        // The footer sits on the last row, also flush to column 0 (its `▸` selected-row
        // prefix), and carries the real footer text.
        let last: String = (0..w).map(|x| glyph(buf, x, h - 1)).collect();
        assert_eq!(
            glyph(buf, 0, h - 1),
            "▸",
            "the footer pins to the last row at col 0"
        );
        assert!(
            last.contains("reload"),
            "the footer is on the last row: {last:?}"
        );

        // The table reaches column 0: the selection marker `>` for the selected row lands
        // in the first column — no one-cell frame inset on the left.
        assert!(
            (0..h).any(|y| glyph(buf, 0, y) == ">"),
            "the selection marker reaches column 0"
        );
    }

    #[test]
    fn gutter_holds_x_position_across_filter_states() {
        // Regression lock for the left-gutter collapse: filtering to a needle that matches
        // nothing drops the model's resolved selection to `None`, and ratatui's default
        // `HighlightSpacing::WhenSelected` would then reclaim the marker gutter and slide the
        // leading `Service` column left. `HighlightSpacing::Always` keeps the gutter reserved
        // on every frame, so the `Service` x-position is invariant across all filter states.
        use crate::model::UiIntent;
        let (w, h) = (100u16, 24u16);

        // The table header renders on row 2 (row 0 title, row 1 the blank spacer). Find the
        // column of its first non-blank glyph — the start of the leading `Service` header,
        // which sits just right of the reserved gutter.
        let hdr_x = |m: &crate::model::DashboardModel| -> u16 {
            let terminal = render_list_buf(m, w, h, false);
            let buf = terminal.backend().buffer();
            (0..w)
                .find(|&x| glyph(buf, x, 2) != " ")
                .expect("the table header always renders the `Service` column")
        };

        // (a) no filter — the seeded model, `selected == Some(0)`.
        let a = multi_service_model();

        // (b) filter with a match still selected — `"alph"` matches only `alpha`, so the row
        // set is non-empty and `selected` re-clamps to `Some(0)`.
        let mut b = multi_service_model();
        b.apply_intent(UiIntent::FilterBegin);
        for c in "alph".chars() {
            b.apply_intent(UiIntent::FilterPush(c));
        }

        // (c) filter matching nothing — `"zzz"` matches no service, so the row set is empty
        // and `selected` resolves to `None`. This is the state that collapses the gutter
        // today.
        let mut c = multi_service_model();
        c.apply_intent(UiIntent::FilterBegin);
        for ch in "zzz".chars() {
            c.apply_intent(UiIntent::FilterPush(ch));
        }

        let (ax, bx, cx) = (hdr_x(&a), hdr_x(&b), hdr_x(&c));
        assert_eq!(ax, bx, "a matching-selection filter never shifts `Service`");
        assert_eq!(ax, cx, "an empty-match filter never shifts `Service`");
        // Pin the absolute reserved width, not merely mutual equality: the gutter is genuinely
        // present (2 cells), not consistently absent. Holds even in state (c) where the model
        // resolves no selection.
        assert_eq!(
            ax, SELECTION_MARKER_WIDTH,
            "the `Service` column sits right of the 2-cell reserved gutter"
        );
    }

    #[test]
    fn first_open_of_the_filter_shows_every_row_like_an_esc_reopen() {
        // Regression lock for "the filter shown with `/` is empty on first open" (the bug
        // does not reproduce against the current state-machine filter — the pure/render
        // paths hold no first-run flag — so this pins correct first-open behavior rather
        // than diffing a fixed defect). The first `/` open must show the FULL list and
        // render byte-for-byte identically to a `/` opened after an `Esc`.
        use crate::model::UiIntent;
        let (w, h) = (100u16, 24u16);

        // First open: `/` with no prior interaction. Every service name must appear — the
        // first-open list shows the full set, never an empty one.
        let mut first = multi_service_model();
        first.apply_intent(UiIntent::FilterBegin);
        let first_buf = render_list_buf(&first, w, h, false);
        let text = whole_buf(first_buf.backend().buffer(), w, h);
        for name in ["alpha", "bravo", "charlie"] {
            assert!(text.contains(name), "first open shows `{name}`: {text:?}");
        }

        // Esc-then-reopen from a fresh identical seed: begin → clear → begin. The buffer
        // must be byte-for-byte identical to the first open — so the `Esc` workaround the
        // report describes is a no-op w.r.t. what the first open renders (AC #1/#2). Both
        // renders use each model's own `started` as `now`, so elapsed is 0 for each and the
        // comparison is deterministic.
        let mut reopened = multi_service_model();
        reopened.apply_intent(UiIntent::FilterBegin);
        reopened.apply_intent(UiIntent::FilterClear);
        reopened.apply_intent(UiIntent::FilterBegin);
        let reopened_buf = render_list_buf(&reopened, w, h, false);
        assert_eq!(
            first_buf.backend().buffer(),
            reopened_buf.backend().buffer(),
            "the first `/` open renders identically to a `/` opened after an `Esc`"
        );
    }

    #[test]
    fn first_open_and_esc_reopen_render_equal_through_one_table_state() {
        // Thread ONE `TableState` — the drive loop's lone cross-frame render state
        // (`shell.table_state`, selection + scroll offset) — through the first `/` open and
        // then a `/` reopened after `Esc`, mirroring the persistent state the report's
        // hypothesis would implicate. A first-run scroll/selection carry bug would surface
        // as a divergence here; both opens present the identical `Typing("")` view, so they
        // must render equal.
        use crate::model::UiIntent;
        let (w, h) = (100u16, 24u16);
        let mut state = TableState::default();

        let mut m = multi_service_model();
        m.apply_intent(UiIntent::FilterBegin);
        let first = render_list_buf_with_state(&m, w, h, false, &mut state);

        m.apply_intent(UiIntent::FilterClear);
        m.apply_intent(UiIntent::FilterBegin);
        let reopened = render_list_buf_with_state(&m, w, h, false, &mut state);

        assert_eq!(
            first.backend().buffer(),
            reopened.backend().buffer(),
            "threading one TableState across `/`-opens carries no first-run divergence"
        );
    }

    #[test]
    fn first_open_on_an_empty_model_renders_no_phantom_rows() {
        // The phantom-row guard: an empty model has no visible cards, so the first `/` open
        // must draw no selected row (the `>` marker never renders) and leave the table body
        // blank — first-open must not fabricate rows.
        use crate::model::{DashboardModel, UiIntent};
        let (w, h) = (100u16, 24u16);
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        m.apply_intent(UiIntent::FilterBegin);
        let buf = render_list_buf(&m, w, h, false);
        let backend = buf.backend();
        assert!(
            !whole_buf(backend.buffer(), w, h).contains('>'),
            "an empty model's first `/` open draws no selected row"
        );
        // The body region (below the title row 0, the blank spacer row 1, and the
        // column-header row 2, above the footer row) is entirely blank — no rows were
        // fabricated.
        let body_blank = (3..h - 1).all(|y| (0..w).all(|x| glyph(backend.buffer(), x, y) == " "));
        assert!(body_blank, "an empty model's first `/` open draws no rows");
    }

    #[test]
    fn titles_survive_without_the_box() {
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);

        fn whole(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
            let mut s = String::new();
            for y in 0..h {
                for x in 0..w {
                    s.push_str(&glyph(buf, x, y));
                }
            }
            s
        }

        // The list header text survives the box removal.
        let list = render_list_buf(&one_service_model(), w, h, false);
        assert!(
            whole(list.backend().buffer(), w, h).contains(HEADER_PREFIX.trim_end()),
            "the list header survives without the box"
        );

        // The log and info title bars survive too.
        let log = sample_log_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log(frame, &log, false))
            .unwrap();
        assert!(
            whole(terminal.backend().buffer(), w, h).contains(&log.title),
            "the log title survives without the box"
        );

        let info = sample_info_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &info, false))
            .unwrap();
        assert!(
            whole(terminal.backend().buffer(), w, h).contains(&info.title),
            "the info title survives without the box"
        );

        // The run-state status dot keeps its accent: under color, the dot cell (just after
        // the `HEADER_PREFIX` — `afkd <version> · ` — whose cell width is computed here so
        // it tracks patch bumps) is green for `RunState::Running` — the accent moved down
        // into the pinned title line with the dot. Every prefix glyph (digits, `·`, spaces)
        // is width-1, so `chars().count()` equals the dot's column.
        let dot_col = HEADER_PREFIX.chars().count() as u16;
        let list = render_list_buf(&one_service_model(), w, h, true);
        assert_eq!(
            list.backend().buffer().cell((dot_col, 0)).unwrap().fg,
            Color::Green,
            "the running status dot keeps its accent in the pinned title"
        );
    }

    #[test]
    fn a_blank_spacer_separates_the_title_band_from_the_body_in_every_view() {
        // AC: one blank row sits directly under the title line so the dense chrome and the
        // body's first row don't read as one flush block — row 0 is the title, row 1 is
        // entirely blank, row 2 is the first body row. Proven in all four title-pinned views
        // so the body offset is consistent and the chrome never jumps between views.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);
        let blank = |buf: &ratatui::buffer::Buffer| {
            assert_eq!(
                row_text(buf, 1, w).trim(),
                "",
                "row 1 is the blank spacer under the title: {:?}",
                row_text(buf, 1, w),
            );
        };

        // List: row 0 the global header, row 2 the column-header row.
        let list = render_list_buf(&one_service_model(), w, h, false);
        let lbuf = list.backend().buffer();
        assert!(row_text(lbuf, 0, w).contains("afkd"), "row 0 is the title");
        blank(lbuf);
        let hdr = row_text(lbuf, 2, w);
        assert!(
            hdr.contains("Service") && hdr.contains("Trigger"),
            "row 2 is the column-header row: {hdr:?}",
        );

        // Log: row 0 the per-service title bar, row 2 the first log line.
        let log = sample_log_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log(frame, &log, false))
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(row_text(buf, 0, w).contains("afkd ›"), "row 0 is the title");
        blank(buf);
        assert!(
            row_text(buf, 2, w).contains("alpha"),
            "row 2 is the first log line: {:?}",
            row_text(buf, 2, w),
        );

        // Info: row 0 the title bar, row 2 the first labelled detail row.
        let info = sample_info_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &info, false))
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(row_text(buf, 0, w).contains("afkd ›"), "row 0 is the title");
        blank(buf);
        assert!(
            row_text(buf, 2, w).contains("state"),
            "row 2 is the first detail row: {:?}",
            row_text(buf, 2, w),
        );

        // Tree: row 0 the title bar, row 2 the root tree row.
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let term = render_tree_buf(&m, w, h, false);
        let buf = term.backend().buffer();
        assert!(row_text(buf, 0, w).contains("afkd ›"), "row 0 is the title");
        blank(buf);
        assert!(
            row_text(buf, 2, w).contains("root"),
            "row 2 is the root tree row: {:?}",
            row_text(buf, 2, w),
        );
    }

    #[test]
    fn log_body_height_and_content_width_account_for_title_and_footer() {
        // The body is the terminal height minus the pinned title band (TITLE_ROWS = title +
        // spacer) and the `footer_h` footer rows; the log content width is the terminal width
        // minus the one-column scrollbar gutter. A one-row footer leaves the common
        // `term_h - 3`; a wrapped two-row footer eats one row more.
        assert_eq!(log_body_height(24, 1), 21);
        assert_eq!(log_body_height(24, 2), 20);
        assert_eq!(log_content_width(100), 99);
        // A 0/1-cell terminal floors to 0 rather than underflowing.
        assert_eq!(log_body_height(1, 1), 0);
        assert_eq!(log_body_height(0, 1), 0);
        assert_eq!(log_content_width(0), 0);
    }

    #[test]
    fn log_scrollbar_uses_the_full_height_viewport() {
        use crate::logview::Scrollbar;
        use ratatui::backend::TestBackend;

        let (w, h) = (40u16, 12u16);
        let body_h = log_body_height(h, 1); // term_h - 3 = 9 (title + spacer + one footer row).
        let view = LogView {
            title: "afkd › svc · idle · — · 1–10/40".to_string(),
            lines: (0..body_h).map(|i| format!("line {i}")).collect(),
            scrollbar: Some(Scrollbar {
                track_len: body_h,
                thumb_start: 3,
                thumb_len: 4,
            }),
            footer: "l/esc back  q quit".to_string(),
        };
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log(frame, &view, false))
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
        // Push control-char input through the real interactive capture
        // boundary (`ChannelLogSink`, which now owns the split + stamp on the TUI path,
        // ADR-0042), drain it into the model's log, open the view, and render it — then
        // assert every cell glyph in the buffer is printable. No `\x1b`, `\r`, or `\t`
        // survives to the cell model, so `ratatui`'s buffer can never desync from the
        // terminal. *Red at HEAD* (raw `\r`/ESC reach the buffer).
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
        m.apply_intent(UiIntent::LogToggle);
        let view =
            log_view(&m, m.started, log_body_height(h, 1), log_content_width(w)).expect("log view");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log(frame, &view, false))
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

    #[test]
    fn overlays_still_center_over_the_unframed_base() {
        use crate::layout::list_view;
        use crate::model::CardModel;
        use ratatui::backend::TestBackend;

        let (w, h) = (100u16, 24u16);
        let mut m = crate::model::DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        m.apply_intent(UiIntent::HelpToggle);
        assert!(m.is_help_open(), "the help overlay is open");

        let now = m.started;
        let service_w = service_col_width(&m);
        let view = list_view(
            &m,
            now,
            DEFAULT_SPARK_STYLE,
            activity_col_width(w, service_w),
        );
        let mut state = TableState::default();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| {
                render_list(
                    frame,
                    &view,
                    w,
                    service_w,
                    &mut state,
                    RunState::Running,
                    false,
                );
                render_overlays(frame, &m, false);
            })
            .unwrap();
        let buf = terminal.backend().buffer();

        // (a) The modal keeps its own border: box-drawing glyphs appear in the interior.
        assert!(
            (1..h - 1).any(|y| (1..w - 1).any(|x| is_box_glyph(&glyph(buf, x, y)))),
            "the centered help popup keeps its border"
        );
        // (b) The outer terminal edges stay frame-free even under the overlay.
        assert!(
            !edges_have_box_glyph(buf, w, h),
            "no outer frame survives, overlay or not"
        );
    }

    #[test]
    fn pinned_clock_freezes_elapsed_cell() {
        // AC "stop the motion" (timer half): the board is frozen by pinning the render
        // clock, so a redraw at the same instant is byte-identical (the `now`-fed elapsed
        // cell holds), while a redraw at a later instant advances it. Scoped to what a
        // `list_view` render can prove: the only `now`-dependent cell is `elapsed_cell`
        // (the sparkline is a pure function of `card.ring`, invariant in `now`), so this
        // proves the timer freeze — the driver feeds one `frozen` instant to every draw.
        use crate::event::ServiceEvent;
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        // A busy (in-flight) card gives `elapsed_cell` a non-empty value to freeze.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            m.started,
        );
        let t = m.started + Duration::from_secs(3);
        let later = m.started + Duration::from_secs(8);

        let at_t = render_list_buf_at(&m, t, w, h, false);
        let at_t_again = render_list_buf_at(&m, t, w, h, false);
        assert_eq!(
            whole_buf(at_t.backend().buffer(), w, h),
            whole_buf(at_t_again.backend().buffer(), w, h),
            "two draws at the same frozen instant are byte-identical (elapsed held)"
        );

        let at_later = render_list_buf_at(&m, later, w, h, false);
        let frozen = whole_buf(at_t.backend().buffer(), w, h);
        let moved = whole_buf(at_later.backend().buffer(), w, h);
        assert_ne!(
            frozen, moved,
            "a draw at a later instant advances the elapsed cell (proving the freeze bites)"
        );
        // The delta is the elapsed cell: `3s` at `t`, `8s` at `later`.
        assert!(frozen.contains("3s"), "elapsed reads 3s at t: {frozen:?}");
        assert!(moved.contains("8s"), "elapsed reads 8s at later: {moved:?}");
    }

    #[test]
    fn disconnected_overlay_shows_reconnecting() {
        // AC "an overlay, not a footer line": `mark_disconnected()` raises a bordered,
        // centered popup (same class as force/help) whose body carries the literal
        // "reconnecting" — impossible to mistake for a live footer line.
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        m.mark_disconnected();
        assert!(m.is_disconnected(), "the model is flagged disconnected");

        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, false))
            .unwrap();
        let buf = terminal.backend().buffer();
        let text = whole_buf(buf, w, h);
        assert!(
            text.contains("reconnecting"),
            "the overlay says it is reconnecting: {text:?}"
        );
        assert!(
            text.contains("lost connection"),
            "the overlay says the connection was lost: {text:?}"
        );
        assert!(
            (0..h).any(|y| (0..w).any(|x| is_box_glyph(&glyph(buf, x, y)))),
            "the overlay is a bordered popup, not a bare footer line"
        );
    }

    #[test]
    fn disconnected_overlay_takes_precedence_over_help() {
        // The disconnected overlay outranks force/help: if the help overlay was open when
        // the daemon died, the lost-connection notice is what renders.
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        m.toggle_help();
        m.mark_disconnected();
        assert!(m.is_help_open() && m.is_disconnected());

        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, false))
            .unwrap();
        let text = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            text.contains("reconnecting"),
            "the disconnected overlay wins over help: {text:?}"
        );
    }

    #[test]
    fn quitting_frame_draws_no_selection_marker() {
        // AC-B1 render proof: with `selected == None` the drain frame paints no `> ` cursor,
        // and the would-be selected row (`alpha`, row 0) carries no bold/bright modifier —
        // it renders at the dim base like every other draining row.
        let (w, h) = (100u16, 24u16);
        let mut m = multi_service_model();
        m.begin_quitting();
        // The engine drains every running service on `q`: each card takes a real
        // `Stopping` (folded from `ServiceEvent::Draining`), the drain frame this test
        // renders.
        for svc in ["alpha", "bravo", "charlie"] {
            m.apply(
                crate::event::ServiceEvent::Draining {
                    service: svc.into(),
                },
                m.started,
            );
        }
        let terminal = render_list_buf(&m, w, h, true);
        let buf = terminal.backend().buffer();

        // No cell holds the ASCII selection marker glyph anywhere on the drain frame.
        let marker = SELECTION_MARKER.trim();
        assert!(
            (0..h).all(|y| (0..w).all(|x| glyph(buf, x, y) != marker)),
            "the drain frame draws no `> ` selection marker"
        );
        // The would-be selected row's leading name glyph is dim base, not the selected
        // bold/White. The `alpha` row is the one whose flattened text carries "alpha"; its
        // first `a` glyph is the name cell.
        let (ax, ay) = (0..h)
            .filter(|&y| {
                (0..w)
                    .map(|x| glyph(buf, x, y))
                    .collect::<String>()
                    .contains("alpha")
            })
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .find(|&(x, y)| glyph(buf, x, y) == "a")
            .expect("the alpha row renders");
        let cell = buf.cell((ax, ay)).unwrap();
        assert!(
            !cell.modifier.contains(Modifier::BOLD),
            "the unselected row is not bold"
        );
        assert_ne!(
            cell.fg,
            Color::White,
            "the unselected row carries no selection brightening"
        );
    }
}
