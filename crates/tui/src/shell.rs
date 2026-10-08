//! The **only effectful module**: the `ratatui`/`crossterm` terminal shell
//! (ADR-0024, ADR-0025).
//!
//! It owns raw-mode enter/leave (an RAII guard restoring the terminal on drop —
//! including during a panic unwind), the redraw of the list view, and keypress
//! reading translated to a [`Control`]. It holds **no** domain logic: the pure core
//! (model, layout) has zero TTY/`ratatui` deps and this module
//! is the lone place they touch a terminal *and* the lone place `ratatui` appears.
//! It never `unwrap`/`expect`s — every fallible call maps to an [`io::Result`], and
//! the RAII guard always restores the terminal.
//!
//! `crossterm` is reached only through `ratatui::crossterm::`, so the backend and the
//! raw-mode/key calls are the one crate version `ratatui` itself resolved (no clash).

use std::ffi::OsStr;
use std::io::{self, Stdout};
use std::num::NonZeroU16;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use afkd_config::{KeyChord, KeyToken, Keymap, NamedKey, Scope};
use afkd_engine::logclock::{LogClock, StampTime};
// `CellWidth` is a trait: it must be in scope for `cell.cell_width()`. The buffer `Cell` is
// deliberately **not** imported — `ratatui::widgets::Cell` already owns that name below.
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
    self, card_icon, list_view, plan_header, Align, CapacityRanges, Column, ListView, Row, RowKind,
    COLUMN_ORDER, TREE_BODY_BAR, TREE_CONNECTOR_LAST, TREE_CONNECTOR_MID,
};
use crate::legend::{self, Hint};
use crate::logview::{log_view, LogView, Scrollbar};
use crate::model::{Badge, ConfirmVerb, DashboardModel, Pane, RunState, UiIntent, SEP};
use crate::notice::Verb;
use crate::palette::{Hue, Palette};
use crate::tracetree::NodeStatus;
use crate::treeview::{
    self, body_gutter, gutter, more_text, status_glyph, BodyKind, BodyRow, TreeRow, TreeView,
    TreeVisibleRow,
};

/// A control the user asked of the shell, handed back to the app.
///
/// `Quit` is returned to the app (ADR-0024 §0.2). `Intent` carries a pure
/// [`UiIntent`] (selection/filter) the caller applies to the model.
/// `StartSelected`/`StopSelected`/`RunSelected` are the per-service control requests
/// (`s`/`x`/`t`,
/// ADR-0026): the shell emits them **neutrally** (it knows no engine control type);
/// the app resolves the selected service name from the model and translates them to
/// an engine `ServiceControl`. `Continue` covers a redraw tick with no actionable key
/// (or a key that is inert in the current surface); `Redraw` is the terminal itself
/// changing shape — no key at all, but the frame on screen is stale.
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
    /// `t`: run the **selected** service — forces one run of any idle service, whatever
    /// its trigger kind. The app resolves the name + gates it (idle only) and sends the
    /// engine `ServiceControl::Run`. Neutral — no engine type reaches the shell; a `t`
    /// on a non-idle service is a gated no-op app-side.
    RunSelected,
    /// `Ctrl-R`: reload the config (ADR-0028 cold reload). The app rebuilds against the
    /// retained chokepoint, reconciles against the running set, and applies — neutral
    /// here (no config/engine type reaches the shell).
    Reload,
    /// `r`: restart the **selected** service (ADR-0028). The app stop-and-restarts a
    /// running service onto the current config, stop-and-drops an orphan, or starts a
    /// stopped one — neutral here (the app resolves the selected name + state).
    RestartSelected,
    /// The **force-emit** control, synthesized in dispatch (not by a key) when the confirm
    /// modal's `y` resolves a [`ConfirmVerb::Force`](crate::model::ConfirmVerb::Force)
    /// (ADR-0026). The app re-gates the captured `Stopping` targets and emits one
    /// `Command::Force` per survivor. The key that accepts the modal is [`ConfirmAccepted`].
    ForceConfirmed,
    /// The confirm modal's `y`: the user accepted the pending action. The app reads the
    /// captured verb (`take_confirm`), synthesizes the matching emit control ([`ForceConfirmed`]
    /// for a force, [`RunSelected`] for a run), and writes it. Only reachable while up.
    ConfirmAccepted,
    /// The confirm modal's `n`/`Esc`: the user declined. The app dismisses the modal
    /// (`cancel_confirm`); nothing reaches the wire.
    ConfirmCancelled,
    /// `+`: widen the **selected** service's queue lane by one. Neutral — no lane type
    /// reaches the shell: the app resolves the selected card's lane and the parallelism it is
    /// currently showing, and sends one absolute `Command::QueueParallelism`. A selection that
    /// names no lane (a lane-less service, a group header) is a gated no-op app-side.
    QueueWiden,
    /// `-`: narrow the **selected** service's queue lane by one — [`QueueWiden`]'s twin, on
    /// the same terms. Narrowing never stops an in-flight run; the lane simply admits nobody
    /// new until it is back under the new parallelism.
    ///
    /// [`QueueWiden`]: Control::QueueWiden
    QueueNarrow,
    /// A pure selection/filter intent the caller applies to the model.
    Intent(UiIntent),
    /// The terminal changed shape (`Event::Resize`): nothing to dispatch, but the frame
    /// on screen was laid out for the old geometry and is stale. The only [`Control`] that
    /// asks for paint without touching the model or the wire — so the repaint reflows the
    /// layout and nothing else (the held render clock carries through, timers stay put).
    Redraw,
    /// No actionable control this tick.
    Continue,
}

/// Whether a draining daemon refuses `control` — the [`Control`]-keyed face of the display
/// side's [`keys::REFUSED_WHILE_QUITTING`] table. The app's `top_command` gates on this
/// rather than on its own list, so the keys the footer hides while quitting are *exactly*
/// the ones dispatch turns away. A control with no key action behind it (`Quit`, the
/// confirm answers, `Intent`, `Redraw`, `Continue`) is never refused.
pub fn quitting_refuses(control: &Control) -> bool {
    control_action(control).is_some_and(keys::refused_while_quitting)
}

/// The keymap action a dispatchable [`Control`] is advertised as — the join between the
/// two sides. `ForceConfirmed` shares `service_stop`'s action: the footer advertises the
/// force gesture as the second press of that same key.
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
/// tracker trigger catching a unit panic, ADR-0024) marks that window with a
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
    /// The palette depth every render paints from, resolved once at
    /// [`enter`](Shell::enter): the depth the client's config asked for, flattened to
    /// [`Palette::Plain`] when the `NO_COLOR` convention suppresses colour. Colour is
    /// strictly **additive** over the bold/dim baseline — under [`Palette::Plain`] every
    /// render is byte-for-byte the no-color look, and the two coloured arms differ only
    /// in which hue the same cells carry.
    palette: Palette,
    /// The table's scroll/selection state. Synced each frame from the pure model's
    /// selection (via the layout's `selected`) — the model is the source of truth;
    /// this is ratatui's mirror so the `> ` cursor highlight and scrolling follow it.
    table_state: TableState,
    /// Session start, set once at [`enter`](Shell::enter). The heartbeat clock is anchored
    /// here so its floored-second buckets ([`heartbeat_bucket`](Self::heartbeat_bucket))
    /// have a fixed phase — a change-driven paint in between never shifts the phase the way
    /// an advance-to-`now` cursor would under tick jitter.
    anchor: Instant,
    /// The last floored-second bucket the shell painted in. On each [`draw`](Shell::draw)
    /// the shell advances this to the current bucket, and the drive loop's
    /// [`heartbeat_due`](Shell::heartbeat_due) fires once per new bucket so the `now`-fed
    /// cells (elapsed/uptime timers) tick at most once per wall-second when nothing else
    /// changed. The cadence decision lives here, in the lone effectful module; the model
    /// stays clock-free (it receives `now` as data).
    heartbeat_bucket: u64,
    /// The **civil** clock the peek/run-tree *ticking* TOOK is measured against (ADR-0068):
    /// a running node's live elapsed is `now_local() − node.at`, both local civil stamps.
    /// Sampled once per [`draw`](Shell::draw) through [`quantized_civil_clock`] and threaded
    /// into the pure builders as data, so they stay clock-free.
    /// Injected at [`enter`](Shell::enter) (production passes the real `SystemLogClock`), the
    /// same seam the log-line stamping reads.
    clock: Arc<dyn LogClock>,
    /// The **held**, heartbeat-quantized civil stamp of the frame currently on screen: the
    /// civil twin of the drive loop's held `render_now` (see [`render_clock`](Shell::render_clock)).
    /// It advances only when a new [`heartbeat_bucket`](Self::heartbeat_bucket) rolls, so a
    /// nav/event repaint between ticks re-renders fresh *content* against the same civil stamp
    /// and no peek/tree duration can jump sub-second — the two clock domains (monotonic
    /// `Instant` for the list columns, civil `StampTime` for the TOOK cells) tick in lockstep.
    /// Seeded at [`enter`](Shell::enter) from `clock`, so the draw path needs no `Option`.
    civil_now: StampTime,
    /// The lowered keymap that drives dispatch (keybindings slice 2) **and display**
    /// (slice 3): every keypress is looked up here for the active scope instead of matching
    /// a literal `KeyCode`, and every key glyph a footer/help overlay shows is derived from
    /// this same table through [`Keys`] — so what is advertised and what is obeyed can never
    /// disagree. Set once at [`enter`](Shell::enter) from the loaded
    /// [`Config`](afkd_config::Config); a config with no `keys { }` block yields
    /// [`Keymap::default`], so both stay byte-identical to the hardcoded tables. Held on
    /// `Shell` (like `palette`/`clock`) so every [`poll_control`](Shell::poll_control) call
    /// site stays unchanged.
    keymap: Keymap,
}

/// The list header's leading prefix for a **default-build** model: `afkd <version> · `,
/// where the version is the workspace package version resolved at compile time
/// (`env!("CARGO_PKG_VERSION")`, the same source the CLI `--version` reads). Production
/// now builds the prefix from the model's own `version` field (`afkd top` stamps the
/// daemon's wire version there); this const is the local-build baseline the render tests
/// assert against, so it stays byte-identical to what a default-version model renders.
#[cfg(test)]
const HEADER_PREFIX: &str = concat!("afkd ", env!("CARGO_PKG_VERSION"), " · ");

/// The recede [`render_popup`] lays over the **whole frame** before it paints a popup, so a
/// modal reads as modal: the dashboard behind it drops a weight step and the popup — painted
/// after, over a `Clear`ed rect — is the only thing left at full weight.
///
/// It is the `DIM` half of [`recede_style`], and deliberately **not** `recede_style` itself.
/// That helper is *per-cell and selection-aware*: its `DarkGray` fg is exactly the leg it
/// disables on the selection bar, where the muted fg sinks into
/// [`SELECTION_BG`](crate::palette::SELECTION_BG) and reads as a bold+dim muddle. A whole-frame
/// `set_style` is one rect and one style — it cannot pick a leg per cell, so reusing the helper
/// would apply that very leg to the bar, and would flatten the status hues (Green/Red/DarkGray) the
/// operator is reading *while* answering a confirm ("stop **which** services?" is answered by the
/// board behind). So the backdrop takes the shared `DIM` and none of the fg — the same recede
/// notion at frame granularity, not a second one. If it ever reads too weak, a `.fg()` off
/// [`Hue::Muted`] here is the one knob.
///
/// **Not gated on `color`.** `DIM` is an SGR attribute, not a colour, and `NO_COLOR` is where
/// the popup has the *fewest* other cues — gating it off there removes the only recede channel
/// available (the same reasoning [`recede_style`] records: wherever the fg is dropped, the
/// `DIM` still carries the signal). A terminal that ignores `DIM` degrades to today's render,
/// which is acceptable because the recede is reinforcement, not load-bearing: the popup keeps
/// its border, its `Clear`ed interior, and its captured keys.
const BACKDROP_RECEDE: Style = Style::new().add_modifier(Modifier::DIM);

/// The two body lines of the disconnected overlay (ADR-0060), drawn as a centered popup
/// while `afkd top` is detached and re-probing. The board behind it is frozen (the driver
/// pins the render clock), so the overlay is the one moving-looking element the operator
/// sees — it must be unmistakable that the screen is *not* connected. The second line
/// carries the "Reconnecting" the `cli` e2e asserts on (case-insensitively).
const DISCONNECTED_LINE: &str = "Lost connection to the daemon";
const RECONNECTING_LINE: &str = "Reconnecting…";

/// The fixed render widths of the list's non-flex columns, read **only** through
/// [`column_width`] so the `widths` array in [`render_list`] has one source. `Service` has no
/// fixed width: it is content-fit per-frame ([`service_col_width`]) down to its
/// [`SERVICE_COL_MIN`] floor, so the fixed columns hug the names rather than being shoved right
/// (ADR-0070 — the old Activity *sparkline* that used to be the sink is gone; unrelated to the
/// ADR-0030 `Last Activity` last-output-age column, which is a fixed-width cell here).
///
/// The `State` column width: the glyph + space + widest label — but the widest cell is no
/// longer a bare label. Five badges append an elapsed as `{label} {elapsed}` (ADR-0030): a
/// live `▶ Busy` run (its run age), a transitional `Starting`/`Stopping` and a poller's
/// pre-run `Queued`/`Checking` (each its dwell time). The widest composite at the
/// 3-digit-day ceiling is `■ Stopping 365d 23h` —
/// `■`(1), ` `(1), `Stopping`(8), ` `(1), `365d 23h`(8) = 19 (`Starting` is identical width,
/// and `◎ Checking 365d 23h` ties it, so the reserve is unchanged rather than merely still
/// sufficient) — which also clears the shorter `▶ Busy`/`▷ Queued` composites and the bare
/// labels. A `Constraint::Length`
/// cell truncates without an ellipsis, so [`state_cell_fits_its_column`] pins this against drift.
const STATE_COL_WIDTH: u16 = 19;
/// The `Trigger` column width. A **vocabulary-derived** reserve: it holds the widest described
/// cadence the app's `headless::trigger_label` can emit — `Monthly at 09:15` (16) — which
/// exactly saturates it, with the `"Trigger"` header (7) well under. The app builds that string
/// with no knowledge of this width, and a config-sourced duration (`every 100ms..500ms`) can
/// exceed any budget, so the [`Column::Trigger`] cell elides through `treeview::truncate_width`
/// rather than clipping mid-token the way a bare `Constraint::Length` does. Two guards hold the
/// reserve: [`trigger_cell_fits_its_column`] pins the saturation here, and the app-side
/// `trigger_label_names_every_registered_kind` — which imports this const — pins that no label
/// in the vocabulary exceeds it. So a future label one cell wider (a longer vendor noun) fails a
/// test rather than eliding in silence.
pub const TRIGGER_COL_WIDTH: u16 = 16;
/// The `Last Activity` column width (ADR-0030): the age since the service last emitted output.
/// The in-flight run's elapsed moved onto the `▶ Busy` badge (see [`STATE_COL_WIDTH`]), so this
/// cell is now a bare `{age}`, not the old folded composite. The widest content
/// (`365d 23h` = 8) fits well under the `"Last Activity"` header (13), which sets the floor.
/// A `Constraint::Length` cell truncates without an ellipsis, so
/// [`liveness_cell_fits_its_column`] pins this against drift; a >3-digit-day age clips like
/// every `Length` cell (unchanged precedent).
const LIVENESS_COL_WIDTH: u16 = 13;
/// The `Next Run` column width (ADR-0070, amended). A **format-derived**, stable reserve: it
/// holds the `"Next Run"` header (8 — ratatui does not auto-fit headers) and the widest two-unit
/// countdown the shared `format_elapsed` can emit (`365d 23h` = 8; the tier ceilings below it are
/// narrower — `59m 59s`/`23h 59m` = 7) — poller and scheduler render the identical bare token.
/// Header and widest value now **coincide**, so the reserve is exactly saturated, with no dead
/// cells taken off the content-fit `Service` column. A `Constraint::Length` cell truncates
/// without an ellipsis, so [`next_cell_fits_its_column`] pins this against drift — it asserts the
/// saturation too, so a future shape that adds one cell fails there instead of clipping silently.
/// A >3-digit-day countdown clips like every `Length` cell (the [`LIVENESS_COL_WIDTH`]
/// precedent), and is not reachable from any afkd schedule.
const NEXT_COL_WIDTH: u16 = 8;

/// The cell spacing between adjacent table columns ([`render_list`]'s
/// `Table::column_spacing`), applied to both the header row and every body row. Widened from 1
/// to 3 so adjacent headers/cells stop touching — the worst pair is `Last Activity`↔`Next Run`,
/// where the 13-wide `"Last Activity"` label fills its [`LIVENESS_COL_WIDTH`] cell exactly and
/// the `"Next Run"` header fills its own, leaving only the gutter between them. The fixed
/// cluster grows `COLUMN_SPACING * (n − 1)` cells; the content-fit `Service` column absorbs the
/// squeeze toward its [`SERVICE_COL_MIN`] floor ([`service_col_width`] derives its `gaps` term
/// from this same const, so the column layout stays in lockstep).
///
/// `pub(crate)` because the `Queues` section spends the identical gutter between its **own**
/// five columns ([`layout::QueueColumn`](crate::layout::QueueColumn)) — one const, so the two
/// tables' gutters cannot drift apart even though the section no longer rides this grid.
pub(crate) const COLUMN_SPACING: u16 = 3;

/// The info view's minimum body width before it opens a second column ([`render_info`]'s
/// grid). Below this the detail page stacks its panels in one column; at or above it a second
/// column opens with the fixed left/right section assignment. There is no longer a
/// content-aware collapse gate — each section is an independently-sized bordered panel, so a
/// long value ellipsizes **inside** its panel rather than forcing the whole page to one column.
const INFO_TWO_COL_MIN_WIDTH: u16 = 100;
/// The horizontal gutter between the info view's grid columns ([`render_info`]).
const INFO_COL_GUTTER: u16 = 2;

/// The idle-repaint cadence: how often the shell repaints when nothing else changed, so
/// the `now`-fed cells (elapsed/uptime timers) tick. A steady 1 s bucket
/// ([`heartbeat_bucket`](Shell::heartbeat_bucket)), read by
/// [`heartbeat_due`](Shell::heartbeat_due).
const HEARTBEAT_CADENCE: Duration = Duration::from_secs(1);

/// The `Service` name budget the narrow shed protects — the width the ladder *assumes* a real
/// row needs before it will keep one more fixed column. 22 cells: 2 of the grouped tree's
/// top-level lead-in (`layout::TREE_TOP_LEVEL_INDENT`, the widest of the two boards — the flat
/// overview flushes to column 0) + 2 for the wide status icon + 2 for the gap after it + a
/// 16-cell `ns::leaf`, i.e. today's widest real row (`  🔷  lunchbox::digest`, a grouped-board
/// row). Folded through [`column_reserve`] it puts the
/// [`visible_columns`] rungs at **90** (all five), **71** (no `Trigger`) and **60** (no
/// `Next Run`), below which only `Service`+`State` remain — and 90 is exactly the width
/// at which the five-column layout stops truncating that name today, so no terminal that
/// renders correctly now changes.
///
/// **Assumed, never measured**: the visible set is a pure function of the terminal width, so
/// adding a long-named service can never drop a column and a resize across a threshold flips
/// the set straight back (the deterministic shape [`treeview::tree_columns`]'s thresholds
/// have). Not to be confused with [`SERVICE_COL_MIN`], the *floor* the column may shrink to:
/// this is what the shed tries to leave it, and [`service_col_width`] still measures the real
/// content within whatever the chosen set leaves.
const SERVICE_COL_WANT: u16 = 22;

/// The order [`visible_columns`] sheds in on a narrow terminal — **static configuration before
/// the live clocks**. `Trigger` goes first: it is the cadence the `.conf` already states, it
/// does not change while afkd runs, and it is also the widest reserve of the three
/// ([`TRIGGER_COL_WIDTH`] 16 against [`LIVENESS_COL_WIDTH`] 13 and [`NEXT_COL_WIDTH`] 8), so
/// dropping it buys the most width per column shed. The two that outlive it are what the
/// dashboard is *open* for: `Next Run` is the countdown to the next run or check (ADR-0070 §3)
/// and `Last Activity` the age since the service last emitted (ADR-0030), which goes last as
/// the longest-lived live signal. Shedding any of them stays non-lossy — all three are shown in
/// full on the info view (`i`, ADR-0034). `Service` and `State` are absent by construction, the
/// same "`ST` is never shed" rule [`treeview::tree_columns`] states for the run tree's rail: the
/// identity and what it is doing are the irreducible core.
const SHED_ORDER: [Column; 3] = [Column::Trigger, Column::Next, Column::Liveness];

/// The render width a set of columns reserves: their fixed [`column_width`]s plus one
/// [`COLUMN_SPACING`] gap between each adjacent pair (n − 1 gaps). The content-fit `Service`
/// contributes nothing, so this is exactly what is *not* left for it. **The** place those two
/// consts are combined, so the shed ladder ([`visible_columns`]) and the `Service` sizing
/// ([`service_col_width`]) read one source and widening any column moves every threshold with
/// it. **Pure**.
fn column_reserve(cols: impl Iterator<Item = Column>) -> u16 {
    let (fixed, n) = cols.fold((0u16, 0u16), |(fixed, n), col| {
        (fixed + column_width(col).unwrap_or(0), n + 1)
    });
    fixed + COLUMN_SPACING * n.saturating_sub(1)
}

/// The list columns visible in the table at terminal width `term_w`, in [`COLUMN_ORDER`].
/// **The** definition of the column set: the header row, the `widths` array, and the body
/// cells ([`row_cell`]) are all projections of this one iterator, so they cannot drift apart.
///
/// On a narrow terminal it sheds whole columns along [`SHED_ORDER`] — `Trigger`, then
/// `Next Run`, then `Last Activity` — so the survivors keep their full named width instead of
/// every `Length` being crushed together (all of them carry the same solver strength, so an
/// over-constrained table clips the badge and the headers, not just the names). A column is
/// dropped while the set it belongs to would not leave `Service` its [`SERVICE_COL_WANT`]
/// budget — the thresholds are *derived* from [`column_reserve`], never written down.
/// `Service`/`State` are not in the ladder, so no rung can drop them; below ~30 cols the
/// ladder is exhausted and the table clips as it always did ("identity last", the
/// [`plan_header`] rule). **Pure** — unit-tested without a terminal.
fn visible_columns(term_w: u16) -> impl Iterator<Item = Column> {
    let mut shed = 0;
    while shed < SHED_ORDER.len() && term_w < column_reserve(kept_columns(shed)) + SERVICE_COL_WANT
    {
        shed += 1;
    }
    kept_columns(shed)
}

/// The set left in [`COLUMN_ORDER`] once the first `shed` of [`SHED_ORDER`] are dropped — the
/// ladder's state is "how many are dropped", so every rung is a pure function of that count
/// (the `plan_header` level walk, keyed on width). Named rather than a local closure so a test
/// can fold the *same* set [`visible_columns`] weighs and derive a rung instead of writing the
/// number down ([`shed_rung`]). **Pure**.
fn kept_columns(shed: usize) -> impl Iterator<Item = Column> {
    COLUMN_ORDER
        .into_iter()
        .filter(move |c| !SHED_ORDER[..shed].contains(c))
}

/// The list table's visible column count at `term_w` — a test helper pinning the shed ladder
/// (the render itself iterates [`visible_columns`] directly).
#[cfg(test)]
fn column_count(term_w: u16) -> u16 {
    visible_columns(term_w).count() as u16
}

/// The ladder rung at which the set with the first `shed` of [`SHED_ORDER`] dropped **first
/// fits**: the narrowest terminal `visible_columns` leaves that set at. Exactly the arithmetic
/// its `while` condition tests, over the same [`kept_columns`] fold — one source, so a guard
/// naming a rung cannot drift from the ladder that produces it, and widening any column moves
/// every guard with it. `shed_rung(0)` is [`stretch_floor`] by construction. A test helper:
/// production has no use for a rung by index, it walks the ladder by width.
#[cfg(test)]
fn shed_rung(shed: usize) -> u16 {
    column_reserve(kept_columns(shed)) + SERVICE_COL_WANT
}

/// The reserved render width of one column, or `None` for `Service` — the content-fit column,
/// whose width is computed per-frame by [`service_col_width`] (ADR-0070). The named
/// `*_COL_WIDTH` consts land here **once**, so [`render_list`]'s `Constraint`s (via
/// [`column_constraint`]) read one source. **Pure**.
fn column_width(col: Column) -> Option<u16> {
    match col {
        Column::State => Some(STATE_COL_WIDTH),
        Column::Service => None,
        Column::Trigger => Some(TRIGGER_COL_WIDTH),
        Column::Liveness => Some(LIVENESS_COL_WIDTH),
        Column::Next => Some(NEXT_COL_WIDTH),
    }
}

/// The width at or above which the table **stretches** to fill the terminal: the ladder's top
/// rung, where [`visible_columns`] first keeps all five columns ([`column_reserve`] over
/// [`COLUMN_ORDER`] plus the [`SERVICE_COL_WANT`] name budget — 90 today). *Derived*, never
/// written down, so widening any column moves the floor with it, and it is exactly the rung the
/// shed ladder already stops at: every shed rung is strictly below it, so nothing about the
/// narrow end changes (ADR-0070's 2026-09-09 amendment). A fn rather than a const because
/// [`column_reserve`] folds an iterator. **Pure**.
fn stretch_floor() -> u16 {
    column_reserve(COLUMN_ORDER.into_iter()) + SERVICE_COL_WANT
}

/// The spare cells the table has to spend at terminal width `term_w` — **the** definition of
/// "slack", zero at and below [`stretch_floor`]. A pure function of the terminal width and of
/// nothing else: no row, no name, no lane feeds it, which is what keeps a stretched column from
/// floating as services come and go. **Pure**.
fn list_slack(term_w: u16) -> u16 {
    term_w.saturating_sub(stretch_floor())
}

/// The share of the slack the `Trigger` column takes: a quarter, with `Service` — the identity
/// column, and the one that runs out of room first — taking the rest.
const TRIGGER_SLACK_SHARE: u16 = 4;

/// The cap on the `Trigger` column's growth: it never stretches past **double** its named
/// [`TRIGGER_COL_WIDTH`] reserve. Format-derived in the same style as the const it caps — past
/// 32 cells nothing `headless::trigger_label` can emit uses another cell, including a
/// config-sourced `every 100ms..500ms` range — so every further cell is better spent on the
/// identity column. The cap also bounds by a constant the one cost of a width-pure `Service`:
/// a name too long for the column renders whole at most this many terminal columns later than
/// it did when the column was content-fit at every width.
const TRIGGER_STRETCH_MAX: u16 = TRIGGER_COL_WIDTH;

/// The `Trigger` column's render width at terminal width `term_w`: its named reserve plus its
/// share of the slack, capped. **The** definition — read by [`column_constraint`] *and* by
/// [`row_cell`]'s eliding budget, so the cell can never elide against a width the column did
/// not get. **Pure**.
fn trigger_col_width(term_w: u16) -> u16 {
    TRIGGER_COL_WIDTH + (list_slack(term_w) / TRIGGER_SLACK_SHARE).min(TRIGGER_STRETCH_MAX)
}

/// The **reserved** render width of one column at `term_w`, or `None` for the content-fit
/// `Service` — [`column_width`] for the three format-saturated columns (`State`, `Last
/// Activity`, `Next Run`: their widest value equals their header, so a cell added to them is
/// dead), and the stretched [`trigger_col_width`] for `Trigger`. [`column_width`] itself stays
/// the one home of the named `*_COL_WIDTH` consts — this is the *rendered* width, which above
/// the floor is more than the reserve. **Pure**.
fn reserved_col_width(col: Column, term_w: u16) -> Option<u16> {
    match col {
        Column::Trigger => Some(trigger_col_width(term_w)),
        _ => column_width(col),
    }
}

/// **The** on-screen width of one column at terminal width `term_w`, given the precomputed
/// `Service` `content` width: [`reserved_col_width`] for every reserved column and
/// [`service_col_width`] for `Service`. One fn, so the header labels, the width `Constraint`s
/// and the body cells' own budgets are three projections of one number. At or above
/// [`stretch_floor`] these sum with the [`COLUMN_SPACING`] gutters to exactly `term_w`. **Pure**.
fn column_render_width(col: Column, content: u16, term_w: u16) -> u16 {
    reserved_col_width(col, term_w).unwrap_or_else(|| service_col_width(content, term_w))
}

/// The `ratatui` `Constraint` for one column: a `Length` of its [`column_render_width`]. Below
/// [`stretch_floor`] that is the named reserve for every fixed column and the content-fit
/// `Service` width, and the un-consumed remainder parks on the right edge under the table's
/// `Flex::Start`; at or above the floor the remainder is **consumed** instead — `Trigger` takes
/// a capped quarter and `Service` the rest, so the row saturates the terminal (ADR-0070 §6, as
/// amended). The lone `ratatui`-typed member of the column family, hence shell-side (ADR-0024).
fn column_constraint(col: Column, content: u16, term_w: u16) -> Constraint {
    Constraint::Length(column_render_width(col, content, term_w))
}

/// The `ratatui` `Alignment` for one column — the width's twin: [`column_constraint`] maps
/// [`column_width`], this maps [`Column::align`]. The second `ratatui`-typed member of the
/// column family, hence shell-side (ADR-0024); the axis itself is vendor-blind.
fn column_alignment(col: Column) -> Alignment {
    match col.align() {
        Align::Left => Alignment::Left,
        Align::Right => Alignment::Right,
    }
}

/// One `col`-aligned table cell from its content `line` — **the** place the column-header row
/// and every body cell ([`row_cell`], [`badge_cell`]) resolve their edge, so the two surfaces
/// can never flush opposite ways and no arm hand-spells an `Alignment`. A `Cell::style` applied
/// afterwards (the recede/badge tints) cascades over the cell rect and leaves the line's own
/// alignment alone.
fn aligned_cell<'a>(line: Line<'a>, col: Column) -> Cell<'a> {
    Cell::from(line.alignment(column_alignment(col)))
}

/// The display width of the table's **content region** at terminal width `term_w` — the whole
/// span that the fixed columns, their inter-column gaps, and the flex `Service` column together
/// fill (so its right edge is the terminal's right edge, exactly where the run tree flushes its
/// rail). Selection is carried entirely by the per-row background bar ([`row_style`]), so no
/// highlight gutter is carved off the left: the content region is now the full terminal width and
/// the `Service` column starts at column 0. The activity peek budgets its full-width line against
/// this and the shell overpaints the line into a rect of this width, so the peek's right-flushed
/// `ST` lands on the last content column. **Pure** — unit-tested without a terminal.
fn list_content_width(term_w: u16) -> usize {
    term_w as usize
}

/// The content floor for the `Service` column ([`service_col_width`]'s clamp). It must hold
/// the `"Service"` header label (7 cells) plus one cell of breathing room: ratatui `Table`
/// does **not** auto-fit headers, so a narrower column clips the header even with no rows.
/// `Service` sizes to its widest visible name above this floor (up to the available width, so
/// a long name still truncates only when the terminal genuinely can't hold it); a narrow one
/// squeezes it toward this floor.
const SERVICE_COL_MIN: u16 = 8;

/// The content width of one row's `Service` cell — the cells [`row_cell`] draws in the
/// `Service` column, so [`service_col_width`] sizes the column to exactly what renders.
/// **Mirrors `row_cell`'s `Service` arm** (the one drift surface): a `Service` row carries its
/// composed `service` string raw — the reconcile marker, emitted by [`layout::service_row`] only
/// on an orphan/stale row, is baked into it, so measuring `row.service` already accounts for
/// whatever that row carries (nothing extra when unmarked); a `Group`
/// header and an **empty** `Peek` likewise carry `row.service` raw; a **real** `Peek` empties
/// its Service cell (its rail overpaints past the column, [`render_peek_rails`]) so its long
/// trace text must **not** inflate the column — it counts as zero. The `Queues` header and a
/// lane row count as zero for the same reason: the section is its **own** table, laid from
/// column 0 and overpainted whole ([`render_queue_rows`]), so its `Service` cell is empty —
/// and a lane name is not a service name, with no business sizing the column every service row
/// shares. It sizes nothing **in the list**: the only column a lane name reaches is the
/// section's own `Queue` one, folded over the section's own lanes and the width the shell
/// stamps ([`layout::queue_cols`](crate::layout::queue_cols)). The section's blank separator
/// measures its empty cell — 0 — so the column never reflows for it.
/// The span splits that arm
/// draws ([`service_prefix_spans`], [`dim_separator_spans`]) are **colour-only**: every one of
/// them is a byte partition that concatenates back to `row.service`, so measuring the string
/// still measures exactly the spans that render. **Pure**.
///
/// `pub(crate)` so [`layout::list_view`](crate::layout::list_view) can fold the same width over
/// the **fully-expanded** row set (one drift surface — the measurement matches what renders).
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

/// The `Service` column's width at terminal width `term_w`, given the precomputed `content`
/// width — the widest Service-cell content over the **fully-expanded** row set (indent +
/// reconcile marker included, via [`service_cell_content_width`]), folded once by
/// [`layout::list_view`](crate::layout::list_view) and stamped on the view. `avail` is the width
/// left for `Service` once the columns **visible at `term_w`** and their inter-column gaps are
/// subtracted from the table's content region; the arithmetic reproduces ratatui's own column
/// layout exactly — `list_content_width` is the post-gutter region, [`column_reserve`] is what
/// the other columns and gaps consume — and it is folded over the *same* width-keyed
/// [`visible_columns`] the table lays out, so a `Length` here never clips a fixed column.
///
/// Two regimes, split at [`stretch_floor`]:
///
/// - **Below it** (every shed rung) the column is **content-fit**, clamped to
///   `[SERVICE_COL_MIN, avail]`. Measuring over the expanded set (not the collapse-filtered
///   visible rows) makes it collapse-independent: a folded group's members — often the longest
///   names — still count, so an expand/collapse never reflows the table. When the content fits,
///   the un-consumed remainder parks on the right under `Flex::Start`; when it doesn't, it
///   floors at `avail` and fills the row. That holds all the way down to 30 cols — the width at
///   which the last rung's reserve (22) plus the [`SERVICE_COL_MIN`] floor (8) exactly saturates
///   the terminal. Below 30 the floor wins over `avail`, the table is over-constrained and every
///   `Length` cell clips together — "identity last", as [`plan_header`] does; there is no
///   further fallback.
/// - **At and above it** the column is the **flex sink** again (ADR-0070 §6 as amended
///   2026-09-09): it takes the whole remainder `Trigger`'s capped share of the slack leaves, so
///   the table's right edge is the terminal's. `content` is deliberately **ignored** there —
///   the width is a pure function of `term_w`, so no column moves as a service is added,
///   renamed, filtered or collapsed. The content-fit fold above therefore governs the shed
///   rungs alone.
///
/// **Pure** — unit-tested without a terminal.
fn service_col_width(content: u16, term_w: u16) -> u16 {
    // Derived from the visible set at this width so it can't drift from the actual columns.
    let avail =
        (list_content_width(term_w) as u16).saturating_sub(column_reserve(visible_columns(term_w)));
    if term_w < stretch_floor() {
        return content.clamp(SERVICE_COL_MIN, avail.max(SERVICE_COL_MIN));
    }
    // At and above the floor the column is the **remainder**: everything `avail` leaves once
    // `Trigger` has taken its share of the slack. Computing it as the leftover — rather than as
    // `SERVICE_COL_WANT` plus a second share — is what makes the exact fill arithmetic instead
    // of a rounding argument: `column_reserve + trigger_stretch + service == avail + reserve ==
    // term_w`. No underflow: above the floor `avail >= SERVICE_COL_WANT` (22) while the trigger
    // stretch is at most a quarter of `avail - 22`.
    avail - (trigger_col_width(term_w) - TRIGGER_COL_WIDTH)
}

impl Shell {
    /// Enter raw mode and the alternate screen, restoring on drop. `clock` is the civil
    /// clock the run-tree's ticking TOOK is measured against (production passes the real
    /// `SystemLogClock`). `keymap` is the lowered keymap dispatch reads (keybindings slice
    /// 2); production passes the loaded config's, or the default when no config loaded.
    /// `requested` is the palette depth the client's own config asked for
    /// (`top { color … }`, already resolved to a decided depth by the caller); the
    /// `NO_COLOR` convention still overrides it here, so the precedence `NO_COLOR` →
    /// `top { color }` → [`Palette::Ansi`] is enforced in this one place.
    pub fn enter(clock: Arc<dyn LogClock>, keymap: Keymap, requested: Palette) -> io::Result<Self> {
        // Install the panic hook before raw mode, so even a panic during `Terminal`
        // construction below restores the terminal and prints visibly.
        let panic_guard = PanicGuard::install();
        let guard = TermGuard::enter()?;
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self {
            terminal,
            _guard: guard,
            _panic_guard: panic_guard,
            palette: session_depth(requested),
            table_state: TableState::default(),
            anchor: Instant::now(),
            heartbeat_bucket: 0,
            // Seed the held civil stamp before the clock moves into the struct: the first
            // `draw` sits in bucket 0 (nothing painted yet), so it holds this enter-time
            // stamp — sub-second stale and in the same bucket, i.e. already correct.
            civil_now: clock.now_local(),
            clock,
            keymap,
        })
    }

    /// Redraw the current view for `model`, measuring uptime/elapsed against
    /// `now`. In the **list** view the header and footer are pinned and the table
    /// flexes (ADR-0025 flex+pin); in the **log** view (ADR-0027) the title and footer
    /// are pinned and the log lines + scrollbar flex. `model` is `&mut` so the log
    /// view can stamp its measured viewport height back onto the model — the pure
    /// scroll math clamps against it (the same data hand-off `now` is).
    pub fn draw(&mut self, model: &mut DashboardModel, now: Instant) -> io::Result<()> {
        // Advance the held civil stamp **before** re-sampling the bucket below: `heartbeat_bucket`
        // still describes the frame on screen here, which is the only signal that says whether a
        // new bucket rolled. (Same ordering footgun `render_clock` warns about — moved after the
        // re-sample, `bucket_due` is permanently false and the peek/tree TOOK freezes forever.)
        self.civil_now = quantized_civil_clock(
            self.anchor,
            now,
            self.heartbeat_bucket,
            self.civil_now,
            self.clock.now_local(),
            HEARTBEAT_CADENCE,
        );
        // Advance the heartbeat bucket to `now`'s floored-second slot: the drive loop's
        // `heartbeat_due` fires once per new bucket to force an idle repaint, so the
        // `now`-fed cells (elapsed/uptime timers) tick. The cadence decision lives here in
        // the lone effectful module; the model stays clock-free.
        self.heartbeat_bucket = sample_bucket(self.anchor, now, HEARTBEAT_CADENCE);
        let civil = self.civil_now;
        if model.is_info_view() {
            return self.draw_info(model, now, civil);
        }
        if model.is_run_view() {
            return self.draw_split(model, now, civil);
        }
        self.draw_list(model, now, civil)
    }

    /// Whether the 1 Hz idle heartbeat is due at `now`: a new floored-second bucket has
    /// begun since the last paint. The drive loop reads this to paint at most once per
    /// wall-second when nothing else changed, so the `now`-fed cells (elapsed/uptime
    /// timers) tick. Trivial effect-free glue over the tested [`bucket_due`]; touches no
    /// terminal (the shell stays the lone effectful module).
    pub fn heartbeat_due(&self, now: Instant) -> bool {
        bucket_due(self.anchor, now, self.heartbeat_bucket, HEARTBEAT_CADENCE)
    }

    /// The instant the live loop should feed to [`draw`](Self::draw): a 1 Hz-quantized render
    /// clock that advances only when a new heartbeat bucket begins, holding `render_now` (the
    /// bucket instant of the frame currently on screen) between ticks. Nav/event redraws thus
    /// repaint fresh *content* but read the held instant for every `now`-fed cell, so the
    /// elapsed/age/uptime/Next timers tick at exactly 1 Hz instead of racing per keypress. The
    /// live generalization of `await_reconnect`'s `frozen` pin: pinned *between* ticks here,
    /// released each second. Must be called **before** `draw`, mirroring
    /// [`heartbeat_due`](Self::heartbeat_due): `heartbeat_bucket` reflects the on-screen frame,
    /// so calling after `draw` would compare against the just-stamped bucket and never advance.
    pub fn render_clock(&self, render_now: Instant, now: Instant) -> Instant {
        quantized_render_clock(
            self.anchor,
            now,
            self.heartbeat_bucket,
            render_now,
            HEARTBEAT_CADENCE,
        )
    }

    /// Render the **list** view (the default, and the log/info fallback). `Service` is the
    /// lone column with no named reserve (ADR-0070): ratatui lays out the fixed columns and
    /// `Service` takes what is left — its measured content below [`stretch_floor`], the whole
    /// remainder at and above it. The layout still owns the vertical flex/pin.
    fn draw_list(
        &mut self,
        model: &mut DashboardModel,
        now: Instant,
        civil: StampTime,
    ) -> io::Result<()> {
        let size = self.terminal.size()?;
        let term_w = size.width;
        // Stamp the full list content width before laying out, so the activity-peek renderer
        // budgets each full-width line against the region the overpaint fills (mirrors
        // `draw_split`'s `set_log_content_width`). Pure column math, so the budget and the drawn
        // width agree and the right-flushed rail lands on the last content column.
        model.set_list_content_width(list_content_width(term_w));
        // Stamp the civil clock too, so the activity-peek rail measures a running node's ticking
        // TOOK against the **held, heartbeat-quantized** stamp `draw` sampled — the civil twin of
        // the quantized `now`, so a nav repaint inside a bucket moves no peek duration either.
        // Threaded in as data — the pure core stays clock-free.
        model.set_civil_now(civil);
        let keys = Keys::from(&self.keymap);
        let view = list_view(model, now, keys);
        // The run state drives the header dot accent (color path only).
        let run_state = model.run_state;
        let palette = self.palette;
        // Sync ratatui's TableState selection from the model's selection (the layout
        // already clamped it to the visible set) — model stays the source of truth.
        self.table_state.select(view.selected);
        let table_state = &mut self.table_state;
        let overlay: &DashboardModel = model;
        self.terminal.draw(|frame| {
            render_list(frame, &view, table_state, run_state, palette);
            finish_frame(frame, overlay, palette, keys);
        })?;
        Ok(())
    }

    /// Redraw the combined **run view** (ADR-0071): a pinned list-row header over exactly one
    /// full-screen pane — the log or the tree, whichever [`Pane`] is focused (ADR-0076). The
    /// pane geometries come from the terminal size through the pure [`split_geometry`]; each
    /// pane's viewport height + the log content width are stamped onto the model (so both
    /// scroll clamps / the physical-row eviction stay right) **before** the pure builders read
    /// them — both panes' views are built every frame, even the hidden one. The civil clock
    /// arrives **held and heartbeat-quantized** from [`draw`](Self::draw) and is threaded
    /// into both builders and the header — the civil twin of the quantized
    /// render-clock hand-off, so nav keypresses never advance a timer. Falls back to the
    /// list if the service vanished (a stable seed never lets that happen).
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

        // The three bands' geometry, computed once from the terminal size (which equals
        // `frame.area()`, so the viewport stamps here match what `render_split` draws). The
        // shown pane owns the whole body; the hidden pane's viewport naturally stamps 0.
        let geom = split_geometry(Rect::new(0, 0, size.width, size.height), footer_h, focus);
        model.set_tree_viewport(geom.tree_body_h);
        model.set_log_viewport(geom.log_body_h);
        // The physical-row eviction math in `apply_log` needs the log content width (ADR-0042).
        model.set_log_content_width(geom.log_content_w);
        // The held civil clock, threaded into both builders + the header row (the tree's ticking
        // TOOK and the header's liveness/elapsed cells all measure against it).
        model.set_civil_now(civil);

        // Build both panes' neutral views + the shared list-row header. `tree_card()` resolves
        // the run service regardless of which pane is focused, so both build for one service.
        let Some(tree) = treeview::tree_view(model, geom.tree_body_h, civil, geom.tree_content_w)
        else {
            return self.draw_list(model, now, civil);
        };
        let Some(log) = log_view(model, now, geom.log_body_h, geom.log_content_w) else {
            return self.draw_list(model, now, civil);
        };
        let Some(card) = model.tree_card() else {
            return self.draw_list(model, now, civil);
        };
        // The header is the run service's list row through the SHARED `service_row` seam
        // (empty connector — a header sits at column 0, not under a group), so it can never
        // drift from the list row it mirrors (the header↔list parity guarantee). It keeps the
        // QUALIFIED name: no group header sits above it, and the split view's pane titles are
        // fixed `Trace`/`Log · …` labels, so this row is the only thing naming the service —
        // a leaf alone would leave two namespaces sharing it indistinguishable.
        let header_row = layout::service_row(model, card, "", layout::NameStyle::Qualified, now);
        // Keyed on the terminal width, not the header band's — they are the same number (the
        // band is `bands[0]` of a vertical split), which is what makes the header shed exactly
        // the columns the list sheds at that width.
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

    /// Redraw the per-service info/detail view (ADR-0030). A static detail page — no
    /// viewport stamping or scrollbar geometry, unlike [`draw_split`](Self::draw_split).
    /// If the detailed service vanished (cannot happen with a stable seed) it falls back
    /// to the list rather than drawing nothing, exactly as `draw_split` does.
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

    /// Poll for a key for up to `timeout`, translating it to a [`Control`]. The surface
    /// flags all come from the model (`is_confirming`/`is_help_open`/`is_filter_typing`/
    /// `is_log_view`/`is_info_view`/`is_tree_view`, and `on_queue_row` from
    /// `selected_queue().is_some()`) — the single source of truth for which surface owns the
    /// keys; the shell holds no parallel flag. The **confirm
    /// modal** (`is_confirm`) takes precedence over every other surface, then the capturing
    /// help overlay (`is_help`). `/` begins filter typing; while typing, characters feed the
    /// filter and Enter confirms / Esc cancels. With no key (or a not-yet-wired one) it
    /// returns [`Control::Continue`]; a terminal resize returns [`Control::Redraw`]. The
    /// classification itself lives in the pure [`translate_event`] — this holds only the
    /// effects (`event::poll`, `event::read`).
    #[allow(clippy::too_many_arguments)]
    pub fn poll_control(
        &mut self,
        timeout: Duration,
        is_confirm: bool,
        is_help: bool,
        is_typing: bool,
        is_log: bool,
        is_info: bool,
        is_tree: bool,
        on_queue_row: bool,
    ) -> io::Result<Control> {
        if !event::poll(timeout)? {
            return Ok(Control::Continue);
        }
        Ok(translate_event(
            &self.keymap,
            is_confirm,
            is_help,
            is_typing,
            is_log,
            is_info,
            is_tree,
            on_queue_row,
            event::read()?,
        ))
    }
}

/// Whether ANSI color is suppressed by the `NO_COLOR` convention (no-color.org): color
/// is disabled iff the variable is **present and non-empty**; unset or empty leaves it
/// on. **Pure** — it takes the value as data (so `enter` reads the env, this stays
/// unit-testable without touching the process environment).
fn no_color_disables(var: Option<&OsStr>) -> bool {
    matches!(var, Some(v) if !v.is_empty())
}

/// The depth a session actually paints at: the `requested` one, unless `NO_COLOR`
/// suppresses colour — in which case **every** requested depth flattens to
/// [`Palette::Plain`]. **Pure** (the env value arrives as data), so the precedence
/// `NO_COLOR` → `top { color }` → [`Palette::Ansi`] is unit-testable without a terminal.
fn resolve_depth(requested: Palette, no_color: bool) -> Palette {
    if no_color {
        Palette::Plain
    } else {
        requested
    }
}

/// The depth to paint this session at. `run -i` already owns an interactive
/// alternate-screen terminal, so the only gate is [`no_color_disables`]; resolved once
/// at [`Shell::enter`]. `var_os` keeps a non-UTF8 `NO_COLOR` counting as "present".
fn session_depth(requested: Palette) -> Palette {
    resolve_depth(
        requested,
        no_color_disables(std::env::var_os("NO_COLOR").as_deref()),
    )
}

/// The accent style for a badge's `state` cell. The bold/dim **baseline** is applied
/// unconditionally (`crashed` and `busy` bold; `stopped` and `queued` dim) so the no-color render
/// still carries the signal. When `color`, the palette fg is layered on **additively**
/// (the modifier stays): `starting`/`stopping` are yellow (transitional/caution), `busy` is
/// the one accent, `queued`/`checking` are the accent's **pre-run step** — the work exists,
/// nothing is running — which the palette spells per depth: at `ansi` that is `busy`'s own cyan
/// (sixteen colours hold no darker one), so the **dim** alone tells the tier apart, and at
/// `truecolor` it is a darker blue of its own with the same dim kept over it. Either way `busy`
/// stays the only thing that shouts, and under `NO_COLOR` the dim carries it alone, as
/// `stopped`'s does. `crashed` is red, and the two resting states recede in two
/// shades: `idle` is light gray (on, at rest) and `stopped` is a darker gray (off) — distinct
/// side by side.
/// All `Color` decisions live here, never on the neutral `Row`.
///
/// `selected` is read for the `stopped` de-emphasis alone ([`stopped_recede`], the one source
/// [`row_line_style`] reads too, so the badge can never stay gray on a bar the rest of the row
/// has left): under the cursor the whole stopped row lifts to full weight, so this cell adds
/// nothing. Every other arm ignores the flag — `crashed`'s red and `busy`'s cyan are status
/// hues, and selection changes weight, never a hue (the rule [`status_style`] already states).
fn badge_style(badge: Badge, selected: bool, palette: Palette) -> Style {
    // The one cell that patches over the row's line style, so it reads the same predicate: a
    // selected stopped row is not receded, here or on its line.
    if matches!(badge, Badge::Stopped) && !stopped_recede(badge, selected) {
        return Style::default();
    }
    let base = match badge {
        // `crashed` is the alarm, `busy` the one transient worth catching — bold so both
        // read even with color off.
        Badge::Crashed | Badge::Busy => Style::default().add_modifier(Modifier::BOLD),
        // A voluntarily `stopped` service reads dimmed — and so do the two pre-run states,
        // which is what keeps their cyan from competing with the `busy` they sit beside.
        Badge::Stopped | Badge::Queued | Badge::Checking => {
            Style::default().add_modifier(Modifier::DIM)
        }
        _ => Style::default(),
    };
    if !palette.on() {
        return base;
    }
    let role = match badge {
        // The arming/draining states pop in caution — transitional against the dimmed table
        // (a wedged `Stopping {elapsed}` in yellow flags a stuck drain).
        Badge::Starting | Badge::Stopping => Hue::Caution,
        // `busy` is the lone accent — it reads "in progress", not a health verdict.
        Badge::Busy => Hue::Accent,
        // A `queued` run and a `checking` beat are the same family (each is about to be
        // that work, or looking for it), one step back from it: their own role, which the
        // palette spells as the accent itself at `ansi` — nothing darker exists there, so
        // the DIM the baseline above applied is the whole separation — and as a darker step
        // of the accent at `truecolor`, where the tier stops resting on an attribute a
        // terminal may drop.
        Badge::Queued | Badge::Checking => Hue::AccentDim,
        Badge::Crashed => Hue::Alarm,
        // The two resting states recede in two named shades so they read below the
        // active/transitional badges yet stay distinct on vs off. Where a theme collapses
        // ANSI 7/8 into one gray, `top { color truecolor }` spells both as explicit
        // triples instead ([`crate::palette`]'s RGB arm).
        Badge::Idle => Hue::Idle,
        Badge::Stopped => Hue::Muted,
    };
    palette.hue(role).map_or(base, |c| base.fg(c))
}

/// The `State`-cell for a `badge`: its glyph + label, styled by [`badge_style`]. Shared by a
/// service row and a **crashed** group header (which renders [`Badge::Crashed`]), so the two
/// state cells can never drift (ADR-0064). Owns its strings (`glyph().to_string()`; `label()`
/// is `'static`), so the cell borrows nothing from the row.
///
/// When `elapsed` is `Some` (ADR-0030), it appends to the label as `{label} {elapsed}` — the
/// signal reads next to its badge instead of at the far-right `Last Activity` cell. The whole
/// label inherits the badge's own accent ([`badge_style`], unchanged), so the elapsed carries
/// the same tint; `selected` is passed straight through, read there for the stopped row's
/// selection lift alone. The caller passes a `Some` for a live `▶ Busy` run (its run age) and a
/// transitional `Starting`/`Stopping` (its dwell time); every other state is passed `None` and
/// grows no composite label.
fn badge_cell(
    badge: Badge,
    elapsed: Option<&str>,
    selected: bool,
    palette: Palette,
) -> Cell<'static> {
    // Definitionally the `State` cell (ADR-0064 single-sources it across a service row and a
    // crashed group header), so it names its own column rather than taking an edge parameter
    // with one possible value: the glyph stays flush at the column's left edge.
    aligned_cell(Line::from(badge_state_text(badge, elapsed)), Column::State)
        .style(badge_style(badge, selected, palette))
}

/// The exact text a `State` cell renders — `"{glyph} {label}"`, with the elapsed appended
/// as `{label} {elapsed}` whenever the caller supplies one ([`badge_cell`]). Factored out so the
/// [`state_cell_fits_its_column`](tests::state_cell_fits_its_column) width-pin measures the same
/// string the cell paints, not a re-typed copy of the composition.
fn badge_state_text(badge: Badge, elapsed: Option<&str>) -> String {
    match elapsed {
        Some(e) => format!("{} {} {e}", badge.glyph(), badge.label()),
        None => format!("{} {}", badge.glyph(), badge.label()),
    }
}

/// The accent style for the header status dot, by run state (the palette's header
/// element). Plain when `color` is off — the dot **glyph** alone carries the state, as
/// today — so the no-color title is unchanged.
///
/// A drain is a drain: the quitting accent is [`Badge::Stopping`]'s own style, asked for
/// rather than hand-copied, so re-hueing the badge moves the header with it (the
/// single-source discipline [`recede_style`] and [`status_cell`] follow). The header's quit
/// glyph is sourced from the same badge in `list_view`.
fn header_accent_style(run_state: RunState, palette: Palette) -> Style {
    match run_state {
        // Plain under `NO_COLOR` on both arms: `badge_style` already degrades to a bare
        // `Style::default()` for `Stopping`, matching the running arm's contract. `selected`
        // is `false`: the header never sits on a selection bar (and `Stopping` ignores it).
        RunState::Quitting { .. } => badge_style(Badge::Stopping, false, palette),
        RunState::Running => palette
            .hue(Hue::Ok)
            .map_or_else(Style::default, |c| Style::default().fg(c)),
    }
}

/// How far that accent reaches past the dot, into the header's left rest
/// (` <state> <elapsed> …`). A **total** match, because "which states paint their whole
/// segment" is a decision every future [`RunState`] has to answer:
///
/// - `Quitting` tints the whole segment — glyph, word, elapsed and the ` (<n> busy)` drain
///   suffix read as one coloured run, the way the `Stopping` badge colours its whole cell.
/// - `Running` stays deliberately calm: a green dot with plain text. Painting a healthy
///   header green every tick would be noise, so the accent stops at the glyph.
///
/// Style only — the drawn strings are untouched, so `plan_header`'s pad math still describes
/// the row the shell paints.
fn header_rest_style(run_state: RunState, palette: Palette) -> Style {
    match run_state {
        RunState::Quitting { .. } => header_accent_style(run_state, palette),
        RunState::Running => Style::default(),
    }
}

/// The style for the header's `top <version>` skew segment: **dim** when `color` is on,
/// plain when off. afkd patch-bumps on every commit, so a skewed client is the normal
/// steady state, not an alarm — the segment stays dim (never a status fg), and degrades
/// under `NO_COLOR` to plain legible text like the rest of the header.
fn skew_style(palette: Palette) -> Style {
    if !palette.on() {
        return Style::default();
    }
    Style::default().add_modifier(Modifier::DIM)
}

/// Render one wrapped footer row of [`Hint`]s into a styled `Line`, joining with the same
/// [`legend::gap`] rule the wrapper uses (two spaces between `Key`/`Note` neighbours, glued
/// around a `Bare`), so the rendered row is byte-identical to the old flat string **minus
/// the brackets**. Shared by all four footers — the list, log, info, and tree — with `base`
/// the calm DIM legend baseline.
///
/// The `Key`'s `keys` span is **whitened structurally** — [`Hue::Bright`] (DIM
/// dropped, so the key pops over the dim label) under `color`, `base + BOLD` under
/// `NO_COLOR` (the degraded distinction; brackets were the sole `NO_COLOR` marker before).
/// A `Note`/`Bare` renders in `base` (never whitened), so the key-vs-legend distinction
/// survives on colour alone.
///
/// A key the selection **cannot take right now** ([`Hint::Key::live`] `false`) recedes
/// instead: under `color` its key span *and* its label carry `DarkGray` over the `DIM` base —
/// the same muted vocabulary `recede_style` uses for a receded `Last Activity` cell and for
/// the `Stopped` badge, spelled locally because the footer never sits on the selection bar
/// and needs none of that fn's on-bar legs. Under `NO_COLOR` it is simply the base, so the
/// distinction degrades to "the key is not bold" and no hue is emitted. Those are the
/// footer's **two** style axes — whitening a live key cell, receding an unavailable one —
/// and nothing on the line is hued beyond them.
///
/// Reversibility (this is a *look experiment*): because the key whitens by *being* the
/// `keys` field, re-bracketing later is a one-line change here — wrap the key span in
/// `Span::styled("[", base)` / `"]"`. No re-parse, no re-plumbing.
fn hint_line(row: &[Hint], base: Style, palette: Palette) -> Line<'static> {
    let key_style = palette.hue(Hue::Bright).map_or_else(
        || base.add_modifier(Modifier::BOLD),
        |c| Style::default().fg(c),
    );
    // Both spans of an unavailable cell, so a half-receded cell is unrepresentable.
    let dim_style = palette.hue(Hue::Muted).map_or(base, |c| base.fg(c));
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, h) in row.iter().enumerate() {
        // The two-space hint separator between adjacent `Key`/`Note`; a glued `Bare`
        // carries its own connector, so nothing is emitted around it.
        if i > 0 && legend::gap(&row[i - 1], h) == 2 {
            spans.push(Span::styled("  ".to_string(), base));
        }
        match h {
            Hint::Key { keys, label, live } => {
                let (keys_style, label_style) = if *live {
                    (key_style, base)
                } else {
                    (dim_style, dim_style)
                };
                spans.push(Span::styled(keys.clone(), keys_style));
                spans.push(Span::styled(format!(" {label}"), label_style));
            }
            Hint::Note { glyph, label } => {
                spans.push(Span::styled(glyph.clone(), base));
                spans.push(Span::styled(format!(" {label}"), base));
            }
            Hint::Bare(s) => spans.push(Span::styled(s.clone(), base)),
            // A category seam is a marker for the layout pass ([`legend::grid_rows`]), never
            // a painted cell — both row builders strip it before we get here.
            Hint::Break => {}
        }
    }
    Line::from(spans)
}

/// Render the neutral [`ListView`] into the frame: a pinned header line, the flexing
/// service table, and a pinned footer hint — no outer frame. The
/// header is pinned by a `Constraint::Length(LIST_TITLE_ROWS)` band (the title, the host-load
/// strip, then a blank spacer) and
/// the footer by a `Constraint::Length` chunk; the table fills the
/// `Constraint::Min(0)` chunk, so with fewer services the area below the last row is
/// simply left blank (no filler rows). With more services than fit, the table body
/// scrolls within that chunk.
fn render_list(
    frame: &mut ratatui::Frame,
    view: &ListView,
    table_state: &mut TableState,
    run_state: RunState,
    palette: Palette,
) {
    // The split title bar, pinned as the top row (no outer box): identity/health left,
    // telemetry right-flushed. `plan_header` (pure) sheds whole telemetry segments and
    // measures the pad against this pane width — the very spans we draw here — so the right
    // cluster lands on the pane edge exactly and can't overwrite the left (the `tree_row_line`
    // discipline). The shell only maps three style kinds onto the resolved strings: the skew
    // segment is dim (`skew_style`), the state dot carries the run-state accent
    // (`header_accent_style`, colour path only) and the left rest carries as much of it as
    // that state warrants (`header_rest_style` — the whole drain segment while quitting,
    // nothing while running), everything else renders plain.
    let area = frame.area();
    let plan = plan_header(&view.header, area.width as usize);
    let mut spans = vec![Span::raw(plan.prefix)];
    if let Some(skew) = plan.skew {
        spans.push(Span::styled(skew, skew_style(palette)));
    }
    spans.push(Span::styled(
        plan.dot.to_string(),
        header_accent_style(run_state, palette),
    ));
    spans.push(Span::styled(
        plan.left_rest,
        header_rest_style(run_state, palette),
    ));
    spans.push(Span::raw(" ".repeat(plan.pad)));
    spans.push(Span::raw(plan.right));
    let title = Line::from(spans);

    // The host-load strip (ADR-0080), row 1 of the band: the daemon's own machine, already
    // sized and shed to this pane by `plan_load_strip` (pure — the shell decides nothing about
    // its content). The style mapping is one bool: every run is DIM except each lane's newest
    // cell and the value it produced, which paint at normal weight. No `Color` is set on any
    // span at either colour
    // mode — `render_list`'s `color` parameter is deliberately not consulted here — so the
    // strip carries its information through weight alone and reads identically under
    // `NO_COLOR` (`docs/tui-style.md` §5: no threshold hue). With no strip to draw the line
    // is empty and row 1 renders blank, the band still three rows tall.
    let strip = match &view.load {
        Some(load) => Line::from(
            load.spans
                .iter()
                .map(|s| {
                    let style = if s.lit {
                        Style::default()
                    } else {
                        Style::default().add_modifier(Modifier::DIM)
                    };
                    Span::styled(s.text.clone(), style)
                })
                .collect::<Vec<_>>(),
        ),
        None => Line::default(),
    };

    // The footer wraps to as many lines as its legend needs at this width (ADR-0036:
    // geometry resolved shell-side), capped so the table keeps its body floor; the table
    // flexes against whatever height that takes.
    let footer_rows = footer_rows(&view.footer, area.width, area.height);

    // title band(pinned, LIST_TITLE_ROWS: title + load strip + spacer) · table(flex) ·
    // footer(pinned, 1..N rows)
    let chunks = Layout::vertical([
        Constraint::Length(LIST_TITLE_ROWS),
        Constraint::Min(0),
        Constraint::Length(footer_rows.len() as u16),
    ])
    .split(area);

    // Two lines into a three-row rect: ratatui lands them on rows 0 and 1 and leaves row 2
    // blank for free — the same trick the one-line title `Paragraph` in a `TITLE_ROWS` rect
    // already relies on.
    frame.render_widget(Paragraph::new(vec![title, strip]), chunks[0]);

    // The visible column set ([`visible_columns`]: the full [`COLUMN_ORDER`] on a terminal wide
    // enough for it, shedding `Trigger` → `Next Run` → `Last Activity` as it narrows — the
    // static cadence label before the two live clocks — `Service`/`State` never). The header
    // labels, the width `Constraint`s, and the body cells are three projections of this one
    // set, so none can drift from what the table lays out — and `service_col_width` below folds
    // the same set, so the reserve it subtracts is the reserve ratatui charges.
    let cols: Vec<Column> = visible_columns(area.width).collect();

    // Column widths, all through the one `column_constraint` ladder. Below `stretch_floor` every
    // fixed cell is a `Length` of its named `*_COL_WIDTH` and `Service` is content-fit — sized to
    // the widest name over the **fully-expanded** tree (folded once by `list_view` into
    // `service_content_width`) so the fixed columns hug the names and a collapse/expand never
    // reflows the column, with the freed width parked on the right under `Flex::Start` (see the
    // `.flex`). At and above the floor the table **stretches**: `Trigger` takes a capped quarter
    // of the slack and `Service` the rest, so the widths saturate the row and the content-fit
    // fold is inert (ADR-0070 §6 as amended).
    let widths: Vec<Constraint> = cols
        .iter()
        .map(|c| column_constraint(*c, view.service_content_width, area.width))
        .collect();

    // The header flushes to the same edge as the cells beneath it (`aligned_cell`), so a future
    // width change can never leave a label flushed one way and its column's values the other.
    // Both duration labels saturate their reserves today, so this is a no-op on screen.
    let header = TableRow::new(cols.iter().map(|c| aligned_cell(Line::from(c.label()), *c)))
        .style(Style::default().add_modifier(Modifier::BOLD));

    // Each row renders plain except the selected one, which carries a filled background bar
    // (`SELECTION_BG` under color, `REVERSED` under NO_COLOR) so the selection is unmistakable
    // — the per-cell `badge_style` and status tint keep their fg on top of the bar, so a
    // selected row keeps its status color instead of flattening to white.
    let body: Vec<TableRow> = view
        .rows
        .iter()
        .enumerate()
        .map(|(i, r)| render_row(r, &cols, Some(i) == view.selected, palette, area.width))
        .collect();

    // Selection is carried entirely by the per-row background bar (`row_style`, applied in
    // `render_row`), so no highlight symbol or gutter is reserved: the `Service` column starts
    // flush at column 0 and every row shares that left origin whether or not it is selected (the
    // bar is a style, not a width, so nothing shifts as the selection or filter moves).
    let table = Table::new(body, widths)
        .header(header)
        .column_spacing(COLUMN_SPACING)
        // `Flex::Start` (the default, pinned here as a now load-bearing dependency) parks the
        // freed width on the right edge — load-bearing on every **shed** rung, where `Service` is
        // content-fit and there is a remainder to park. At and above `stretch_floor` the widths
        // saturate the row, so it is a no-op there.
        .flex(Flex::Start);

    // Bias the scroll offset down far enough that a selected, expanded service's trailing peek
    // tail clears the viewport floor (ratatui's `TableState` follows the *selected* row, and a
    // peek is non-selectable, so nothing else drags the tail into view — worst on the last
    // service, where no selectable row follows). `peek_floor_offset` bounds the bias by the
    // service's own row, so the service never scrolls off the top, and only ever bumps the offset
    // **down** — a natural offset that already shows the tail, and every unexpanded frame, is
    // untouched. ratatui *retains* a pre-set offset that keeps the selected row visible
    // (`get_row_bounds`), so this survives the render and `render_peek_rails` inherits it.
    if let Some(sel) = view.selected {
        let body_rows = chunks[1].height.saturating_sub(1) as usize;
        if let Some(want) = peek_floor_offset(&view.rows, sel, body_rows) {
            if want > table_state.offset() {
                *table_state.offset_mut() = want;
            }
        }
    }

    frame.render_stateful_widget(table, chunks[1], table_state);

    // Overpaint each real activity-peek row's full-width line into its full-content-width rect,
    // so the OUT/TOOK/ST rail right-flushes to the list's right edge (a `Table` cell clips to
    // its column, so the peek must escape the grid). Read the table's scroll offset *after* the
    // render, when ratatui has clamped the selected row visible, so the geometry is authoritative.
    render_peek_rails(frame, view, chunks[1], table_state.offset(), palette);

    // Overpaint the `Queues` section's header row and its lane rows across the same
    // full-content-width rect — the section is its own table, laid from column 0, so it takes
    // the peek rail's escape one column further left, off the same offset.
    render_queue_rows(frame, view, chunks[1], table_state.offset(), palette);

    // Each wrapped row is styled independently via `hint_line`: the trailing
    // ` · /needle (esc)` affordance is a glued `Bare` (not whitened, and nothing in the footer
    // is hued), the keys whiten structurally, and wrap keeps the affordance on the last row.
    let dim = Style::default().add_modifier(Modifier::DIM);
    let footer: Vec<Line> = footer_rows
        .iter()
        .map(|row| hint_line(row, dim, palette))
        .collect();
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

/// Overpaint each **real** activity-peek row's pre-rendered full-width line
/// ([`peek_row_line`](crate::treeview)) into its full-content-width rect, so the OUT/TOOK/ST
/// rail right-flushes to the list's right edge like the run tree. A ratatui `Table` cell clips
/// to its own column, so a peek that must reach the terminal's right edge cannot live in the
/// flex `Service` cell (which stops at the Service-column boundary); the pure layer builds the
/// line full-width (label left, rail right-flushed to the stamped list content width) and this
/// paints it over the emptied Service cell into a rect the width of that same content region.
///
/// `table` is the body chunk ([`render_list`]'s `chunks[1]`) and `offset` is the table's scroll
/// offset read **after** its render (ratatui clamps the selected row visible, so the offset is
/// authoritative). A peek row's screen `y` is the body top, plus one for the column header, plus
/// its distance below the scroll offset. The `empty` placeholder has no rail and is left to the
/// normal Service cell (no overpaint).
fn render_peek_rails(
    frame: &mut ratatui::Frame,
    view: &ListView,
    table: Rect,
    offset: usize,
    palette: Palette,
) {
    for (d, row) in view.rows.iter().enumerate() {
        // A real peek row (`Some(status)`); the `None` placeholder has no rail and is left to
        // the normal Service cell (no overpaint). The status keys the ST glyph's hue.
        let RowKind::Peek {
            status: Some(status),
        } = row.kind
        else {
            continue;
        };
        // Only rows in the visible window (below the scroll offset, above the body floor). The
        // header eats the first body row, so a row's screen offset is `1 + (d - offset)`.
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

/// Overpaint the `Queues` section's two escaping row kinds — its column-header row
/// ([`RowKind::QueuesHeader`]) and every lane row ([`RowKind::Queue`]) — across the list's
/// full content width, so the section reads as its **own** five-column table laid from column
/// 0 rather than clipping to whatever the `Service` column happens to be.
///
/// The rect is [`render_peek_rails`]' verbatim (`x: table.x, width: table.width`): the pure
/// layer composes the whole line over the section's own columns
/// ([`layout::queue_header_line`](crate::layout::queue_header_line),
/// [`layout::queue_lane_line`](crate::layout::queue_lane_line)) over its own two elastic
/// widths ([`layout::queue_cols`](crate::layout::queue_cols)) and this paints it over the
/// emptied `Service` cell — the same escape the peek rail takes, one column further left. The
/// section therefore borrows no geometry from the table above it, in either direction.
///
/// A lane's line carries two style axes besides the selection bar, both built by
/// [`queue_lane_spans`]: the name's `::` recede, and the `Capacity` field's three runs hued from
/// the badge roles the two rows above already state — held is `▶ Busy`'s accent, a waiting pip
/// `▷ Queued`'s pre-run step, a free cell the muted recede. The header's line carries
/// [`Modifier::BOLD`] instead, the same weight [`render_list`] gives the list's own
/// column-header row. Both ride **here** rather than in a cell because the whole line escapes
/// the grid: the spans are built from the composed string and only then clipped span-wise
/// ([`elide_spans`]), never the other way around — eliding the string first would invalidate
/// the byte offsets `name_range` and [`CapacityRanges`] address and silently flatten the line back
/// to one raw span.
///
/// Each row keeps `row_style(selected, palette)`, the neutral selection style its row takes
/// ([`render_row`]), so a selected lane wears the selection bar across the **whole** table
/// width exactly as a service row does. `offset` is the table's scroll offset read **after**
/// its render, and the window arithmetic is the peek rail's verbatim.
fn render_queue_rows(
    frame: &mut ratatui::Frame,
    view: &ListView,
    table: Rect,
    offset: usize,
    palette: Palette,
) {
    for (d, row) in view.rows.iter().enumerate() {
        // The section's two kinds, and which of them is the header: the one that spells no
        // name to recede and no bar to hue, and carries its own weight instead.
        let capacity = match &row.kind {
            RowKind::QueuesHeader => None,
            RowKind::Queue { capacity, .. } => Some(capacity),
            _ => continue,
        };
        let header = capacity.is_none();
        // Only rows in the visible window (below the scroll offset, above the body floor). The
        // header eats the first body row, so a row's screen offset is `1 + (d - offset)`.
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
        let spans = match capacity {
            None => vec![Span::raw(row.service.clone())],
            Some(capacity) => queue_lane_spans(
                row.service.as_str(),
                row.name_range.clone(),
                capacity,
                selected,
                palette,
            ),
        };
        let mut style = row_style(selected, palette);
        if header {
            style = style.add_modifier(Modifier::BOLD);
        }
        frame.render_widget(
            Paragraph::new(Line::from(elide_spans(spans, rect.width as usize))).style(style),
            rect,
        );
    }
}

/// Clip a composed line's `spans` to `budget` display cells, **span-wise**: whole spans while
/// they fit, then the crossing one cut through the tree's shared eliding helper (which spends
/// the last cell on a single trailing `…`), and nothing after it.
///
/// Clipping the spans rather than the string is what lets [`render_queue_rows`] compose the
/// line, split its name's separators off it, and only *then* fit it to the rect: the shared
/// helper returns a **new** `String`, so eliding first would leave
/// [`Row::name_range`](crate::layout::Row::name_range) addressing a string that no longer
/// exists and [`dim_separator_spans`] would degrade the whole line to one flat span — the
/// recede lost silently, at exactly the widths where part of the name still paints.
///
/// A line that already fits comes back **unchanged** (same spans, same styles, concatenating
/// back to the composed string byte for byte), so the common case costs nothing but a width
/// fold. Every surviving span keeps its own style, so the `…` reads in the style of the span it
/// cut. **Pure**.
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
        // Strictly less: one cell always has to be left for the `…` the crossing span carries,
        // or a clip that happened to land on a span boundary would read as a whole line.
        if spent + w < budget {
            spent += w;
            out.push(span.clone());
            continue;
        }
        // The crossing span, cut through the tree's shared helper — fed the **rest of the
        // line** so the helper always sees an overrun and always spends its last cell on the
        // `…`. What comes back is never wider than this span's own content, so it can never
        // swallow a later span's style.
        let tail: String = spans[i..].iter().map(|s| s.content.as_ref()).collect();
        out.push(Span::styled(
            treeview::truncate_width(&tail, budget - spent),
            span.style,
        ));
        break;
    }
    out
}

/// The minimum table scroll offset that keeps the **selected** service's trailing activity-peek
/// tail on-screen, or `None` when the selected row has no peek run beneath it (nothing to bias).
///
/// The list has no scroll of its own: ratatui's `TableState` owns the offset and only ever moves
/// it to keep the *selected* row visible (`get_row_bounds`). Peek rows are non-selectable, so an
/// expanded service's peek tail can spill below the viewport floor with no selectable row past it
/// to drag the offset down — the bug is worst on the last service, where nothing follows. This
/// pre-biases the offset so `render_list` can pull that tail into view without touching the
/// selection-follows model (the caller only ever bumps the offset **down-scroll**, never up).
///
/// `body_rows` is the table body's height (the chunk height less the one header row, matching
/// [`render_peek_rails`]'s `1 +` screen-offset arithmetic). `None` (no peek run) leaves the offset
/// untouched, so every normal frame is unchanged. **Pure.**
fn peek_floor_offset(rows: &[Row], selected: usize, body_rows: usize) -> Option<usize> {
    // Walk the run of Peek rows immediately after the selected service to its tail index.
    let mut tail = selected;
    while tail + 1 < rows.len() && matches!(rows[tail + 1].kind, RowKind::Peek { .. }) {
        tail += 1;
    }
    if tail == selected {
        return None; // the selected row carries no trailing peek — nothing to bias.
    }
    // The smallest offset that lands `tail` on the last body row, but never past `selected` (so
    // the service stays visible and ratatui retains our pre-set offset across the render).
    Some((tail + 1).saturating_sub(body_rows).min(selected))
}

/// The height of a run-view pane's title band (ADR-0071): a fixed `Tree`/`Log` label on the
/// first row, a blank spacer on the second — the same `title + spacer` band ([`TITLE_ROWS`])
/// every pinned title in the app uses, so a pane's body sits at the same offset under the
/// header as every other view's does.
const PANE_TITLE_ROWS: u16 = TITLE_ROWS;

/// The resolved geometry of the combined run view's bands (ADR-0071), computed once from the
/// terminal `area` + the wrapped `footer_h`, so the viewport stamps
/// ([`draw_split`](Shell::draw_split)) and the render layout ([`render_split`]) read one
/// source — the `draw_split` "measure the geometry you draw" discipline. The whole body
/// between the header band ([`TITLE_ROWS`]) and the pinned footer goes to the **shown** pane
/// (ADR-0076); it reserves a single [`PANE_TITLE_ROWS`] title band, leaving `*_body_h` rows
/// for its content and `*_content_w` cols after the 1-col scrollbar gutter. Every quantity
/// saturates, so a tiny terminal floors a pane to 0 rows rather than underflowing.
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

/// The combined run view's footer as [`Shell::draw_split`] composes it: the **focused**
/// pane's follow state lights its `f ●/○`, and a live flash replaces the whole footer for its
/// window, exactly as it does on the list ([`treeview::split_footer`]). One fn, so the render
/// tests read the footer through the same wiring the shell paints with.
fn run_footer(model: &DashboardModel, focus: Pane, now: Instant, keys: Keys<'_>) -> Vec<Hint> {
    let following = match focus {
        Pane::Tree => model.ui.tree_scroll().is_following(),
        Pane::Log => model.ui.log_scroll().is_following(),
    };
    treeview::split_footer(focus, following, model.flash_message(now).as_deref(), keys)
}

/// Lay the combined run view out into its bands (ADR-0071/ADR-0076): header · the one shown
/// pane · footer. **Pure** — a `ratatui` `Layout` over the given `area`, unit-tested without a
/// terminal (the run view's geometry twin of [`tree_content_width`]).
///
/// The whole body band goes to `focus` and the hidden pane gets a zero-**height** rect that
/// keeps the full **width** — so its stamped `content_w` stays real (its builder can't hit a
/// width-0 wrap edge) while its `*_body_h` falls to 0 through the existing `saturating_sub`.
fn split_geometry(area: Rect, footer_h: u16, focus: Pane) -> SplitGeometry {
    let bands = Layout::vertical([
        Constraint::Length(TITLE_ROWS),
        Constraint::Min(0),
        Constraint::Length(footer_h),
    ])
    .split(area);
    let body = bands[1];
    // The shown pane owns the whole body; the other collapses to zero height (full width).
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
        tree_content_w: tree_content_width(tree.width),
        log_content_w: log_content_width(log.width),
    }
}

/// A run-view pane's fixed title (`Tree`/`Log · …`, ADR-0071) — with one pane on screen
/// (ADR-0076) it is the only thing saying which pane you are in, so it is always **BOLD**:
/// there is no second title left to contrast a dim one against. Modifier-based, so the mark
/// survives `NO_COLOR`.
fn pane_title(label: &str) -> Paragraph<'static> {
    Paragraph::new(Line::from(Span::styled(
        label.to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )))
}

/// Paint the `░` track / `█` thumb scrollbar (ADR-0027) down the 1-col `bar_area`, one
/// glyph per row — the shared column both run-view panes (and the list peek) draw, so the
/// tree and log read one thumb math. A `None` scrollbar (everything fits) draws nothing.
fn render_scrollbar(frame: &mut ratatui::Frame, scrollbar: Option<Scrollbar>, bar_area: Rect) {
    let Some(bar) = scrollbar else {
        return;
    };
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

/// The body+scrollbar logic is byte-identical to the retired standalone `render_log`; only
/// the footer is gone (the run view renders one) and the title is a fixed label rather than
/// the `afkd › svc` line (the header row already names the service). The log lines are
/// neutral text (no per-line hue), so — unlike the tree pane — this pane needs no `color`.
fn render_log_pane(frame: &mut ratatui::Frame, view: &LogView, area: Rect) {
    let chunks =
        Layout::vertical([Constraint::Length(PANE_TITLE_ROWS), Constraint::Min(0)]).split(area);
    let label = match &view.scope {
        Some(node) => format!("Log · {node}"),
        None => "Log · all".to_string(),
    };
    frame.render_widget(pane_title(&label), chunks[0]);
    let body = chunks[1];

    // Split the body into the line content and a 1-col scrollbar gutter on the right.
    let cols = Layout::horizontal([Constraint::Min(0), Constraint::Length(1)]).split(body);
    let text_area = cols[0];
    let bar_area = cols[1];

    let lines: Vec<Line> = view.lines.iter().map(|l| Line::from(l.clone())).collect();
    frame.render_widget(Paragraph::new(lines), text_area);
    render_scrollbar(frame, view.scrollbar, bar_area);
}

/// Render the neutral [`InfoView`] into the frame (ADR-0030): a pinned title line, the grouped
/// detail [`Section`]s laid out across the body as a grid of **bordered panels** (the k9s/lazygit
/// look — the card's stop-wasting-width ask), and a pinned footer of info-view keys — no *outer*
/// frame (the panels are inset from the perimeter by a horizontal body margin).
/// Mirrors [`render_list`]'s pinning discipline (title band is `Constraint::Length(TITLE_ROWS)`
/// — title + blank spacer — the footer a `Constraint::Length` chunk; the body flexes via
/// `Constraint::Min(0)`) but has no scrollbar gutter — the info view is a static detail page.
///
/// The body opens a second column when it clears [`INFO_TWO_COL_MIN_WIDTH`], with a **fixed**
/// section→column assignment ([`info_section_column`]: left Overview/Activity/Health, right
/// Trigger/Usage); below the threshold every section stacks in one column. There is no
/// content-aware collapse gate — each section is an independently-sized panel, so a long value
/// ellipsizes *inside* its panel ([`section_body_lines`]) rather than forcing the whole page to
/// one column. The `State` row carries the badge's accent glyph + hue ([`badge_style`]).
fn render_info(frame: &mut ratatui::Frame, view: &InfoView, palette: Palette) {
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

    // The shared row styling handed to every panel's `section_body_lines`: the header is bold
    // and color-independent (the accent degrades identically under NO_COLOR — cyan stays reserved
    // for `Busy`), labels dim, values full-intensity, and the lone colored accent is the `State`
    // row's badge glyph + value styled with the badge's own hue (`badge_style`), consistent with
    // the list badge cell.
    let dim = Style::default().add_modifier(Modifier::DIM);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    // `selected: false` — the info view's `State` row is a detail line, never a selection bar.
    let state_style = badge_style(view.state_badge, false, palette);
    let state_glyph = view.state_badge.glyph();

    // Inset the body by one column each side so the panel borders never touch the terminal
    // perimeter (the info view draws no *outer* frame — `base_screens_draw_no_outer_frame`).
    let body = chunks[1].inner(Margin::new(1, 0));

    // The full-width `About` band above the panel grid (ADR-0030 amendment, 2026-09-01):
    // one wrapped sentence, at most `ABOUT_MAX_ROWS` rows, in a bordered panel spanning the
    // whole body — *not* a row inside Overview, whose ~48-cell column would ellipsize a
    // sentence into uselessness. Wrapped against the panel **interior** (`Block::inner`
    // gives back the body minus its two border columns). A service naming no description
    // has `about: None`: no split happens at all, so the grid starts on the same row it
    // always did and no row is spent on the band.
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
        // The same bordered, un-padded panel a section gets — header bold and
        // color-independent — but neutral throughout: `State` stays the page's one colored
        // accent.
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(format!(" {ABOUT_HEADER} "), bold));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let lines: Vec<Line> = rows.iter().map(|row| Line::from(row.clone())).collect();
        frame.render_widget(Paragraph::new(lines), inner);
    }

    let cols = if body.width >= INFO_TWO_COL_MIN_WIDTH {
        2
    } else {
        1
    };

    // In a single column everything stacks left, in display order.
    let mut columns: Vec<Vec<&InfoSection>> = vec![Vec::new(); cols];
    for section in &view.sections {
        let target = if cols == 2 {
            info_section_column(&section.header)
        } else {
            0
        };
        columns[target].push(section);
    }

    // Split the body into `cols` equal columns with the gutter between them; within each column
    // stack its sections as bordered panels sized to their own row count (`rows + 2` for the
    // borders — adjacent panels' borders read as separate boxes) and a trailing `Min(0)` soaking
    // the slack.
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
            // The header rides the top border (bold, color-independent — a plain border needs no
            // color), the classic k9s/lazygit panel look.
            //
            // Deliberately **no** `Padding` — unlike the `render_popup` dialogs, which carry a
            // 2/1 gutter (`docs/tui-style.md` §8). These are persistent data panels sized to
            // their own row count (`rows + 2` above), so a gutter would cost two field rows per
            // panel across the whole grid; a modal overlay pays that cost once and reads better
            // for it. The divergence is the rule for panels, not drift.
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

    let footer: Vec<Line> = footer
        .iter()
        .map(|row| hint_line(row, dim, palette))
        .collect();
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

/// The grid column a section renders in when the info view is two-up (the card's fixed
/// assignment): the `Trigger`/`Usage` pair goes right (`1`), everything else — Overview /
/// Activity / Health, and any unknown header — goes left (`0`). Deterministic (no content-driven
/// bin-pack), so the layout is stable for the render tests and the operator's eye.
fn info_section_column(header: &str) -> usize {
    match header {
        "Trigger" | "Usage" => 1,
        _ => 0,
    }
}

/// Build one bordered panel's body lines for [`render_info`]: each `Field` a `label  value` line
/// with the label padded to **this panel's own** widest label (independent alignment — a wide
/// Trigger label no longer bloats Overview), a `Pair` its two short scalars two-up. A `Field`
/// value that overruns the panel is width-ellipsized ([`treeview::truncate_width`]) so it clips *inside* the
/// panel and never widens the column; `Pair` values are bounded short scalars (counters/stats), so
/// they are not truncated. The label run is dimmed and the value full-intensity for a
/// quiet-label/clear-value read. The `State` row is the lone colored accent: its badge glyph +
/// value carry the badge's own hue (`state_style`) — the same degradation under NO_COLOR (bold,
/// no fg) as the list badge cell.
fn section_body_lines(
    section: &InfoSection,
    inner_w: usize,
    dim: Style,
    state_style: Style,
    state_glyph: char,
) -> Vec<Line<'static>> {
    // This panel's own `Field` label column and `Pair` two-up widths (independent per panel).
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
            _ => None,
        })
        .max()
        .unwrap_or(0);

    let mut lines: Vec<Line> = Vec::new();
    for row in &section.rows {
        match row {
            InfoRow::Field((label, value)) => {
                // The value starts after the padded label + a 3-space gutter; ellipsize whatever
                // is still too wide so it clips inside the panel, never overwriting a border.
                if label == "State" {
                    // The `State` row carries the badge glyph as a colored prefix (`● Idle …`) —
                    // the one page accent — before its accented value; the glyph + trailing space
                    // eat 2 cells of the value budget.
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
                // Lay two short scalars two-up: `la va` then a gap to the aligned second column
                // and `lb vb`. Labels dim, values full-intensity (both neutral — the State accent
                // is a `Field`, never a paired scalar). Bounded short scalars, so not truncated.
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

/// Render the **tree pane** of the combined run view (ADR-0071) into `area`: a focus-styled
/// `Tree` pane title, then the visible run-tree rows — each a **single** full-width line of
/// `gutter label … OUT TOOK ST` spans (the OUT/TOOK/ST metadata rail right-flushed after a
/// pad). Mirrors [`render_log_pane`]'s pinning discipline (title `Constraint::Length`, body
/// flexing via `Constraint::Min(0)`) *and* its content + 1-col scrollbar gutter split (`░`
/// track / `█` thumb, the shared [`crate::scrollbar`] helper, hidden when the tree fits); the
/// split renders the one footer, not the pane. Each row is one full-width `Line` so the rail
/// sits flush-right *after* the budget-truncated label the pure layer produced; per-cell hues
/// (`ST` the only colour) come from [`status_style`] (ST) and [`rail_cell_style`] (OUT/TOOK).
fn render_tree_pane(frame: &mut ratatui::Frame, view: &TreeView, area: Rect, palette: Palette) {
    let chunks =
        Layout::vertical([Constraint::Length(PANE_TITLE_ROWS), Constraint::Min(0)]).split(area);
    frame.render_widget(pane_title("Tree"), chunks[0]);
    let body = chunks[1];

    // Split the body into the row content and a 1-col scrollbar gutter on the right,
    // exactly as `render_log_pane`. The pure layer budgeted the rail/label against this same
    // reduced width (`draw_split` passes `tree_content_width(pane.width)`), so `pane_w` here
    // is `text_area.width` — the rail can never overwrite the gutter and `ST` holds its
    // column whether or not the thumb shows.
    let cols = Layout::horizontal([Constraint::Min(0), Constraint::Length(1)]).split(body);
    let text_area = cols[0];
    let bar_area = cols[1];
    let pane_w = text_area.width as usize;

    let rows: Vec<Line> = view
        .rows
        .iter()
        .map(|row| match row {
            TreeVisibleRow::Node(node) => tree_row_line(node, pane_w, palette),
            TreeVisibleRow::Body(body) => tree_body_line(body, palette),
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), text_area);
    render_scrollbar(frame, view.scrollbar, bar_area);
}

/// Render the pinned **list-row header** of the combined run view (ADR-0071) into `area`:
/// the run service's [`Row`] (built by the shared [`layout::service_row`]) as a one-row
/// `Table` — the *same* [`Column`]s + width `Constraint`s [`render_list`] uses (via
/// [`render_row`]/[`column_constraint`]), but with **no** column-header line (the row is
/// self-describing: `🔷 svc  ▶ Busy …  trigger  {age}`). Folding the header through
/// [`render_row`] is why the header can never drift from the list row it mirrors.
///
/// `cols` arrives already shed for the terminal width ([`draw_split`](Shell::draw_split)); no
/// second width parameter is needed because `area` is `bands[0]` of a full-width vertical
/// split, i.e. `area.width` **is** that terminal width — so the [`service_col_width`] it
/// computes here folds the very set it was handed, and the header sheds exactly what the list
/// sheds.
fn render_split_header(
    frame: &mut ratatui::Frame,
    header_row: &Row,
    cols: &[Column],
    area: Rect,
    palette: Palette,
) {
    let widths: Vec<Constraint> = cols
        .iter()
        .map(|c| column_constraint(*c, service_cell_content_width(header_row), area.width))
        .collect();
    let table = Table::new(
        vec![render_row(header_row, cols, false, palette, area.width)],
        widths,
    )
    .column_spacing(COLUMN_SPACING)
    .flex(Flex::Start);
    frame.render_widget(table, area);
}

/// Render the whole combined **run view** (ADR-0071/ADR-0076) — the shell's run-draw entry:
/// the bands ([`split_geometry`]) laid out and delegated to [`render_split_header`], the
/// **one** shown pane ([`render_tree_pane`]/[`render_log_pane`]), and the single focus-aware
/// footer ([`treeview::split_footer`], wrapped by the shared [`footer_rows`]). No pane draws
/// its own footer — the run view owns the one legend.
#[allow(clippy::too_many_arguments)]
fn render_split(
    frame: &mut ratatui::Frame,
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
    // Exactly one pane is drawn; the other's rect is zero-height and would render nothing
    // anyway, but matching on `focus` keeps the intent explicit.
    match focus {
        Pane::Tree => render_tree_pane(frame, tree, geom.tree, palette),
        Pane::Log => render_log_pane(frame, log, geom.log),
    }

    let dim = Style::default().add_modifier(Modifier::DIM);
    let footer: Vec<Line> = footer_lines
        .iter()
        .map(|row| hint_line(row, dim, palette))
        .collect();
    frame.render_widget(Paragraph::new(footer), geom.footer);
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
        Span::styled(gutter, gutter_style(palette)),
        Span::styled(row.label.clone(), tree_label_style(row.selected, palette)),
        Span::styled(" ".repeat(pad), tree_label_style(row.selected, palette)),
    ];
    spans.extend(rail);
    Line::from(spans)
}

/// Assemble one run-tree **body** row (ADR-0068): a leaf node's own output line, indented
/// under it. The dim continuation guides + `▏ ` bar (from [`body_gutter`], the same string
/// the pure budget measured), then the dim body text — a [`BodyKind::Line`] verbatim
/// (already `…`-truncated by the pure layer) or the [`BodyKind::More`] elision `… N more`.
/// The whole row is dim (bar + text): a body is subordinate detail, and no OUT/TOOK/ST rail.
fn tree_body_line(body: &BodyRow, palette: Palette) -> Line<'static> {
    let text = match &body.kind {
        BodyKind::Line(text) => text.clone(),
        BodyKind::More(n) => more_text(*n),
    };
    Line::from(vec![
        Span::styled(body_gutter(&body.guides), gutter_style(palette)),
        Span::styled(text, gutter_style(palette)),
    ])
}

/// The rail spans for a row (ADR-0068): the present `OUT`/`TOOK` cells (empty when the
/// narrow pane shed them) and the always-present `ST` cell, joined by two-space gaps —
/// exactly the layout the pure [`rail_width`](crate::treeview) measured. `OUT`/`TOOK` are
/// dim **unless the row is selected**, when they brighten to the label's band via
/// [`rail_cell_style`]; `ST` carries the one row hue via [`status_cell`] (bolding, but
/// keeping its hue, when selected). So the selected row reads as one bright band.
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
fn status_cell(
    status: NodeStatus,
    recovered: bool,
    selected: bool,
    palette: Palette,
) -> Span<'static> {
    Span::styled(
        status_glyph(status, recovered).to_string(),
        status_style(status, recovered, selected, palette),
    )
}

/// The indent a dialog's **listed item** carries inside the popup gutter (`docs/tui-style.md`
/// §8): a target name, and the `… and N more` tail that stands for the ones past the cap, sit
/// one step in from the flush prose — a note (`N skipped`), the force consequence lines, and
/// the hint legend all stay at the gutter. Expressed once here so "does a dialog list indent?"
/// is a one-line answer rather than a literal repeated at each site.
const DIALOG_ITEM_INDENT: &str = "  ";

/// One listed item in a dialog body: `text` indented by [`DIALOG_ITEM_INDENT`]. **The** way a
/// dialog lists an item — a call site never spells the indent itself.
fn dialog_item_line(text: String) -> Line<'static> {
    Line::from(format!("{DIALOG_ITEM_INDENT}{text}"))
}

/// A confirm-modal target line: the service name prefixed with its status diamond, looked up
/// by name in `model.cards` via [`card_icon`] — the same resolver the tree/list service cell
/// uses, so the modal reads identically to the tree (🔷 for a running clean service, 🔸 for a
/// troubled one). Indented as a listed item via [`dialog_item_line`]. Defensive: a target
/// absent from `model.cards` (never expected in prod) falls back to the bare name rather than
/// panicking. Plain style — a name never dresses as a key.
fn confirm_target_line<'a>(model: &DashboardModel, name: &str) -> Line<'a> {
    match model.cards.iter().find(|c| c.name == name) {
        Some(card) => dialog_item_line(format!("{} {name}", card_icon(card))),
        None => dialog_item_line(name.to_string()),
    }
}

/// The single tail every draw closure ends with: layer the capturing overlay, then pin the
/// frame's wide VS16 glyphs. One seam, so a fourth view cannot silently skip the pin — and the
/// order matters, because an overlay repaints cells and the pin must see the finished frame.
fn finish_frame(
    frame: &mut ratatui::Frame,
    model: &DashboardModel,
    palette: Palette,
    keys: Keys<'_>,
) {
    render_overlays(frame, model, palette, keys);
    pin_wide_glyph_widths(frame.buffer_mut());
}

/// Declare, on every wide **VS16** cell of the finished frame, the width `unicode-width` already
/// measured for it — the width afkd's whole column layout is budgeted against.
///
/// Without it such a row paints one column right of where afkd put it, from the space after the
/// icon to the end of the line, until something repaints that line from column 0 (moving the
/// selection onto it is the heal an operator sees). Two `ratatui` behaviours compose into that:
/// the buffer diff does **not** skip a wide glyph's trailing column when the symbol contains
/// U+FE0F — it re-emits that column whenever the previous frame held a non-space there, as a
/// workaround for terminals that fail to blank the second half of a VS16 sequence — and the
/// crossterm backend emits `MoveTo` only for a cell that is *not* contiguous with the last one.
/// So on a terminal that does paint the glyph two columns wide, the cursor is already past the
/// trailing column when that column is printed with no `MoveTo`, and every contiguous cell after
/// it inherits the `+1`.
///
/// `CellDiffOption::ForcedWidth` is matched *before* the branch that owns the workaround, so a
/// pinned cell's trailing column is skipped exactly as a VS16-free `🔹`/`📦` already is, the next
/// emitted cell is non-contiguous, and the backend emits its `MoveTo`. Reading `cell_width()`
/// *before* assigning is what keeps this honest: it yields the measurement the layout budgeted,
/// so the pass declares nothing new — it only makes an existing assumption legible to the diff.
/// The `NonZeroU16` + `> 1` guard leaves the degenerate cases alone (a lone VS16 measures 0, and
/// a width-1 sequence owns no trailing column to claim).
///
/// Whole-frame rather than per-row, so [`STALE_MARKER`](crate::layout::STALE_MARKER) in the `?`
/// legend, a VS16 glyph on the info page and an emoji arriving in a log line are all covered by
/// the one loop, and no future surface has to remember it exists.
///
/// **The trade, stated.** The cursor's position after a VS16 glyph is the terminal's call, not
/// afkd's, so no byte stream is right on both classes at once. Skipping the trailing column is
/// what buys the `MoveTo` that re-synchronizes the row, and the price is paid by the *other*
/// class: a terminal that **ignores** VS16 paints only the first of the two cells afkd reserved,
/// and afkd no longer repaints the second — a pinned cell's trailing column is skipped by every
/// diff, so ink an earlier view left there survives, redrawing the row included. The row's own
/// columns hold, which is the point of the pin. That is one stale cell instead of a misaligned row
/// and it lands on the same terminals [`STOPPED_ICON`](crate::layout::STOPPED_ICON) already
/// names as the accepted caveat, which is why the trade is taken in this direction.
fn pin_wide_glyph_widths(buf: &mut ratatui::buffer::Buffer) {
    for cell in &mut buf.content {
        let symbol = cell.symbol();
        // The byte-length test short-circuits the blank/ASCII cell the frame is mostly made of,
        // before the scan for the selector.
        if symbol.len() > 1 && symbol.contains('\u{FE0F}') {
            if let Some(width) = NonZeroU16::new(cell.cell_width()).filter(|w| w.get() > 1) {
                cell.set_diff_option(CellDiffOption::ForcedWidth(width));
            }
        }
    }
}

/// Draw the active **capturing overlay** on top of the base frame, if any (the `?` help
/// overlay). Called **last** by [`finish_frame`], which is the tail of each of the three draw
/// closures (list/log/info) — and of both list-fallback frames — so the overlay layers over
/// the base render in *every* mode (a second `terminal.draw` cannot layer over the first, and
/// the help flag does not change `ViewMode`, so a single shared helper reached from all three
/// closures is what makes `?` work in the log/info views, not only the list).
///
/// Each overlay is `Clear` + a bordered `Block` + a `Paragraph`, centered on the frame.
fn render_overlays(
    frame: &mut ratatui::Frame,
    model: &DashboardModel,
    palette: Palette,
    keys: Keys<'_>,
) {
    // The disconnected overlay outranks help: while detached help cannot be toggled (keys
    // are swallowed), but if it was already open when the daemon died, the lost-connection
    // notice is what the operator must see.
    if model.is_disconnected() {
        let lines = vec![Line::from(DISCONNECTED_LINE), Line::from(RECONNECTING_LINE)];
        render_popup(frame, "Disconnected", lines, palette);
    } else if let Some(pending) = model.pending_confirm() {
        // The verb-carrying confirm modal (ADR-0026): the same popup + capturing-key surface
        // serves the force-stop `x`-twice gate and every group fan-out gate. The verb
        // selects the wording; the accept/cancel keys whiten structurally via `hint_line` (the
        // same renderer the footers use), so there is no `[…]` scan and the service-name line
        // above is plain text by construction — a name can never dress as a key.
        // `title` is a &'static str for force but an owned String for a fan-out; a `Cow` unifies
        // the two arms without a clone on the force path.
        let (title, lines): (std::borrow::Cow<str>, Vec<Line>) = match &pending.verb {
            ConfirmVerb::Force => {
                // The force-stop modal carries two honesty lines before the key hints, because
                // the "do not oversell it" bar requires both the reach and the limitation to
                // be stated *before* `y`: (1) the blast-radius count — how many stuck services
                // `y` hits (Decision 5); and (2) what force does and does not do — it SIGKILLs
                // the running work (the agent + its children, so no orphaned side effect,
                // ADR-0026) but cannot kill a wedged *thread*, which it abandons/leaks — the
                // service stays poisoned until that thread finishes on its own, and only then
                // reclaims. Both halves are present so a future edit that drops either
                // honesty half fails the render test.
                // The `{Verb} {count} {noun}` shape off the one `Verb` table the footer's
                // `Force-stopping 2 stuck services` ack reads, so the two cannot drift.
                let verb = pending.verb.verb();
                let count = pending.targets.len();
                let mut lines: Vec<Line> = vec![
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
            // The four operator fan-out gates (`t`/`s`/`x`/`r` over >1 member) share one body —
            // same title shape, same capped list, same skipped line — so the verb only picks
            // its words, off the one `Verb` table the footer's ack reads, and the four modals
            // cannot drift apart.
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
        // Like the footer, the `?` legend drops the rows a drain refuses — derived from the
        // model here, so the overlay and `list_view`'s footer agree without the caller
        // remembering to say so.
        let hints = help_lines(
            model.ui.view(),
            model.is_flat(),
            keys.quitting(model.is_quitting()),
        );
        let lines = help_overlay_lines(&hints, palette);
        render_popup(frame, "Help", lines, palette);
    }
}

/// The confirm modal's accept/cancel key hints, `accept_label` naming what `y` does in
/// this modal. The label is the **bare verb** (`force` / `run` / `start` / `stop` /
/// `restart`, `docs/tui-style.md` §8) — the scope is already stated by the title one row up
/// and enumerated by the list below, and the bare verb is the same vocabulary the list
/// footer uses. Both glyphs come from the effective keymap's
/// `confirm` scope — the same table [`translate_confirm_key`] dispatches on, so the modal
/// can never advertise a key it would ignore. The cancel key's `Esc` alias stays
/// unadvertised (one glyph per action, as everywhere else); an unbound action drops its
/// hint.
fn confirm_hints(keys: Keys<'_>, accept_label: &str) -> Vec<Hint> {
    [
        keys.hint(act::CONFIRM_ACCEPT, accept_label),
        keys.hint(act::CONFIRM_CANCEL, "cancel"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The shared body of an operator **fan-out** confirm (`t`/`s`/`x`/`r` over >1 member):
/// the title `<Verb> N service(s)?` whose count is authoritative, the target list capped at
/// `NAME_CAP` names + a `… and N more` tail (the cap must live in the content, not be left
/// to `Paragraph` clipping), a bare `N skipped` line when some selected members were
/// ineligible so the shorter list doesn't read as a bug, and the `y <verb> / n cancel`
/// legend. `verb` spells both: its sentence-cased [`imperative`](Verb::imperative) titles,
/// its lower-case [`infinitive`](Verb::infinitive) labels the hint. The body opens and closes on **content**: the blank row inside each border belongs
/// to [`render_popup`]'s `Padding`, never to a call site.
///
/// The title carries the **question mark** because the modal is a gate and the title is its
/// only prompt — nothing has been sent to the daemon, and the body is a target list plus a
/// key legend with no question in it. (The force-stop arm asks in its first body line
/// instead, where its `stuck` qualifier fits; an accepted divergence, `docs/tui-style.md`
/// §8.)
fn fanout_confirm_modal<'a>(
    model: &DashboardModel,
    keys: Keys<'_>,
    palette: Palette,
    targets: &'a [String],
    skipped: usize,
    verb: Verb,
) -> (std::borrow::Cow<'a, str>, Vec<Line<'a>>) {
    const NAME_CAP: usize = 10;
    let count = targets.len();
    let mut lines: Vec<Line> = Vec::new();
    for name in targets.iter().take(NAME_CAP) {
        lines.push(confirm_target_line(model, name));
    }
    if count > NAME_CAP {
        lines.push(dialog_item_line(format!("… and {} more", count - NAME_CAP)));
    }
    if skipped > 0 {
        lines.push(Line::from(""));
        lines.push(Line::from(format!("{skipped} skipped")));
    }
    lines.push(Line::from(""));
    lines.push(hint_line(
        &confirm_hints(keys, verb.infinitive()),
        Style::default(),
        palette,
    ));
    (
        format!("{} {count} {}?", verb.imperative(), verb.noun(count)).into(),
        lines,
    )
}

/// Render the `?` help overlay legend: each [`Hint`] is one aligned row — the `Key`/`Note`
/// cell padded to the widest across the rows + a two-space gap, then the label. The `Key` cell
/// whitens **structurally** ([`Hue::Bright`] under colour, bold under `NO_COLOR`); the `Note` (🪦
/// marker) cell stays plain, so the key-vs-legend distinction holds on colour alone. Alignment
/// moves out of the string literals and into this renderer, so no bracket columns are reserved.
fn help_overlay_lines(hints: &[Hint], palette: Palette) -> Vec<Line<'static>> {
    let base = Style::default();
    let key_style = palette.hue(Hue::Bright).map_or_else(
        || base.add_modifier(Modifier::BOLD),
        |c| Style::default().fg(c),
    );
    // The key column width: the widest `keys`/`glyph` across the rows (a `Bare`, if any,
    // measured whole so it never under-reserves).
    let cell_w = hints
        .iter()
        .map(|h| match h {
            Hint::Key { keys, .. } => UnicodeWidthStr::width(keys.as_str()),
            Hint::Note { glyph, .. } => UnicodeWidthStr::width(glyph.as_str()),
            Hint::Bare(s) => UnicodeWidthStr::width(s.as_str()),
            // The `?` overlay carries no category seam (it is labelled, one hint per row).
            Hint::Break => 0,
        })
        .max()
        .unwrap_or(0);
    hints
        .iter()
        .map(|h| match h {
            // The overlay lists the whole keymap, so every one of its hints is live — one
            // key style, no recede leg.
            Hint::Key { keys, label, .. } => {
                let pad = cell_w.saturating_sub(UnicodeWidthStr::width(keys.as_str()));
                Line::from(vec![
                    Span::styled(keys.clone(), key_style),
                    Span::styled(format!("{:pad$}  {label}", ""), base),
                ])
            }
            Hint::Note { glyph, label } => {
                let pad = cell_w.saturating_sub(UnicodeWidthStr::width(glyph.as_str()));
                Line::from(vec![
                    Span::styled(glyph.clone(), base),
                    Span::styled(format!("{:pad$}  {label}", ""), base),
                ])
            }
            Hint::Bare(s) => Line::from(Span::styled(s.clone(), base)),
            Hint::Break => Line::default(),
        })
        .collect()
}

/// Draw a centered overlay popup: recede the backdrop, `Clear` the cells under the popup,
/// then a bordered `Block` titled `title` wrapping `lines`. The box is sized to its content
/// (clamped to the frame) with a laid-out gutter — two blank columns each side and one blank
/// row inside the top and bottom border — so the body reads as a dialog, not text crammed in
/// a box.
/// The title bolds under color; the body inherits the default style so it reads clearly
/// over the cleared region. Shared by the disconnected notice, the confirm modals and the
/// `?` help overlay so all of them center, pad, and frame identically.
///
/// **The backdrop recede is owned here too**, at the one choke point every popup funnels
/// through: [`BACKDROP_RECEDE`] is laid over the whole frame *before* the `Clear`, so the
/// dashboard behind a modal reads as receded and captured while the popup itself — painted
/// after — stays at full weight. See that const for why it is `DIM` alone and ungated by
/// `color`.
///
/// **The gutter is owned here** (`docs/tui-style.md` §8): a call site must never open or
/// close its body with a blank line to pad it, because the two stack into a double gutter —
/// `lines` starts and ends on content. Enforced from the outside by
/// `every_popup_owns_exactly_one_gutter_row`, not by trimming here (a space-only line a
/// width check would miss still fails the render guard).
///
/// `title` is **Sentence case** (`Disconnected` / `Help` / `Force-stop` / `Start 5
/// services?`), guarded by `legend::assert_sentence_case_titles`.
fn render_popup(frame: &mut ratatui::Frame, title: &str, lines: Vec<Line<'_>>, palette: Palette) {
    let content_w = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(title.chars().count());
    // +2 for the borders, +4 for the two-column gutter each side (`Padding` L/R = 2).
    let width = (content_w as u16).saturating_add(6);
    // +2 for the borders, +2 for the one blank row inside each border (`Padding` T/B = 1).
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
    // Order is the whole trick. `set_style` **patches** every cell already in the buffer (fg/bg
    // untouched, `DIM` unioned into the modifier), so the base view painted before this call
    // recedes; `Clear` then **resets** every cell of `area` — modifier included — so the popup's
    // own cells are painted after the dim and land byte-identical to an undimmed render.
    frame.buffer_mut().set_style(full, BACKDROP_RECEDE);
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

/// The row-level style by selection (point 1): the selected row carries a filled
/// **background bar** ([`Hue::Selection`], the [`SELECTION_BG`](crate::palette::SELECTION_BG)
/// steel-blue at the 16-colour depth) **plus** [`Modifier::BOLD`] under colour, and
/// [`Modifier::REVERSED`] under `NO_COLOR` (no palette to fill) — the fzf/ranger/lazygit idiom.
/// The BOLD is a **theme-independent** second cue: weight is palette-agnostic, so selection
/// still reads even where a terminal renders the bar faintly, and it unions cleanly over the
/// per-cell styles (`badge_style`/`group_name_style` already bold; a receded cell deliberately
/// **drops** the bold so it still reads quieter than its neighbours on the bar, `recede_style`).
/// An unselected row is **plain** (no DIM: the dim only existed to make the old
/// white row pop; with a bar the rest of the board returns to full brightness and reads more
/// legibly). Crucially the selected row keeps its foreground: no forced White, so the per-cell
/// `badge_style` and the whole-row status tint survive on top of the bar. **Pure** — unit-tested
/// without a terminal.
fn row_style(selected: bool, palette: Palette) -> Style {
    if !selected {
        return Style::default();
    }
    palette.hue(Hue::Selection).map_or_else(
        || Style::default().add_modifier(Modifier::REVERSED),
        |c| Style::default().bg(c).add_modifier(Modifier::BOLD),
    )
}

/// The per-cell style for a **group/config-file header**'s name: **bold**, so the grouping
/// structure reads as a section header distinct from the services beneath it (ADR-0066). It is
/// a modifier only — no fg/bg — so it is `NO_COLOR`-safe (the weight survives without a palette)
/// and it *cascades over* the row's own line style: on a selected group the
/// [`SELECTION_BG`](crate::palette::SELECTION_BG) bar (or `REVERSED` under `NO_COLOR`) still
/// fills the row, and this bold unions on top — so a
/// selected group reads both the bar (selected) and the bold (a group), no ambiguity. Cell-scoped
/// (only the Service cell) so it leaves the group's `Liveness`/`Next` cells on their own
/// `recede_style` dim path instead of colliding into a bold+dim combo. **Pure** — unit-tested
/// without a terminal.
fn group_name_style() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

/// The whole-line style for an activity-peek row: the same **recede** the `Liveness`/`Next`
/// columns use off the bar — [`recede_style`]'s `DIM` + [`Hue::Muted`] fg under colour, `DIM`
/// alone under `NO_COLOR` — plus [`Modifier::ITALIC`] when it is the `empty` placeholder. A peek is
/// subordinate detail hanging off its service, so it has to recede on *both* rungs of the
/// grayscale/weight ladder (tui-style.md §5): on a terminal that renders `DIM` weakly (or not at
/// all) the fg still carries it. The shade is **not** re-literalised here — it comes from
/// `recede_style`, so there stays exactly one knob for it; `selected` is `false` because a peek
/// is never selected, and the palette is handed straight through so the branch where colour applies
/// gets that helper's coloured off-bar leg. The hue is strictly additive, so the `NO_COLOR` render
/// is byte-for-byte today's (as in [`row_line_style`]). The italic is orthogonal to the dim and
/// survives either leg: it makes an expanded service with no captured activity read as a deliberate
/// absence rather than a status word (a real activity line stays dim only).
/// **Pure** — unit-tested without a terminal.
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

/// Split a peek row's gutter+body prefix so the **leading group-continuation guide** rides the
/// structural [`connector_style`] while only the **peek body** recedes into the peek's own dim.
/// A grouped member's [`peek_gutter`](crate::layout::peek_gutter)
/// leads with a `TREE_GUIDE_BAR` (`│  `) / `TREE_GUIDE_BLANK` run — a *service-level* tree line
/// owned by the list hierarchy — then the peek's own [`TREE_BODY_BAR`] (`▏ `) and content. The
/// seam between the two is exactly that first `▏ ` body bar, so `split_once` peels the guide
/// off the front:
///   - a **non-empty** guide ⇒ two spans: the guide at [`connector_style`] — the *same* full
///     weight a service row's `├─`/`└─` reads, so the `│` column runs unbroken across the
///     service→peek→service boundary and the two can't drift into a second colour map — then the
///     body (`▏ …`) at [`peek_line_style`] (dim, +italic for the `empty` placeholder). The peek's
///     own dim, and the placeholder's italic, fall on the body alone.
///   - otherwise (a **top-level** un-namespaced peek whose gutter leads straight with `▏ ` —
///     the flat overview's, where the row spends no lead-in, and only for a **1-cell** icon,
///     since a 2-cell one still reserves one space and so takes the two-span arm — or a
///     degenerate line with no body bar) ⇒ one span, today's single dim run — byte-identical, so
///     nothing changes for a guideless peek.
///
/// `split_once` takes the **first** `▏ ` — always the gutter's body bar, ahead of any connector
/// or label — so a label that itself embeds a `▏ ` can't move the seam. **Pure**.
fn peek_prefix_spans(prefix: &str, empty: bool, palette: Palette) -> Vec<Span<'static>> {
    match prefix.split_once(TREE_BODY_BAR) {
        Some((guide, body)) if !guide.is_empty() => vec![
            Span::styled(guide.to_string(), connector_style(palette)),
            Span::styled(
                format!("{TREE_BODY_BAR}{body}"),
                peek_line_style(empty, palette),
            ),
        ],
        _ => vec![Span::styled(
            prefix.to_string(),
            peek_line_style(empty, palette),
        )],
    }
}

/// Split a rendered cell so every `::` **separator** inside its displayed name recedes
/// ([`recede_style`]) while the namespace and the leaf keep full weight — the `::` is
/// structure, not content, and at full weight it fragments a qualified name into three
/// equal-looking pieces the eye has to parse. `name` is the cell's
/// [`Row::name_range`](crate::layout::Row::name_range): the byte range the *displayed* name
/// occupies, handed down by the layout that composed the cell.
///
/// The range is what makes this honest. Splitting the whole cell on `::` at paint time would be
/// cheaper, but the body is `{icon} {marker}{name}` with a **user-supplied** icon, so a `::`
/// inside an icon would be dimmed as if it were structure — the same "re-deriving structure
/// from rendered text is fragile" objection [`Row::name`](crate::layout::Row::name) already
/// records against re-deriving an identity from a composed cell. So the layout says where the
/// name is and this only styles inside it.
///
/// The emitted spans are a byte **partition** of `cell` — they concatenate back to it exactly —
/// so `sum(span widths) == cell.width()` by construction and the `Service` column's measured
/// width ([`service_cell_content_width`]) is untouched: dimming changes colour, never advance
/// width. A name with no separator (every `NameStyle::Leaf` row) yields the single raw span it
/// yields today, byte-identical. A range that ever failed to address `cell` falls back to that
/// flat span rather than panicking.
///
/// The separator rides the **shared** recede — one look, now three users (`Last Activity`
/// stale, `Next` far, this) — so on the selection bar it drops its fg and cancels the row's
/// BOLD instead of sinking a `DarkGray` into the blue. The glyphs are never blanked, only
/// muted, so wherever the fg is unavailable the `DIM` still carries the cue and the name
/// stays readable. **Pure**.
fn dim_separator_spans(
    cell: &str,
    name: Range<usize>,
    selected: bool,
    palette: Palette,
) -> Vec<Span<'static>> {
    let sep_style = recede_style(true, selected, palette);
    let runs: Vec<(Range<usize>, Style)> = separator_ranges(cell, name)
        .into_iter()
        .map(|r| (r, sep_style))
        .collect();
    styled_partition(cell, &runs)
}

/// Where the `::` **separators** inside `cell`'s displayed `name` sit, as `cell`-relative byte
/// ranges in ascending order. The one rule for "which bytes of this cell are name structure",
/// shared by [`dim_separator_spans`] and [`queue_lane_spans`] so a service row and a lane row
/// cannot drift into two answers.
///
/// Empty when the range fails to address the cell (a stale range degrades to a flat cell rather
/// than a panic — `get`, never indexing) or when the name spells no separator at all, which is
/// every `NameStyle::Leaf` row. The scan is non-overlapping, so a name spelling `a:::b` yields
/// the one separator its `split(SEP)` always yielded. **Pure**.
fn separator_ranges(cell: &str, name: Range<usize>) -> Vec<Range<usize>> {
    let Some(displayed) = cell.get(name.clone()) else {
        return Vec::new();
    };
    displayed
        .match_indices(SEP)
        .map(|(at, sep)| name.start + at..name.start + at + sep.len())
        .collect()
}

/// Emit `cell` as a byte **partition** of spans: each of `runs` in its own style, everything
/// between them raw. The shape both composed-line surfaces paint through, so the invariant they
/// share — the spans concatenate back to `cell` exactly, hence `sum(span widths) ==
/// cell.width()` and no measured column moves — is stated once here.
///
/// `runs` must be **ascending and disjoint**, which every caller has by construction (the name
/// precedes the `Capacity` field, and a lane's held/free/waiting runs are laid left to right). An
/// **empty** run is skipped, so an absent one — a saturated lane's free cells, a bar-less lane's
/// whole field — simply contributes no span. A run that is out of order, out of bounds, or off a
/// char boundary degrades to the single flat `Span::raw(cell)` this surface paints today rather
/// than panicking, with a `debug_assert` so a caller bug is loud in the tests. **Pure**.
fn styled_partition(cell: &str, runs: &[(Range<usize>, Style)]) -> Vec<Span<'static>> {
    let flat = || vec![Span::raw(cell.to_string())];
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
            spans.push(Span::raw(gap.to_string()));
        }
        spans.push(Span::styled(run.to_string(), *style));
        at = range.end;
    }
    // Nothing to style at all — the cell is the one raw span it is today, byte-identical.
    if at == 0 {
        return flat();
    }
    if at < cell.len() {
        spans.push(Span::raw(cell[at..].to_string()));
    }
    spans
}

/// Split a **lane** row's composed line ([`layout::queue_lane_line`]) into its styled runs: the
/// `::` inside its name recede exactly as a service row's do ([`dim_separator_spans`]), and the
/// four runs of its `Capacity` field take the roles they already mean two rows above — a held `▮`
/// is a lane-mate badged `▶ Busy`, a waiting `∙` one badged `▷ Queued`, and a free `▯` is
/// nothing, so it recedes. The `╎` fence between the two runs is nothing either, so it recedes
/// with the free cells; each run's own `+N` rides that run's style, which is what keeps two
/// marks in one row legible as two.
///
/// The styles are **asked for**, never re-spelled: [`badge_style`] and [`recede_style`] are the
/// single source, the way [`header_accent_style`] asks [`badge_style`] for the header's quit
/// dot — so re-hueing a badge moves the bar with it and no `Color` decision leaves
/// [`crate::palette`]. A held cell is deliberately **undifferentiated**: `held` counts the
/// lane's `Busy`/`Checking` members and any still draining a run, and the bar is a count, not
/// a census, so there is no cell *i* to match against member *i* (ADR-0025).
///
/// The [`CapacityRanges`] come down from the layout that composed them — the shell never scans the
/// rendered line for `▮`/`▯`/`╎`/`∙`, because a lane name is user-supplied and could spell one. A
/// name with **no** `::` still hues its bar: the separators simply contribute no run, where a
/// flat-span fallback would drop the whole line's styling. **Pure**.
fn queue_lane_spans(
    cell: &str,
    name: Range<usize>,
    capacity: &CapacityRanges,
    selected: bool,
    palette: Palette,
) -> Vec<Span<'static>> {
    let recede = recede_style(true, selected, palette);
    let mut runs: Vec<(Range<usize>, Style)> = separator_ranges(cell, name)
        .into_iter()
        .map(|r| (r, recede))
        .collect();
    runs.extend([
        (
            capacity.held.clone(),
            badge_style(Badge::Busy, selected, palette),
        ),
        (capacity.free.clone(), recede),
        (capacity.fence.clone(), recede),
        (
            capacity.waiting.clone(),
            badge_style(Badge::Queued, selected, palette),
        ),
    ]);
    styled_partition(cell, &runs)
}

/// Split a service row's composed string so its **leading tree connector** (`├─ `/`└─ `,
/// [`TREE_CONNECTOR_MID`]/[`TREE_CONNECTOR_LAST`]) keeps **full weight** ([`connector_style`])
/// while only the **content** (icon + reconcile marker + name) recedes with state — otherwise a
/// `Stopped` service's whole-line [`row_line_style`] DarkGray tint bleeds onto its connector too
/// and the group's guide fades out under a stack of stopped members. Peeling the connector onto
/// its own span is what makes that possible: a no-fg guide span would pick up the row's tint
/// through ratatui's line→cell→span cascade, so the column's weight would wobble with each
/// member's badge, where [`connector_style`]'s explicit [`Hue::Inherit`] resolves a `Stopped`
/// member's connector identically to an `Idle` sibling's — constant weight down the group. It
/// sets no bg and no modifier, so the row's selection bar (and its BOLD) are inherited unchanged
/// and the connector reads on the bar with the rest of the line. The content span is raw, so it
/// inherits the whole-line tint and dims to DarkGray under `Stopped` exactly as today. Mirrors
/// [`peek_prefix_spans`], which paints the group-continuation `│` with the same style.
///
///   - a **connector-prefixed** member (`├─ `/`└─ `) ⇒ the guide (reset fg / plain) then the
///     content (raw, inherits the line).
///   - a **top-level** un-namespaced row (a blank indent, so no `├─`/`└─` to match) ⇒ the indent
///     rides the content run, styled as one piece — an emoji icon never starts with `├─`/`└─`,
///     so there is no false split.
///
/// The content run is then routed through [`dim_separator_spans`], which recedes the `::`
/// separators inside the row's displayed name (`name`, the cell-relative
/// [`Row::name_range`](crate::layout::Row::name_range), rebased past whatever the guide peeled)
/// and leaves a separator-less name as the one raw span it is today.
///
/// Under `!color` the guide is plain and `row_line_style` is neutral, so the two adjacent
/// same-style spans re-join to a flat cell byte-for-byte — `NO_COLOR` is unchanged apart from
/// the separators' `DIM`. **Pure**.
fn service_prefix_spans(
    service: &str,
    name: Range<usize>,
    selected: bool,
    palette: Palette,
) -> Vec<Span<'static>> {
    let guide_style = connector_style(palette);
    match service
        .strip_prefix(TREE_CONNECTOR_MID)
        .map(|body| (TREE_CONNECTOR_MID, body))
        .or_else(|| {
            service
                .strip_prefix(TREE_CONNECTOR_LAST)
                .map(|body| (TREE_CONNECTOR_LAST, body))
        }) {
        Some((guide, body)) => {
            let peeled = guide.len();
            let mut spans = vec![Span::styled(guide.to_string(), guide_style)];
            spans.extend(dim_separator_spans(
                body,
                name.start.saturating_sub(peeled)..name.end.saturating_sub(peeled),
                selected,
                palette,
            ));
            spans
        }
        None => dim_separator_spans(service, name, selected, palette),
    }
}

/// Split a **real** peek's pre-rendered full-width line ([`peek_row_line`](crate::treeview))
/// into spans so its rightmost `ST` glyph carries the tree's status hue and its leading group
/// guide keeps the shared [`connector_style`] full weight: the group guide + dim label/OUT/TOOK
/// prefix via [`peek_prefix_spans`], then the `ST` glyph via the shared [`status_cell`] (the exact
/// `status_style` the run tree paints — green/red-bold/yellow/dark-gray, degrading to bold/dim
/// under `NO_COLOR`), so the peek and tree cannot drift into two colour maps. The line provably
/// ends with `status_glyph(status, false)` (`rail_line` right-flushes `ST` last with no trailing
/// pad), so `strip_suffix` is exact; `unwrap_or` degrades to today's flat-but-correct render if
/// that invariant ever breaks. A peek is never a recovered rollup nor the selected row, so
/// `recovered`/`selected` are `false` — matching `peek_row_line` and the tree's rule (selection
/// changes weight, never hue). Two spans for a top-level/guideless peek, three for a grouped one
/// (guide, body, ST). **Pure**.
fn peek_row_spans(service: &str, status: NodeStatus, palette: Palette) -> Line<'static> {
    let glyph = status_glyph(status, false);
    let prefix = service.strip_suffix(glyph).unwrap_or(service);
    let mut spans = peek_prefix_spans(prefix, false, palette);
    spans.push(status_cell(status, false, false, palette));
    Line::from(spans)
}

/// Does the stopped de-emphasis apply to this row? The **one** source [`row_line_style`] and
/// [`badge_style`] both read, so the line and its `State` cell can never disagree — a badge
/// left gray on a bar the rest of the row has lifted off is exactly the drift this predicate
/// exists to prevent.
///
/// A stopped row recedes only while the cursor is elsewhere: the recede is an at-a-glance cue
/// for the rows the operator is *not* looking at, and the one they are looking at gets
/// legibility instead (the muted fg on the [`SELECTION_BG`](crate::palette::SELECTION_BG)
/// steel-blue, and `DIM` under `REVERSED`, are the two hardest things on the board to read).
/// Nothing is lost by lifting — the row still says it is off by *shape*: the `□ Stopped` word in
/// its `State` cell, the ▪️ icon beside its name, and its blank `Next Run`.
fn stopped_recede(badge: Badge, selected: bool) -> bool {
    matches!(badge, Badge::Stopped) && !selected
}

/// The whole-row line style: [`row_style`]'s per-selection emphasis with the stopped
/// de-emphasis layered on top, so a stopped service reads its recede across the *entire* line —
/// at the same weight its `□ Stopped` badge reads, rather than a rung brighter. Every other cell
/// sets no fg and no modifier of its own, so this one style carries the name, the `Trigger`
/// cadence and the age cell together; the `State` cell patches [`badge_style`] over it and reads
/// the same [`stopped_recede`] predicate.
///
/// The recede is [`Hue::Muted`] + [`Modifier::DIM`] (drained/quiet — a de-emphasis, not an
/// alarm), and applies to `stopped` alone: `crashed` is an alarm, so it stays out of the
/// whole-row fg — the red lives in the `state` cell's `badge_style` (red+bold `✕ Crashed`)
/// alone, not flooded across the line — and idle plus the live/transitional states stay neutral
/// too; the table is not painted everywhere. A **selected** stopped row takes plain
/// [`row_style`]: no fg, no dim, just the bar (or `REVERSED`) and its BOLD.
///
/// The `DIM` rides **both** `color` legs — it is an SGR attribute, not a colour, and `NO_COLOR`
/// is where a stopped row has the fewest other cues (the same reasoning [`BACKDROP_RECEDE`]
/// records for its ungated dim). So the `stopped` arm alone is *not* byte-identical to
/// [`row_style`] under `NO_COLOR`; every other badge still is, and the tree connector escapes
/// the dim explicitly ([`connector_style`]). **Pure** — unit-tested without a terminal.
fn row_line_style(badge: Badge, selected: bool, palette: Palette) -> Style {
    let base = row_style(selected, palette);
    if !stopped_recede(badge, selected) {
        return base;
    }
    let receded = base.add_modifier(Modifier::DIM);
    palette.hue(Hue::Muted).map_or(receded, |c| receded.fg(c))
}

/// One cell of a rendered [`Row`], keyed by its [`Column`] — the projection of the column
/// vocabulary onto the body, beside [`Column::label`]'s onto the header and
/// [`column_constraint`]'s onto the widths. The per-cell styles (`badge_style` for the
/// state cell) live here; they cascade over the row's own line style. Cells borrow their
/// strings from `row` (no per-frame clones). `selected` is threaded in for the two recedes that
/// resolve differently on top of the selection bar: [`recede_style`]'s stale-age/far-next dim,
/// and the `State` cell's stopped de-emphasis, which lifts with its row ([`stopped_recede`]).
///
/// **Every** arm mints its cell through [`aligned_cell`], so which edge a cell flushes to is
/// the column's own property ([`Column::align`]) and not something an arm decides: a column
/// that joins the right-flushing set later moves on its own.
fn row_cell<'a>(
    row: &'a Row,
    col: Column,
    selected: bool,
    palette: Palette,
    term_w: u16,
) -> Cell<'a> {
    match col {
        // A service row's state cell is its badge glyph + label. A group header surfaces
        // **only** a crash (ADR-0064): the `✕ Crashed` badge when any member is crashed — the
        // one state that must survive a collapse — and nothing in the resting/healthy case
        // (no busy/idle/stopped aggregate).
        Column::State => match &row.kind {
            RowKind::Service { badge, elapsed, .. } => {
                badge_cell(*badge, elapsed.as_deref(), selected, palette)
            }
            RowKind::Group { crashed: true, .. } => {
                badge_cell(Badge::Crashed, None, selected, palette)
            }
            // A group with no crash, every peek row, and the whole `Queues` section carry no
            // state badge — a lane's state is its band, which is overpainted past this column.
            RowKind::Group { crashed: false, .. }
            | RowKind::Peek { .. }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => aligned_cell(Line::from(""), col),
        },
        // A service cell carries its composed `service` string — tree-connector, status icon,
        // the ADR-0028 reconcile marker (🪦 orphan / 🕸️ stale, and nothing at all on an unmarked
        // row, which reads icon + one space + name), then the name — all built in
        // [`layout::service_row`]. The marker sits between the icon's separating space and the
        // name, not masking the diamond, and carries its own emoji presentation, so it reads at
        // full weight under `NO_COLOR`.
        // The leading tree connector is peeled onto its own span
        // ([`service_prefix_spans`]) so the structural guide stays full-weight while the content
        // recedes under a state tint. A group cell carries its icon-prefixed name raw (no marker).
        Column::Service => match row.kind {
            // Split the leading tree connector off the content so the structural `├─`/`└─`
            // guide keeps full weight — constant down the group — while a `Stopped` service's
            // icon + name recede under the whole-line tint (mirrors the peek path,
            // [`service_prefix_spans`]).
            // The name's own `::` separators recede inside that content run
            // ([`dim_separator_spans`]), so the namespace and the leaf read first.
            RowKind::Service { .. } => aligned_cell(
                Line::from(service_prefix_spans(
                    row.service.as_str(),
                    row.name_range.clone(),
                    selected,
                    palette,
                )),
                col,
            ),
            // A group cell carries its icon-prefixed name (no reconcile marker), **bold** so the
            // header reads as a section title over the services beneath it (`group_name_style`) —
            // the cell style is unchanged; only its content is split so any `::` inside the name
            // it spells recedes exactly as a service row's does. Nothing trails a header's name,
            // so its `name_range` runs to the cell's end: the split is chevron+icon, then the
            // name's own segments.
            RowKind::Group { .. } => aligned_cell(
                Line::from(dim_separator_spans(
                    row.service.as_str(),
                    row.name_range.clone(),
                    selected,
                    palette,
                )),
                col,
            )
            .style(group_name_style()),
            // An **empty** peek carries its `gutter + empty` word within the Service column: the
            // leading group guide keeps the connector's full weight ([`peek_prefix_spans`]) while
            // the `▏ empty` body run rides the dim+italic peek style, so the group `│` reads
            // unbroken even when a member's only expanded row is the placeholder. A **real**
            // peek's Service cell is
            // emptied: its full-width line right-flushes past the Service column boundary (a
            // `Table` cell clips to its column), so `render_peek_rails` overpaints the pre-rendered
            // `service` line into the row's full-content-width rect.
            RowKind::Peek { status: None } => aligned_cell(
                Line::from(peek_prefix_spans(row.service.as_str(), true, palette)),
                col,
            ),
            // A real peek's Service cell is emptied (overpainted); the section's blank
            // separator has nothing to spell in any column. The `Queues` section's header and
            // its lane rows are emptied for the same reason as the real peek: both lines
            // escape the grid whole and are overpainted from column 0 by
            // [`render_queue_rows`], which is also where the lane name's `::` recede now
            // lives ([`dim_separator_spans`] rides that overpaint, not this cell).
            RowKind::Peek { status: Some(_) }
            | RowKind::Spacer
            | RowKind::QueuesHeader
            | RowKind::Queue { .. } => aligned_cell(Line::from(""), col),
        },
        // The `Trigger` cell is the app's described cadence, built with no knowledge of this
        // column's width — and a config-sourced duration (`every 100ms..500ms`) can outgrow any
        // budget. Bound it where the width *is* known, through the tree's shared eliding
        // truncation, so an over-long label ends in `…` instead of a `Constraint::Length` cut
        // that says nothing (see [`TRIGGER_COL_WIDTH`]). The budget is the column's **stretched**
        // width ([`trigger_col_width`], the very number `column_constraint` lays out), not the
        // bare reserve: a label that elides at the floor renders whole once the column has grown
        // past it, instead of eliding inside a cell that has room for it.
        Column::Trigger => aligned_cell(
            Line::from(treeview::truncate_width(
                row.trigger.as_str(),
                trigger_col_width(term_w) as usize,
            )),
            col,
        ),
        // The `Liveness` cell is neutral in hue: the age reads plain, no per-cell tint or sigil
        // (ADR-0030 Decision 3 — no alarm-red). The one emphasis is an age **dim** — a `DIM`
        // patch over the row line when the age is stale (ADR-0030) — so a stale row recedes and a
        // just-active one keeps full weight. The per-cell style cascades over the line style like
        // `badge_style`, so it dims this cell alone — over the plain base as a `DarkGray` mute, on
        // the selection bar as a bar-legible `DIM` — disturbing no other cell and adding no hue.
        Column::Liveness => aligned_cell(Line::from(row.liveness.as_str()), col)
            .style(recede_style(row.liveness_stale, selected, palette)),
        // The `Next` cell dims through the same shared recede style: a far-future countdown
        // (past `NEXT_SOON_WINDOW`) recedes while an imminent one keeps full weight. The per-cell
        // style cascades over the row line/selection bar, dimming this cell alone.
        Column::Next => aligned_cell(Line::from(row.next.as_str()), col).style(recede_style(
            row.next_far,
            selected,
            palette,
        )),
    }
}

/// One neutral [`Row`] → a `ratatui` table row over the visible `cols`, styled by whether
/// it is `selected` (point 1) and tinted by its service state. The line carries
/// [`row_line_style`]: the selection emphasis plus a whole-row state recede (stopped
/// dark-gray + dim, **unselected only**; crashed/idle/live neutral), so the drained state reads
/// across the whole line. A crash is *not* whole-row-tinted — its red alarm lives in the
/// `state` cell's `badge_style` (the `✕ Crashed` badge) alone. The per-cell styles
/// ([`row_cell`]) still **cascade over** the line — the badge is the single source for the
/// `state` cell (its `badge_style` fg patches over the row tint); every
/// other cell inherits the row tint. The `Row` stays fully populated at every width: `cols`
/// alone decides which cells are emitted, and `term_w` only how wide the one cell that bounds
/// itself — `Trigger`, against [`trigger_col_width`] — may draw.
fn render_row<'a>(
    row: &'a Row,
    cols: &[Column],
    selected: bool,
    palette: Palette,
    term_w: u16,
) -> TableRow<'a> {
    // A peek row, the section's blank separator and the `Queues` section header are never the
    // cursor's row (the cursor skips all three) — one binding so the line style and the cells
    // cannot disagree about it.
    let selected = selected
        && !matches!(
            row.kind,
            RowKind::Peek { .. } | RowKind::Spacer | RowKind::QueuesHeader
        );
    // A service row takes its badge-tinted whole-line style; a group header has no badge, so
    // it takes the neutral selection style (no state tint), ADR-0066.
    let line_style = match row.kind {
        RowKind::Service { badge, .. } => row_line_style(badge, selected, palette),
        RowKind::Group { .. } => row_style(selected, palette),
        // A peek row is never the selected row (`selected` is forced false above), so it takes the
        // neutral unselected base — the dim/italic lives on the peek **body** span
        // ([`peek_prefix_spans`]), not on the whole line, so the leading group guide can read at
        // the connector's own full weight ([`connector_style`]) and never the placeholder's
        // italic. A real peek's cells are overpainted (Service emptied), so this base is invisible for it;
        // the `None` placeholder carries its dim+italic in the Service cell span.
        RowKind::Peek { .. } => row_style(selected, palette),
        // A lane row, the section header and its blank separator carry no badge, so like a
        // group header they take the neutral selection style — which is what makes a selected
        // lane row's bar read exactly as a selected service row's, band included
        // ([`render_queue_rows`] paints the same style across the whole table width).
        RowKind::Queue { .. } | RowKind::QueuesHeader | RowKind::Spacer => {
            row_style(selected, palette)
        }
    };
    TableRow::new(
        cols.iter()
            .map(|c| row_cell(row, *c, selected, palette, term_w)),
    )
    .style(line_style)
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
/// through each view's vertical split *and* the shared [`footer_rows`] height fn so the drawn
/// geometry and the computed geometry cannot drift. The
/// title `Paragraph` is still one `Line`; painted into a `TITLE_ROWS`-tall rect it lands on
/// row 0 and leaves row 1 blank for free (ratatui leaves untouched cells blank).
const TITLE_ROWS: u16 = 2;

/// The **list** view's title band: [`TITLE_ROWS`] plus the host-load strip on row 1
/// (ADR-0080), so the band reads title · strip · spacer. The strip row is reserved whether or
/// not a sample has landed, so the board never jumps a row when the first one arrives, and
/// the spacer's rationale ([`TITLE_ROWS`]) is unchanged — it still sits directly above the
/// column headers. List-only: the strip is global chrome and the list is where global chrome
/// lives, so the log, info and tree views keep [`TITLE_ROWS`] untouched.
const LIST_TITLE_ROWS: u16 = TITLE_ROWS + 1;

/// The footer rows the shell renders — the single source of truth for footer
/// geometry, shared by all four render fns and by [`draw_split`](Shell::draw_split)'s viewport stamp so the
/// stamped body height and the drawn footer height cannot disagree. A footer that marks its
/// category seams takes [`legend::grid_rows`]' column-grid ladder — the shortest rung that
/// fits the width, so a wide terminal spends fewer rows on chrome and a wide-but-short one
/// can duck under the cap by taking a shorter rung. Where not even the tallest rung fits, one
/// more rung comes first: the grid of the footer with its **unavailable cells shed**
/// ([`legend::shed_dim`]) — the dim cells go before the hotkeys hide, so a narrow (or short)
/// terminal keeps exactly the footer it had before those cells started holding their slots.
/// Only below *that* are the hotkeys **hidden** ([`legend::hidden_rows`], shed to the cap by
/// [`shed_hidden`]) rather than reflowed past the [`legend::grid_rows`] ceiling or truncated
/// mid-legend. A footer that carries no seam (the info view's globals, a flash, the filter
/// prompt) still takes [`legend::wrap_hints`] to the terminal width (the wrap math lives in
/// the pure `legend` module), truncated to the cap.
///
/// The cap is `term_h - TITLE_ROWS - FOOTER_BODY_FLOOR` rows (min 1), so a footer can never
/// eat past the [`FOOTER_BODY_FLOOR`] the body keeps under the pinned [`TITLE_ROWS`] title
/// band. **Pure**.
fn footer_rows(footer: &[Hint], width: u16, term_h: u16) -> Vec<Vec<Hint>> {
    let cap = term_h.saturating_sub(TITLE_ROWS + FOOTER_BODY_FLOOR).max(1) as usize;
    // The grid is unconditional wherever a rung fits — a narrow or short terminal is what
    // hides the hotkeys, never a wide one.
    if let Some(grid) = legend::grid_rows(footer, width as usize).filter(|rows| rows.len() <= cap) {
        return grid;
    }
    // The shed rung. The `cap` filter is load-bearing, not defensive: a *short* terminal must
    // still reach the hide (the shed grid is no shorter than the full one), and only this
    // keeps the footer under the body floor.
    if let Some(grid) = legend::grid_rows(&legend::shed_dim(footer), width as usize)
        .filter(|rows| rows.len() <= cap)
    {
        return grid;
    }
    // The hide runs on the **original** footer: its help cell is live regardless, and a shed
    // footer would only lose rows the hide keeps anyway.
    if let Some(rows) = legend::hidden_rows(footer) {
        return shed_hidden(rows, cap);
    }
    let mut rows = legend::wrap_hints(footer, width as usize);
    rows.truncate(cap);
    rows
}

/// Shed the hidden-hotkey footer ([`legend::hidden_rows`]) down to `cap` rows. The paint
/// order is header · notes · help, but the *ranking* under a squeeze is different: the note
/// rows go first (bottom-up), then the help row. The way **in** to the hotkeys outranks the
/// explanation of why a key is missing — so on a list selection, which carries no header, the
/// `? help` row is last standing; only a header an arm still carries (a confirmed filter's
/// needle) outranks it. Classifying by the row's single hint is total here — the hide shape is
/// built from exactly those three kinds.
fn shed_hidden(mut rows: Vec<Vec<Hint>>, cap: usize) -> Vec<Vec<Hint>> {
    while rows.len() > cap {
        let note = rows
            .iter()
            .rposition(|row| matches!(row.first(), Some(Hint::Note { .. })));
        let help = rows
            .iter()
            .rposition(|row| matches!(row.first(), Some(Hint::Key { .. })));
        match note.or(help) {
            Some(at) => {
                rows.remove(at);
            }
            // Only header rows left; the cap is 0-or-1 territory, so truncate and stop.
            None => rows.truncate(cap),
        }
    }
    rows
}

/// The height of a title-pinned **body** between the pinned title band and footer: the
/// terminal height minus the [`TITLE_ROWS`] title band (title + spacer) and the `footer_h`
/// footer rows — no outer frame rows. Saturating, so a tiny terminal floors to 0 rather than
/// underflowing. `footer_h` is the wrapped footer's row count ([`footer_rows`]), 1 in the
/// common fits-case. **Pure** — a test-only geometry twin of the `Layout`-driven
/// [`split_geometry`], used to compute a log-pane viewport in the render tests without a
/// terminal.
#[cfg(test)]
fn log_body_height(term_h: u16, footer_h: u16) -> usize {
    (term_h as usize).saturating_sub(TITLE_ROWS as usize + footer_h as usize) // title(TITLE_ROWS) + footer(footer_h)
}

/// The width of a log line's **content** ([`render_log_pane`]): the terminal width minus the
/// one-column scrollbar gutter on the right — no outer frame columns. Saturating, so a
/// 0-cell terminal floors to 0. **Pure** — unit-tested without a terminal.
fn log_content_width(term_w: u16) -> usize {
    (term_w as usize).saturating_sub(1) // scrollbar(1)
}

/// The width of a run-tree row's **content** ([`render_tree_pane`]): the terminal width minus
/// the one-column scrollbar gutter on the right — the width the pure layer budgets the
/// rail/label against, so it can never overwrite the drawn gutter. Saturating, so a
/// 0-cell terminal floors to 0. Mirrors [`log_content_width`]. **Pure** — unit-tested
/// without a terminal.
fn tree_content_width(term_w: u16) -> usize {
    (term_w as usize).saturating_sub(1) // scrollbar(1)
}

/// The shared dim-when-past-threshold style for the `Last Activity` **and** `Next` columns: a
/// cell that has **receded** past its window — a `Last Activity` age past
/// [`ACTIVITY_FRESH_WINDOW`](crate::layout::ACTIVITY_FRESH_WINDOW), or a `Next` countdown past
/// [`NEXT_SOON_WINDOW`](crate::layout::NEXT_SOON_WINDOW) — mutes to a `DarkGray` fg **and**
/// `Modifier::DIM`, else plain, so a receded row reads as a distinctly muted gray while a
/// full-weight one keeps the base (ADR-0030). One function so the two columns' dim look is a
/// single source and cannot drift. `DarkGray` is the same de-emphasis color the `Stopped` badge
/// uses, so it stays in the existing muted vocabulary.
///
/// The recede is **selection-aware**, because the same expression has to read on two very
/// different backgrounds. Off the bar (`!selected`, or any `NO_COLOR` row — there the selection
/// is `REVERSED`, no bar and no BOLD) it is `DarkGray` fg + `DIM`, exactly the base look. *On*
/// the color selection bar a `DarkGray` fg sinks into `SELECTION_BG` (the steel-blue
/// `Indexed(24)`) and the row's [`Modifier::BOLD`] unions in on top, so the cell reads as a
/// bold+dim muddle rather than a recede. There it drops the fg entirely — inheriting whatever
/// the row painted, which reads on the blue — and **removes** the row's BOLD, leaving the `DIM`
/// alone to carry the muting. Net on a selected row: a full-weight cell is bold on the bar
/// (loud), a receded one is dim on the bar (quiet but legible). The two legs are
/// **complementary**: with color off the bar the `DarkGray` fg carries the recede, and wherever
/// the fg is dropped (`NO_COLOR`, or the bar) the `DIM` still carries the signal, so the cue
/// rides the grayscale/weight ladder and survives (tui-style.md §5). **Pure** — unit-tested
/// without a terminal.
fn recede_style(recede: bool, selected: bool, palette: Palette) -> Style {
    if !recede {
        return Style::default();
    }
    let base = Style::default().add_modifier(Modifier::DIM);
    if selected && palette.on() {
        // On the bar: no fg of our own (inherit the row's, which reads on the blue) and cancel
        // the row's BOLD for this cell alone, so it reads quieter than its full-weight neighbours.
        base.remove_modifier(Modifier::BOLD)
    } else {
        // The muted role is the chosen shade; `crate::palette`'s `Hue::Muted` entry is the
        // single knob, for both depths at once. Resolved **ungated** — this is the one fg afkd
        // paints under `NO_COLOR` too, per the paragraph above.
        base.fg(palette.always_hue(Hue::Muted))
    }
}

/// The style for the overview list's **tree connectors** — a service row's `├─ `/`└─ `
/// ([`service_prefix_spans`]) and the group-continuation `│` on its peek rows
/// ([`peek_prefix_spans`]). One function, so the two surfaces that draw the same column cannot
/// drift into two weights.
///
/// The connector draws at **full weight**: [`Hue::Inherit`] — `Color::Reset`, the
/// terminal-default fg — under colour, plain under `NO_COLOR`, and an explicit removal of
/// [`Modifier::DIM`] on both legs. `Reset` rather than *no* fg because a bare unstyled span
/// would inherit a `Stopped` row's whole-line [`row_line_style`] mute through ratatui's
/// line→cell→span cascade;
/// naming the default explicitly is what escapes that tint. The `DIM` removal is that same
/// argument for the attribute half of the recede, which rides both `color` legs:
/// [`Style::patch`] applies `sub_modifier` before `add_modifier`, so a span-level removal really
/// does cancel the line's dim through the cascade. So the style is **fixed** w.r.t. the row's
/// [`Badge`]: a `Stopped` member's connector resolves exactly like an `Idle` sibling's and the
/// column keeps constant weight down the group — the property the connector span was peeled off
/// for in the first place. It sets no bg and adds no modifier, so a selected row's
/// [`SELECTION_BG`](crate::palette::SELECTION_BG) bar (and its BOLD) are inherited unchanged and
/// the connector stays legible on the bar. [`Hue::Inherit`] is the single knob for both
/// surfaces. **Pure** — unit-tested without a terminal.
fn connector_style(palette: Palette) -> Style {
    let base = Style::default().remove_modifier(Modifier::DIM);
    palette.hue(Hue::Inherit).map_or(base, |c| base.fg(c))
}

/// The accent style for a run-tree row's status glyph (ADR-0068), beside [`badge_style`].
/// The bold/dim **baseline** carries the signal with color off — a
/// failure (`✗`) or a recovered marker (`↻`) **bolds**, every quieter status **dims** — so
/// the `NO_COLOR` render still reads. When `color`, the hue layers on additively: `Ok`
/// green, `Failed`/`Killed` red, recovered yellow, and `Skipped`/`Running`/`Unknown` a
/// dim gray. All hue decisions live here, never on the neutral [`TreeRow`]. A `selected`
/// row also bolds (so the highlighted band moves as one), but keeps its hue. **Pure** —
/// unit-tested without a terminal.
fn status_style(status: NodeStatus, recovered: bool, selected: bool, palette: Palette) -> Style {
    let loud = recovered || matches!(status, NodeStatus::Failed | NodeStatus::Killed);
    // A selected row bolds `ST` too — so the highlighted band moves as one — but keeps its
    // hue: selection changes weight, never the row's green/red/yellow signal.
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
            NodeStatus::Skipped | NodeStatus::Running | NodeStatus::Unknown => Hue::Muted,
        }
    };
    palette.hue(role).map_or(base, |c| base.fg(c))
}

/// The style for a run-tree row's `OUT`/`TOOK` rail cells (ADR-0068). Unselected: **dim**,
/// no hue — the rail's cost/size is quiet metadata. Selected: the label's own selection
/// style ([`tree_label_style`] — **bold**, plus `White` under `color`), so the whole row's
/// brightness moves together and there is no dim gutter through the highlighted band. The
/// `White` is a *selection* brightness (shared with the label), not a status hue: `ST`
/// remains the only cell carrying green/red/yellow (§4).
fn rail_cell_style(selected: bool, palette: Palette) -> Style {
    if selected {
        tree_label_style(true, palette)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

/// The style for a run-tree row's **gutter** (guides/connector/chevron/icon, ADR-0068):
/// **dim**, no hue — the connectors are structural scaffolding, quieter than the label.
fn gutter_style(_palette: Palette) -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// The style for a run-tree row's **label** (ADR-0068 §4): **normal** unselected (so it
/// reads at full weight against the dim gutter/rail), and **bold** — plus `White` when
/// `color` — under the cursor, so the selection stays visible without the whole-row DIM the
/// list uses. Distinct from [`row_style`], which dims *un*selected rows.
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

/// Whether a new heartbeat bucket has begun: the current [`sample_bucket`] is past the last
/// one `painted`. Pulled out as a pure decision so [`Shell::draw`] and the loop's
/// [`heartbeat_due`](Shell::heartbeat_due) read one tested clock rather than burying it in
/// the effectful draw (the clock — `now` — is still supplied by the shell).
fn bucket_due(anchor: Instant, now: Instant, painted: u64, cadence: Duration) -> bool {
    sample_bucket(anchor, now, cadence) > painted
}

/// The instant a redraw should render against: the raw `now` iff a new heartbeat bucket has
/// begun since the frame currently on screen (`painted`), otherwise the held `render_now`
/// unchanged. Single source of truth for "advance the render clock iff a new bucket rolled",
/// so it fires in lockstep with [`bucket_due`]/[`heartbeat_due`](Shell::heartbeat_due) — a
/// nav/event redraw inside a bucket keeps the held instant (timers stay put), a redraw across a
/// bucket boundary jumps forward exactly one bucket (timers tick 1 Hz). **Pure**, so unit-tested
/// directly.
fn quantized_render_clock(
    anchor: Instant,
    now: Instant,
    painted: u64,
    render_now: Instant,
    cadence: Duration,
) -> Instant {
    if bucket_due(anchor, now, painted, cadence) {
        now
    } else {
        render_now
    }
}

/// The **civil** stamp a redraw should render its ticking TOOK cells against: the `fresh`
/// `now_local()` read iff a new heartbeat bucket has begun since the frame currently on screen
/// (`painted`), otherwise the `held` stamp unchanged. The civil twin of
/// [`quantized_render_clock`] — same [`bucket_due`] decision, so the two clock domains
/// (monotonic `Instant` for the list's Liveness/Elapsed/Next columns, civil [`StampTime`] for
/// the peek/tree TOOK) can never drift: a nav/event redraw inside a bucket holds *both* (no
/// time-derived cell on the frame moves), a redraw across a boundary releases both. **Pure**, so
/// unit-tested directly.
fn quantized_civil_clock(
    anchor: Instant,
    now: Instant,
    painted: u64,
    held: StampTime,
    fresh: StampTime,
    cadence: Duration,
) -> StampTime {
    if bucket_due(anchor, now, painted, cadence) {
        fresh
    } else {
        held
    }
}

/// Translate a terminal event to a [`Control`]: a key routes through [`translate_key`],
/// a **resize** asks for a repaint, and nothing else is actionable. **Pure** (no terminal,
/// no shell state), so [`poll_control`](Shell::poll_control) keeps only the effects and the
/// decision is unit-tested directly.
///
/// The resize arm sits **outside** every surface gate on purpose: `translate_key` routes
/// through the confirm modal, the help overlay and the filter-typing capture, all of which
/// swallow keys they do not bind — and a resize is not a key, so none of them may swallow
/// it. The `(w, h)` payload is dropped deliberately: [`draw`](Shell::draw) re-reads the real
/// geometry through `self.terminal.size()` and ratatui's `autoresize`, so the event is a pure
/// "you are stale" signal. Mouse/paste/focus events never arrive — `TermGuard::enter`
/// turns on raw mode and the alternate screen only, no mouse capture and no focus or
/// bracketed-paste reporting — so their arm is kept inert, for exhaustiveness.
#[allow(clippy::too_many_arguments)]
fn translate_event(
    keymap: &Keymap,
    is_confirm: bool,
    is_help: bool,
    is_typing: bool,
    is_log: bool,
    is_info: bool,
    is_tree: bool,
    on_queue_row: bool,
    event: Event,
) -> Control {
    match event {
        Event::Key(key) => translate_key(
            keymap,
            is_confirm,
            is_help,
            is_typing,
            is_log,
            is_info,
            is_tree,
            on_queue_row,
            key,
        ),
        Event::Resize(_, _) => Control::Redraw,
        _ => Control::Continue,
    }
}

/// Translate a key event to a [`Control`], dispatching on which surface owns the keys.
/// Precedence (highest first): the **confirm** modal, the **help** overlay,
/// then the base views (**log**, **info**, filter **typing**, **list**). The confirm modal
/// and the help overlay are *capturing* — while one is up the whole key event routes
/// through its translator, which binds only its own dismiss/confirm keys and returns
/// [`Control::Continue`] for everything else. The confirm modal is checked **first** so a
/// key meant for it can never leak to another surface (Decision 2). **Pure** (no terminal,
/// no shell state), so it is unit-tested directly. The emitted [`UiIntent`]s are applied to
/// the model by the caller.
#[allow(clippy::too_many_arguments)]
fn translate_key(
    keymap: &Keymap,
    is_confirm: bool,
    is_help: bool,
    is_typing: bool,
    is_log: bool,
    is_info: bool,
    is_tree: bool,
    on_queue_row: bool,
    key: KeyEvent,
) -> Control {
    if is_confirm {
        // The confirm modal captures the whole surface: only y/n/Esc act; every other key is
        // inert (a stray key must never confirm a run or force — a hard gate).
        translate_confirm_key(keymap, key)
    } else if is_help {
        // The `?` help overlay captures the surface: only `?`/Esc dismiss it.
        translate_help_key(keymap, key)
    } else if is_log || is_tree {
        // The combined run view owns the whole key surface while open (ADR-0071); like the
        // info view it is a list-only affordance, so `is_typing` cannot be set here. The
        // pane-focus flags (`is_tree` = tree pane focused, else the log pane) route nav to the
        // focused pane — their disjunction is "the run view is open".
        translate_split_key(keymap, is_tree, key)
    } else if is_info {
        // The info view likewise owns its key surface while open (ADR-0030); it is a
        // list-only affordance, so `is_typing` cannot be set here either.
        translate_info_key(keymap, key)
    } else if is_typing {
        // Filter *typing* is the one non-rebindable surface (keybindings slice 2): every
        // printable key is literal input, so it takes no keymap.
        translate_filter_key(key)
    } else {
        translate_list_key(keymap, on_queue_row, key)
    }
}

/// Bridge a crossterm [`KeyEvent`] to a config [`KeyChord`], or `None` for a key with no
/// binding vocabulary (F-keys, Home/End/Insert/Delete, …) — an inert key. `config` must not
/// know crossterm, so this crossterm→chord translation lives here in the shell. The `ctrl`
/// modifier carries through; the spacebar maps to the named `space` key (the table spells it
/// that way — a literal space glyph is not `ascii_graphic`), and every other printable char
/// passes through as-is (crossterm already delivers the shifted glyph, e.g. `H`).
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

/// The [`Control`] a resolved `global` action emits, live in every base view
/// (quit/reload/help). The `_` arm can only fire if slice 1's table grew a `global` action
/// the shell forgot to wire — the retained per-key default assertions would redden.
fn global_control(action: &str) -> Control {
    match action {
        "quit" => Control::Quit,
        "reload" => Control::Reload,
        "help" => Control::Intent(UiIntent::HelpToggle),
        _ => Control::Continue,
    }
}

/// The [`Control`] a resolved `overview` (list) action emits. `s`/`x`/`r`/`t` are emitted
/// neutrally (the app gates/resolves them by the selected service's state); the rest are
/// pure [`UiIntent`]s the caller applies to the model.
fn overview_control(action: &str) -> Control {
    match action {
        "service_start" => Control::StartSelected,
        "service_stop" => Control::StopSelected,
        "service_run" => Control::RunSelected,
        "service_restart" => Control::RestartSelected,
        // A **service** row's Enter/Space toggles its activity peek; a **group** header
        // toggles its collapse — the model dispatches on the selected row kind.
        "service_peek" => Control::Intent(UiIntent::ToggleCollapse),
        // `o` drills into the selected service's run tree — the default run view (ADR-0068
        // amendment; the old peer `e` open is retired). Unconditional: `TreeOpen` needs no trace.
        "show_output" => Control::Intent(UiIntent::TreeOpen),
        "show_info" => Control::Intent(UiIntent::InfoToggle),
        "group_collapse" => Control::Intent(UiIntent::GroupCollapse),
        "group_expand" => Control::Intent(UiIntent::GroupExpand),
        "group_collapse_all" => Control::Intent(UiIntent::GroupCollapseAll),
        "group_expand_all" => Control::Intent(UiIntent::GroupExpandAll),
        // `v` flips the whole list between the flat, fully-qualified list it boots on and the
        // grouped tree — a pure view toggle, so it needs no selection.
        "view" => Control::Intent(UiIntent::ViewToggle),
        "up" => Control::Intent(UiIntent::SelectUp),
        "down" => Control::Intent(UiIntent::SelectDown),
        // The list is a **static** table, so `last` is the last row here — unlike a tail-able
        // stream (log/tree), where the frontier engages follow. `first` is uniformly top.
        "first" => Control::Intent(UiIntent::SelectFirst),
        "last" => Control::Intent(UiIntent::SelectLast),
        "filter" => Control::Intent(UiIntent::FilterBegin),
        // Esc with no typing in progress clears an Active filter (a no-op if Off).
        "filter_clear" => Control::Intent(UiIntent::FilterClear),
        // `b` lenses the board to the services that are working or crashed — like `view` a
        // pure display toggle, so it needs no selection, never reaches the daemon, and is not
        // one of the verbs the drain refuses.
        "filter_busy" => Control::Intent(UiIntent::FilterBusyToggle),
        // `+`/`-` move the selected service's **queue lane**, not the service — emitted
        // neutrally like `s`/`x`/`r`/`t`, with the app resolving the lane off the selected
        // card and gating a selection that names none.
        "queue_widen" => Control::QueueWiden,
        "queue_narrow" => Control::QueueNarrow,
        _ => Control::Continue,
    }
}

/// The [`Control`] a resolved `queues` action emits: the two lane verbs a `Queues` row
/// spends. They resolve to the **same** [`Control::QueueNarrow`]/[`Control::QueueWiden`] the
/// overview's `+`/`-` emit, so the drain gate ([`quitting_refuses`]), the app's dispatch arm
/// and the flash path are one implementation, not two — only the scope the chord is looked up
/// in differs, and with it which target the app resolves.
fn queues_control(action: &str) -> Control {
    match action {
        "narrow" => Control::QueueNarrow,
        "widen" => Control::QueueWiden,
        _ => Control::Continue,
    }
}

/// The [`Control`] a resolved `output` frame action emits (ADR-0071): focus/scope are
/// live whichever pane is shown; `back` leaves the whole run view for the list.
fn output_frame_control(action: &str) -> Control {
    match action {
        "focus_next" => Control::Intent(UiIntent::RunFocusToggle),
        "scope" => Control::Intent(UiIntent::RunScopeToggle),
        "back" => Control::Intent(UiIntent::TreeExit),
        _ => Control::Continue,
    }
}

/// The [`Control`] a resolved `output.tree` pane action emits (ADR-0071). The tree is a
/// tail-able **stream**, so `follow_frontier` engages follow — unlike the static list.
fn output_tree_control(action: &str) -> Control {
    match action {
        "up" => Control::Intent(UiIntent::TreeCursorUp),
        "down" => Control::Intent(UiIntent::TreeCursorDown),
        "toggle" => Control::Intent(UiIntent::TreeToggleCollapse),
        "collapse" => Control::Intent(UiIntent::TreeCollapse),
        "expand" => Control::Intent(UiIntent::TreeExpand),
        "first" => Control::Intent(UiIntent::TreeFirst),
        "follow" => Control::Intent(UiIntent::TreeFollowToggle),
        "follow_frontier" => Control::Intent(UiIntent::TreeFollowFrontier),
        "expand_all" => Control::Intent(UiIntent::TreeExpandAll),
        "collapse_all" => Control::Intent(UiIntent::TreeCollapseAll),
        _ => Control::Continue,
    }
}

/// The [`Control`] a resolved `output.log` pane action emits (ADR-0071). `i` is deliberately
/// unbound (it never scrolls — the headline bug fix); `h`/`l` are unbound (the log wraps and
/// never truncates, so it has no horizontal axis).
fn output_log_control(action: &str) -> Control {
    match action {
        "up" => Control::Intent(UiIntent::LogScrollUp),
        "down" => Control::Intent(UiIntent::LogScrollDown),
        "half_up" => Control::Intent(UiIntent::LogHalfPageUp),
        "half_down" => Control::Intent(UiIntent::LogHalfPageDown),
        "page_up" => Control::Intent(UiIntent::LogPageUp),
        "page_down" => Control::Intent(UiIntent::LogPageDown),
        "top" => Control::Intent(UiIntent::LogTop),
        "bottom" => Control::Intent(UiIntent::LogBottom),
        "follow" => Control::Intent(UiIntent::LogFollowToggle),
        _ => Control::Continue,
    }
}

/// Confirm modal keys (ADR-0026): `accept` accepts the pending action, `cancel` cancels
/// (both drawn from the `confirm` scope). **Every other key is inert** — a stray key must
/// never confirm a run or force, so the modal is a hard gate. Capturing: `global` is *not*
/// consulted (quit/reload/help must not leak through the overlay), and nothing passes to
/// another surface.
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

/// Help-overlay keys: the `global.help` chord toggles it back off and a built-in `Esc`
/// closes it; everything else is captured (returns [`Control::Continue`]) so a key meant to
/// dismiss help never falls through to the base view. Only `help` from the `global` scope is
/// consulted — quit/reload stay inert while the overlay is up. The toggles ride the
/// [`UiIntent`] path so they reuse `apply_intent`'s plumbing.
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

/// Info-view keys (ADR-0030): the `global` keys (quit/reload/help) live in every base view,
/// then the `info` scope's `back` returns to the list. Everything else is inert — the info
/// view is a static detail page with no scroll surface. Emits pure [`UiIntent`]s / controls
/// the caller applies. (`back` covers both `i` and `Esc`; both return to the list — the
/// `info.back` action collapses the old `InfoToggle`/`InfoExit` split, which behaved
/// identically in the info view: both run `exit_info_view`.)
fn translate_info_key(keymap: &Keymap, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    if let Some(action) = keymap.action_for(Scope::Global, chord) {
        return global_control(action);
    }
    match keymap.action_for(Scope::Info, chord) {
        Some("back") => Control::Intent(UiIntent::InfoExit),
        _ => Control::Continue,
    }
}

/// Combined run-view keys (ADR-0071): the `global` keys first (quit/reload/help), then the
/// `output` frame (focus/scope/back), then the **shown** pane
/// ([`Scope::OutputTree`] when `tree_focused`, else [`Scope::OutputLog`]). Frame-before-pane
/// preserves today's ordering; a valid keymap cannot collide the two, since the `output`
/// frame folds into both pane contexts at load-validate time. The pane guards in the model
/// make an intent a no-op unless its pane is shown, so a stray key can never cross panes.
fn translate_split_key(keymap: &Keymap, tree_focused: bool, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    if let Some(action) = keymap.action_for(Scope::Global, chord) {
        return global_control(action);
    }
    if let Some(action) = keymap.action_for(Scope::Output, chord) {
        return output_frame_control(action);
    }
    let (scope, resolve): (Scope, fn(&str) -> Control) = if tree_focused {
        (Scope::OutputTree, output_tree_control)
    } else {
        (Scope::OutputLog, output_log_control)
    };
    match keymap.action_for(scope, chord) {
        Some(action) => resolve(action),
        None => Control::Continue,
    }
}

/// List-mode keys (not typing): the `global` keys (quit/reload/help) live in every base
/// view, then — while the cursor sits on a **queue-lane** row (`on_queue_row`) — the `queues`
/// scope, then the `overview` scope (start/stop/run/restart, movement, first/last, group
/// fold, filter, info/output drill). Emits neutral controls (`s`/`x`/`r`/`t`, resolved
/// app-side) and pure [`UiIntent`]s the caller applies to the model.
///
/// The two-step lookup is the shape [`translate_split_key`] already uses for the output
/// frame against its panes: `queues` **shadows** `overview` on a lane row and falls through to
/// it on a miss, so `h`/`l` move the lane there while every other overview key — movement,
/// the filter, the view toggle — keeps working. An unbound `queues.narrow` therefore falls
/// through to `overview.group_collapse`, which a lane row has no group to fold.
fn translate_list_key(keymap: &Keymap, on_queue_row: bool, key: KeyEvent) -> Control {
    let Some(chord) = chord_of(key) else {
        return Control::Continue;
    };
    if let Some(action) = keymap.action_for(Scope::Global, chord) {
        return global_control(action);
    }
    if on_queue_row {
        if let Some(action) = keymap.action_for(Scope::Queues, chord) {
            return queues_control(action);
        }
    }
    match keymap.action_for(Scope::Overview, chord) {
        Some(action) => overview_control(action),
        None => Control::Continue,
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
    use ratatui::style::Color;

    use super::*;
    use crate::keys::testkit::{assert_no_literal_key_survives, keymap_of, stock, total_rebind};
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

    /// Translate in list mode (the common case): no overlay, not typing, not in the
    /// log/info/tree view. Against the stock default keymap.
    fn list(key: KeyEvent) -> Control {
        list_with(&Keymap::default(), key)
    }

    /// Translate in list mode against an arbitrary `keymap` (the rebind tests' seam), with
    /// the cursor on a **service/group** row (not a `Queues` lane row).
    fn list_with(keymap: &Keymap, key: KeyEvent) -> Control {
        translate_key(keymap, false, false, false, false, false, false, false, key)
    }

    /// Translate in list mode with the cursor on a **queue-lane** row — the flag the app
    /// sources from `model.selected_queue().is_some()`. Against the stock default keymap.
    fn list_on_lane(key: KeyEvent) -> Control {
        list_on_lane_with(&Keymap::default(), key)
    }

    /// [`list_on_lane`] against an arbitrary `keymap`.
    fn list_on_lane_with(keymap: &Keymap, key: KeyEvent) -> Control {
        translate_key(keymap, false, false, false, false, false, false, true, key)
    }

    /// Translate while the model reports it is mid-filter-typing.
    fn typing(key: KeyEvent) -> Control {
        translate_key(
            &Keymap::default(),
            false,
            false,
            true,
            false,
            false,
            false,
            false,
            key,
        )
    }

    /// Translate while the log view is open (ADR-0027). Against the stock default keymap.
    fn logview(key: KeyEvent) -> Control {
        logview_with(&Keymap::default(), key)
    }

    /// Translate while the log view is open against an arbitrary `keymap`.
    fn logview_with(keymap: &Keymap, key: KeyEvent) -> Control {
        translate_key(keymap, false, false, false, true, false, false, false, key)
    }

    /// Translate while the info view is open (ADR-0030).
    fn infoview(key: KeyEvent) -> Control {
        translate_key(
            &Keymap::default(),
            false,
            false,
            false,
            false,
            true,
            false,
            false,
            key,
        )
    }

    /// Translate while the run-tree view is open (ADR-0068). Against the stock default keymap.
    fn treeview(key: KeyEvent) -> Control {
        treeview_with(&Keymap::default(), key)
    }

    /// Translate while the run-tree view is open against an arbitrary `keymap`.
    fn treeview_with(keymap: &Keymap, key: KeyEvent) -> Control {
        translate_key(keymap, false, false, false, false, false, true, false, key)
    }

    /// Translate while the `?` help overlay is open: the capturing surface. Against the
    /// stock default keymap.
    fn help(key: KeyEvent) -> Control {
        help_with(&Keymap::default(), key)
    }

    /// Translate while the `?` help overlay is open against an arbitrary `keymap`.
    fn help_with(keymap: &Keymap, key: KeyEvent) -> Control {
        translate_key(keymap, false, true, false, false, false, false, false, key)
    }

    /// Translate while the confirm modal is up (ADR-0026): the capturing surface,
    /// checked first of all.
    fn confirm(key: KeyEvent) -> Control {
        translate_key(
            &Keymap::default(),
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            key,
        )
    }

    /// One key surface as `translate_event` takes it:
    /// `(is_confirm, is_help, is_typing, is_log, is_info, is_tree)`.
    type Surface = (bool, bool, bool, bool, bool, bool);

    /// Every key surface as a [`Surface`] tuple — the same tuples the
    /// `list`/`logview`/`treeview`/`infoview`/`typing`/`help`/`confirm` helpers above hand
    /// `translate_key`, carrying a name for the failure message.
    const SURFACES: [(&str, Surface); 7] = [
        ("list", (false, false, false, false, false, false)),
        ("log view", (false, false, false, true, false, false)),
        ("run tree", (false, false, false, false, false, true)),
        ("info view", (false, false, false, false, true, false)),
        ("filter typing", (false, false, true, false, false, false)),
        ("help overlay", (false, true, false, false, false, false)),
        ("confirm modal", (true, false, false, false, false, false)),
    ];

    /// Translate a whole terminal `event` in one of the [`SURFACES`] tuples, against the
    /// stock default keymap.
    fn event_in(surface: Surface, event: Event) -> Control {
        let (is_confirm, is_help, is_typing, is_log, is_info, is_tree) = surface;
        translate_event(
            &Keymap::default(),
            is_confirm,
            is_help,
            is_typing,
            is_log,
            is_info,
            is_tree,
            false,
            event,
        )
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
        for (surface, flags) in SURFACES {
            for (w, h) in geometries {
                assert_eq!(
                    event_in(flags, Event::Resize(w, h)),
                    Control::Redraw,
                    "a {w}x{h} resize must repaint the {surface}"
                );
            }
            // The non-goal, pinned: nothing else the terminal can send is actionable. Focus
            // reporting is never enabled (`TermGuard::enter`), so this arm stays inert.
            assert_eq!(
                event_in(flags, Event::FocusGained),
                Control::Continue,
                "a focus event stays inert in the {surface}"
            );
        }

        // Keys still route through `translate_key` untouched — asserted against that function's
        // own output over the same input (not a hand-written expectation), so the lift out of
        // `poll_control` is pinned as behaviour-preserving in every surface…
        for (surface, flags) in SURFACES {
            let (is_confirm, is_help, is_typing, is_log, is_info, is_tree) = flags;
            for k in [key('q'), key('y'), key('/'), ctrl('c'), code(KeyCode::Esc)] {
                assert_eq!(
                    event_in(flags, Event::Key(k)),
                    translate_key(
                        &Keymap::default(),
                        is_confirm,
                        is_help,
                        is_typing,
                        is_log,
                        is_info,
                        is_tree,
                        false,
                        k,
                    ),
                    "{k:?} in the {surface} must translate as it always did"
                );
            }
        }
        // …and that delegation is not vacuous: the two ends of the precedence chain still
        // resolve to the controls they always did.
        let flags_of = |name: &str| SURFACES.iter().find(|(n, _)| *n == name).unwrap().1;
        assert_eq!(
            event_in(flags_of("list"), Event::Key(key('q'))),
            Control::Quit
        );
        assert_eq!(
            event_in(flags_of("confirm modal"), Event::Key(key('y'))),
            Control::ConfirmAccepted
        );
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
    fn confirm_modal_only_y_accepts_n_esc_cancel_else_inert() {
        // The confirm modal is a hard gate (ADR-0026, Decision 2): `y` accepts, `n`/`Esc`
        // cancel, and EVERY other key is inert — a stray key must never confirm a run or a
        // force (mashing `x`/`t` cannot skip the confirmation).
        assert_eq!(confirm(key('y')), Control::ConfirmAccepted);
        assert_eq!(confirm(key('n')), Control::ConfirmCancelled);
        assert_eq!(confirm(code(KeyCode::Esc)), Control::ConfirmCancelled);
        // Stray keys (even `x`/`q`/Ctrl-C) are captured, not acted on.
        assert_eq!(confirm(key('x')), Control::Continue);
        assert_eq!(confirm(key('q')), Control::Continue);
        assert_eq!(confirm(ctrl('c')), Control::Continue);
        assert_eq!(confirm(key('z')), Control::Continue);
    }

    #[test]
    fn confirm_modal_outranks_every_other_surface() {
        // The confirm flag is checked FIRST in `translate_key`, so even with the help/log/
        // info/tree/typing flags also set — and the cursor parked on a queue-lane row — a `y`
        // routes to the modal's confirm; the modal is the top-precedence capturing overlay
        // (Decision 2). The lane flag is a *list-mode* refinement, so it must not outrank an
        // overlay any more than the overview scope it shadows does.
        assert_eq!(
            translate_key(
                &Keymap::default(),
                true,
                true,
                true,
                true,
                true,
                true,
                true,
                key('y')
            ),
            Control::ConfirmAccepted,
        );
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
        assert_eq!(list(key('t')), Control::RunSelected);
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
        assert_eq!(list(key('t')), Control::RunSelected);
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
        // Ctrl-U/Ctrl-D are unbound in the list — half-page paging belongs to the long,
        // scrollable log only, not this short navigable table (`g`/`G` cover it).
        assert_eq!(list(ctrl('u')), Control::Continue);
        assert_eq!(list(ctrl('d')), Control::Continue);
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
        // L/H bulk-fold every group (the shifted twin of `l`/`h`, mirroring the run tree).
        assert_eq!(list(key('L')), Control::Intent(UiIntent::GroupExpandAll));
        assert_eq!(list(key('H')), Control::Intent(UiIntent::GroupCollapseAll));
        // The old `E`/`C` bindings are now inert (clean switch, no aliases).
        assert_eq!(list(key('E')), Control::Continue);
        assert_eq!(list(key('C')), Control::Continue);
        assert_eq!(list(key('/')), Control::Intent(UiIntent::FilterBegin));
        assert_eq!(list(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(
            list(code(KeyCode::Esc)),
            Control::Intent(UiIntent::FilterClear)
        );
    }

    #[test]
    fn v_toggles_the_view_and_moves_with_a_rebind() {
        // `v` emits the view toggle, and `f` — which used to carry it — is now
        // inert in the overview (no alias, ADR-0069; it stays `follow` in the two output scopes,
        // pinned below). A `keys {}` block that moves the action takes the glyph with it: the
        // stock `v` goes inert and the new one fires.
        assert_eq!(list(key('v')), Control::Intent(UiIntent::ViewToggle));
        assert_eq!(list(key('f')), Control::Continue);
        let km = keymap_of("keys { overview { view [ \"F\" ] } }");
        assert_eq!(list_with(&km, key('v')), Control::Continue);
        assert_eq!(
            list_with(&km, key('F')),
            Control::Intent(UiIntent::ViewToggle)
        );
    }

    #[test]
    fn b_toggles_the_busy_lens_and_the_typing_surface_owns_it_first() {
        // `b` on the list emits the lens toggle, and a `keys {}` block
        // that moves the action takes the dispatch with it — the stock `b` goes inert and the
        // rebound glyph fires. While the filter prompt is open the typing surface owns the
        // keyboard (`translate_key` checks `is_typing` *before* the overview lookup), so the
        // same key types a `b` into the needle instead of lensing the board.
        assert_eq!(list(key('b')), Control::Intent(UiIntent::FilterBusyToggle));
        assert_eq!(
            typing(key('b')),
            Control::Intent(UiIntent::FilterPush('b')),
            "the needle gets the keystroke, not the lens",
        );
        let km = keymap_of("keys { overview { filter_busy [ \"F\" ] } }");
        assert_eq!(list_with(&km, key('b')), Control::Continue);
        assert_eq!(
            list_with(&km, key('F')),
            Control::Intent(UiIntent::FilterBusyToggle)
        );
    }

    #[test]
    fn the_lane_keys_dispatch_from_the_list_and_the_typing_surface_owns_them_first() {
        // `+`/`-` emit the two neutral lane controls from the list (the app resolves the
        // selected card's lane and gates a selection that names none), and a `keys {}` block
        // that moves either action takes dispatch with it — the stock glyph goes inert and the
        // rebound one fires.
        assert_eq!(list(key('+')), Control::QueueWiden);
        assert_eq!(list(key('-')), Control::QueueNarrow);

        // While the filter prompt is open the typing surface owns the keyboard
        // (`translate_key` checks `is_typing` *before* the overview lookup, the rule `b`
        // already rides), so both go into the needle instead of moving a lane. That matters
        // more here than for a letter: `-` and `+` are ordinary characters in a service name.
        assert_eq!(typing(key('+')), Control::Intent(UiIntent::FilterPush('+')));
        assert_eq!(typing(key('-')), Control::Intent(UiIntent::FilterPush('-')));

        let km = keymap_of("keys { overview { queue_widen [ \"W\" ]; queue_narrow [ \"N\" ] } }");
        assert_eq!(list_with(&km, key('+')), Control::Continue);
        assert_eq!(list_with(&km, key('-')), Control::Continue);
        assert_eq!(list_with(&km, key('W')), Control::QueueWiden);
        assert_eq!(list_with(&km, key('N')), Control::QueueNarrow);

        // Bound to nothing, the glyph is inert and nothing else picks it up.
        let none = keymap_of("keys { overview { queue_widen [ ]; queue_narrow [ ] } }");
        assert_eq!(list_with(&none, key('+')), Control::Continue);
        assert_eq!(list_with(&none, key('-')), Control::Continue);

        // A quit serves a lane width (ADR-0026, 2026-10-07): a lane whose services' band has
        // not been reached still runs work, so `quitting_refuses` lets both through — the
        // display side's `REFUSED_WHILE_QUITTING` and the dispatch gate read one table.
        assert!(!quitting_refuses(&Control::QueueWiden));
        assert!(!quitting_refuses(&Control::QueueNarrow));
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
        // Ctrl-U/Ctrl-D are unbound in the tree — half-page paging belongs to the long,
        // scrollable log pane only, not this short navigable tree (`g`/`G` cover it).
        assert_eq!(treeview(ctrl('u')), Control::Continue);
        assert_eq!(treeview(ctrl('d')), Control::Continue);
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
            Control::Intent(UiIntent::TreeExit),
            "o backs the whole run view out to the list (ADR-0071; the node→log drill is retired)"
        );
        assert_eq!(
            treeview(code(KeyCode::Tab)),
            Control::Intent(UiIntent::RunFocusToggle),
            "Tab switches pane focus (ADR-0071)"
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
        // Expand-all is `L`, collapse-all is `H` (the shifted twin of `l`/`h`, matching the list
        // view); the old `E`/`C`/`A` bindings are now inert (clean switch, no aliases).
        assert_eq!(treeview(key('L')), Control::Intent(UiIntent::TreeExpandAll));
        assert_eq!(
            treeview(key('H')),
            Control::Intent(UiIntent::TreeCollapseAll)
        );
        assert_eq!(treeview(key('E')), Control::Continue);
        assert_eq!(treeview(key('C')), Control::Continue);
        assert_eq!(treeview(key('A')), Control::Continue);
        assert_eq!(treeview(key('?')), Control::Intent(UiIntent::HelpToggle));
        assert_eq!(treeview(key('q')), Control::Quit);
        assert_eq!(treeview(ctrl('c')), Control::Quit);
        assert_eq!(treeview(ctrl('r')), Control::Reload);
        // `z` is unbound since the zoom mode was retired (ADR-0076) — inert, like the `E`/`C`/
        // `A` retired keys above, not re-bound to anything.
        assert_eq!(treeview(key('z')), Control::Continue);
        // `s` scopes the log to the tree cursor's node (ADR-0071 slice C) — a shared frame key,
        // so it runs under the tree focus too (and from there also shows the log).
        assert_eq!(
            treeview(key('s')),
            Control::Intent(UiIntent::RunScopeToggle)
        );
        // An unbound key is inert (never falls through to the list).
        assert_eq!(treeview(key('x')), Control::Continue);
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
        // ADR-0071 log-**pane** key table: k/j (not i) scroll, Ctrl-U/D half-page, PgUp/PgDn
        // page, g/G top/bottom, f follow. The surface-wide keys are handled before the pane
        // nav: `o`/`Esc` back the whole run view out to the list, `Tab` switches focus.
        assert_eq!(logview(key('o')), Control::Intent(UiIntent::TreeExit));
        assert_eq!(
            logview(code(KeyCode::Tab)),
            Control::Intent(UiIntent::RunFocusToggle)
        );
        // `h`/`l` are intentionally unbound in the log: it wraps and never truncates, so it
        // has no horizontal axis. The asymmetry with the list/tree (`h`/`l` collapse/
        // expand there) is by design — pinned here so a future reader does not "fix" it.
        assert_eq!(logview(key('h')), Control::Continue);
        assert_eq!(logview(key('l')), Control::Continue);
        assert_eq!(
            logview(code(KeyCode::Esc)),
            Control::Intent(UiIntent::TreeExit)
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
        // `s` is the cross-pane log-scope toggle (ADR-0071 slice C) — reachable under the log
        // focus too, so un-scope never needs a Tab back to the tree.
        assert_eq!(logview(key('s')), Control::Intent(UiIntent::RunScopeToggle));
    }

    #[test]
    fn i_opens_the_info_view_from_the_list() {
        // ADR-0030: `i` in the list view toggles into the selected service's info page.
        assert_eq!(list(key('i')), Control::Intent(UiIntent::InfoToggle));
    }

    #[test]
    fn info_view_keys_map_to_info_intents() {
        // ADR-0030 info-view key table: `i`/`Esc` exit, `q`/Ctrl-C quit, `Ctrl-R` reload,
        // `?` help; the old `Q` is inert. Both `i` and `Esc` emit `InfoExit`: the keymap's
        // single `info.back` action (bound `i esc`) collapses the old `InfoToggle`/`InfoExit`
        // split, which behaved identically in the info view (both run `exit_info_view`).
        assert_eq!(infoview(key('i')), Control::Intent(UiIntent::InfoExit));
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
        // With `is_info` set, `i`/`Esc` route through the info table (not the list table) —
        // both back out to the list via the `info.back` action (`InfoExit`).
        assert_eq!(infoview(key('i')), Control::Intent(UiIntent::InfoExit));
        assert_eq!(
            infoview(code(KeyCode::Esc)),
            Control::Intent(UiIntent::InfoExit)
        );
    }

    #[test]
    fn chord_of_maps_the_subtle_keys() {
        // The two subtle crossterm→chord cases (keybindings slice 2): the spacebar is the
        // NAMED `space` key (the table spells it that way — a literal space glyph is not
        // ascii-graphic), and a shifted letter arrives as its shifted glyph (`H`, matching
        // the `group_collapse_all` binding).
        assert_eq!(
            chord_of(key(' ')),
            Some(afkd_config::KeyChord {
                ctrl: false,
                key: KeyToken::Named(NamedKey::Space),
            })
        );
        assert_eq!(
            chord_of(key('H')),
            Some(afkd_config::KeyChord {
                ctrl: false,
                key: KeyToken::Char('H'),
            })
        );
        assert_eq!(
            chord_of(ctrl('u')),
            Some(afkd_config::KeyChord {
                ctrl: true,
                key: KeyToken::Char('u'),
            })
        );
        // A key with no binding vocabulary (an F-key) has no chord — it is inert everywhere.
        assert_eq!(chord_of(code(KeyCode::F(5))), None);
    }

    #[test]
    fn a_rebound_key_takes_effect_and_the_old_key_goes_dead() {
        // AC: a `keys {}` rebind takes effect — the new key drives the action, and the old
        // key no longer does (it is bound nowhere else in the view). Two surfaces: the
        // overview `service_stop` (default `x`, rebound to `d`) and the log pane's `half_up`
        // (default `ctrl-u`, rebound to `u`).
        let km = keymap_of(
            "keys { overview { service_stop [ \"d\" ] }; output { log { half_up [ \"u\" ] } } }",
        );

        // Overview: the new `d` stops; the old `x` is now inert (unbound in the overview).
        assert_eq!(list_with(&km, key('d')), Control::StopSelected);
        assert_eq!(list_with(&km, key('x')), Control::Continue);
        // The rest of the overview keymap is untouched — `s` still starts, `t` still runs.
        assert_eq!(list_with(&km, key('s')), Control::StartSelected);
        assert_eq!(list_with(&km, key('t')), Control::RunSelected);

        // Log pane: the new `u` half-pages up; the old `ctrl-u` is now inert there (it was
        // rebound away, and no other log action claims it).
        assert_eq!(
            logview_with(&km, key('u')),
            Control::Intent(UiIntent::LogHalfPageUp)
        );
        assert_eq!(logview_with(&km, ctrl('u')), Control::Continue);
        // `ctrl-d` (half_down) is untouched and still half-pages down.
        assert_eq!(
            logview_with(&km, ctrl('d')),
            Control::Intent(UiIntent::LogHalfPageDown)
        );
    }

    #[test]
    fn an_unbound_key_is_inert_in_every_view() {
        // AC: a key bound in no scope for the active view is inert. `\` is bound nowhere in
        // the default table, so it falls through to `Continue` in each keymap-driven surface.
        assert_eq!(list(key('\\')), Control::Continue);
        assert_eq!(logview(key('\\')), Control::Continue);
        assert_eq!(treeview(key('\\')), Control::Continue);
        assert_eq!(infoview(key('\\')), Control::Continue);
        assert_eq!(help(key('\\')), Control::Continue);
        assert_eq!(confirm(key('\\')), Control::Continue);
        // An F-key (no chord vocabulary at all) is likewise inert everywhere.
        assert_eq!(list(code(KeyCode::F(2))), Control::Continue);
        assert_eq!(treeview(code(KeyCode::F(2))), Control::Continue);
    }

    #[test]
    fn a_rebound_global_help_key_toggles_help_and_esc_still_closes() {
        // AC: rebinding `global.help` moves the help toggle to the new key; the old `?` no
        // longer toggles it, and the built-in `Esc` still closes the overlay (its dismissal
        // is not keymap-governed).
        let km = keymap_of("keys { global { help [ \"ctrl-h\" ] } }");
        // From the list, the new `ctrl-h` toggles help; the old `?` is now inert.
        assert_eq!(
            list_with(&km, ctrl('h')),
            Control::Intent(UiIntent::HelpToggle)
        );
        assert_eq!(list_with(&km, key('?')), Control::Continue);
        // Inside the capturing overlay, the new key toggles it back off, `Esc` closes it, and
        // the old `?` is inert.
        assert_eq!(
            help_with(&km, ctrl('h')),
            Control::Intent(UiIntent::HelpToggle)
        );
        assert_eq!(
            help_with(&km, code(KeyCode::Esc)),
            Control::Intent(UiIntent::HelpClose)
        );
        assert_eq!(help_with(&km, key('?')), Control::Continue);
    }

    #[test]
    fn a_rebound_confirm_key_accepts_and_a_global_key_stays_captured() {
        // AC: the confirm modal is keymap-driven too. Rebinding `confirm.accept` to `a` makes
        // `a` accept and the old `y` inert; the modal stays a hard gate — a `global` key
        // (`q`/quit) never leaks through the capturing overlay.
        let km = keymap_of("keys { confirm { accept [ \"a\" ] } }");
        let confirm_with =
            |k| translate_key(&km, true, false, false, false, false, false, false, k);
        assert_eq!(confirm_with(key('a')), Control::ConfirmAccepted);
        assert_eq!(confirm_with(key('y')), Control::Continue);
        // `n`/`Esc` still cancel (the `cancel` action is untouched).
        assert_eq!(confirm_with(key('n')), Control::ConfirmCancelled);
        assert_eq!(confirm_with(code(KeyCode::Esc)), Control::ConfirmCancelled);
        // `q` is captured — the modal does not consult `global`, so quit cannot skip it.
        assert_eq!(confirm_with(key('q')), Control::Continue);
    }

    #[test]
    fn a_rebound_tree_key_drives_the_tree_pane() {
        // AC: the tree pane is keymap-driven. Rebinding `output.tree.toggle` (default
        // `enter space`) to `x` makes `x` toggle the node; the old `Enter` is now inert in the
        // tree. The `output` frame (`Tab` focus) and `global` (`q` quit) still resolve.
        let km = keymap_of("keys { output { tree { toggle [ \"x\" ] } } }");
        assert_eq!(
            treeview_with(&km, key('x')),
            Control::Intent(UiIntent::TreeToggleCollapse)
        );
        assert_eq!(treeview_with(&km, code(KeyCode::Enter)), Control::Continue);
        assert_eq!(
            treeview_with(&km, code(KeyCode::Tab)),
            Control::Intent(UiIntent::RunFocusToggle)
        );
        assert_eq!(treeview_with(&km, key('q')), Control::Quit);
    }

    #[test]
    fn badge_styling_keeps_the_modifier_baseline_with_color_off() {
        // With color OFF the signal survives in the modifier: crashed and busy bold,
        // stopped dims, idle plain. The two resting states can't show two dim shades
        // without color, so the NO_COLOR contract is: idle = normal, stopped = DIM.
        // Unselected throughout — the selected leg is the sweep in the sibling test.
        assert!(badge_style(Badge::Crashed, false, Palette::Plain)
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(badge_style(Badge::Busy, false, Palette::Plain)
            .add_modifier
            .contains(Modifier::BOLD));
        assert!(badge_style(Badge::Stopped, false, Palette::Plain)
            .add_modifier
            .contains(Modifier::DIM));
        assert_eq!(
            badge_style(Badge::Idle, false, Palette::Plain),
            Style::default()
        );
        // No color is layered when off.
        assert_eq!(badge_style(Badge::Busy, false, Palette::Plain).fg, None);
        assert_eq!(badge_style(Badge::Crashed, false, Palette::Plain).fg, None);
        // The transitional states carry their signal in the label word + elapsed, not a
        // modifier — so with color off they are the bare default: no fg, no added modifier.
        for badge in [Badge::Starting, Badge::Stopping] {
            let style = badge_style(badge, false, Palette::Plain);
            assert_eq!(style.fg, None, "{badge:?} adds no palette when off");
            assert_eq!(
                style,
                Style::default(),
                "{badge:?} is the bare baseline when off"
            );
        }
    }

    #[test]
    fn badge_styling_layers_color_additively_when_on() {
        // With color ON the fg is added but the modifier baseline is RETAINED.
        let crashed = badge_style(Badge::Crashed, false, Palette::Ansi);
        assert_eq!(crashed.fg, Some(Color::Red));
        assert!(
            crashed.add_modifier.contains(Modifier::BOLD),
            "crashed keeps bold under palette"
        );
        let stopped = badge_style(Badge::Stopped, false, Palette::Ansi);
        assert_eq!(stopped.fg, Some(Color::DarkGray));
        assert!(
            stopped.add_modifier.contains(Modifier::DIM),
            "stopped keeps dim under palette"
        );
        // The arming/draining states pop yellow (transitional/caution); busy is the lone cyan
        // accent (keeping its bold); the two resting states recede in two shades — idle light
        // gray, stopped dark gray — visibly distinct side by side.
        assert_eq!(
            badge_style(Badge::Starting, false, Palette::Ansi).fg,
            Some(Color::Yellow)
        );
        assert_eq!(
            badge_style(Badge::Stopping, false, Palette::Ansi).fg,
            Some(Color::Yellow)
        );
        let busy = badge_style(Badge::Busy, false, Palette::Ansi);
        assert_eq!(busy.fg, Some(Color::Cyan));
        assert!(
            busy.add_modifier.contains(Modifier::BOLD),
            "busy keeps bold under palette"
        );
        let idle = badge_style(Badge::Idle, false, Palette::Ansi);
        assert_eq!(idle.fg, Some(Color::Gray));
        assert_ne!(
            idle.fg, stopped.fg,
            "the two resting badges must stay distinct side by side"
        );

        // Selection is read by **one** badge: a selected `Stopped` cell lifts to the neutral
        // default (its whole row does, so nothing is left gray on the bar), and every other
        // badge is selection-blind on both `color` legs — selection changes weight, never a
        // hue, so `Crashed`'s red, `Busy`'s cyan and `Queued`/`Checking`'s dim are untouched.
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Busy,
            Badge::Queued,
            Badge::Checking,
            Badge::Stopping,
            Badge::Crashed,
        ] {
            for palette in [Palette::Ansi, Palette::Plain] {
                assert_eq!(
                    badge_style(badge, true, palette),
                    badge_style(badge, false, palette),
                    "{badge:?} ignores selection (palette = {palette:?})"
                );
            }
        }
        for palette in [Palette::Ansi, Palette::Plain] {
            assert_eq!(
                badge_style(Badge::Stopped, true, palette),
                Style::default(),
                "a selected stopped badge adds nothing to its row (palette = {palette:?})"
            );
        }
    }

    #[test]
    fn resting_badges_recede_in_two_shades_side_by_side() {
        // Scans for each badge's glyph (`●` idle, `□` stopped) and reads the style at that cell
        // straight off the buffer.
        use crate::model::{CardModel, DashboardModel};
        let (w, h) = (100u16, 24u16);
        let mut idle = CardModel::seed("alpha-idle", "manual", false);
        idle.badge = Badge::Idle;
        let mut stopped = CardModel::seed("bravo-stopped", "manual", false);
        stopped.badge = Badge::Stopped;
        let m = DashboardModel::seed("afkd.conf", Instant::now(), vec![idle, stopped]);

        // The `(x, y)` of the badge glyph `sym` on the row carrying service `name` — scoped to
        // the service's own row so it never latches the header's running-state `●`.
        let badge_at =
            |t: &Terminal<ratatui::backend::TestBackend>, name: &str, sym: &str| -> (u16, u16) {
                let buf = t.backend().buffer();
                let y = (0..h - 1)
                    .find(|&y| row_text(buf, y, w).contains(name))
                    .unwrap_or_else(|| panic!("service {name:?} not rendered"));
                let x = (0..w)
                    .find(|&x| glyph(buf, x, y) == sym)
                    .unwrap_or_else(|| panic!("badge glyph {sym:?} not on the {name:?} row"));
                (x, y)
            };

        // Under color the two resting states recede in two distinct named shades.
        let on = render_list_buf(&m, w, h, Palette::Ansi);
        let (ix, iy) = badge_at(&on, "alpha-idle", "●");
        let (sx, sy) = badge_at(&on, "bravo-stopped", "□");
        assert_eq!(
            cell_fg(on.backend().buffer(), ix, iy),
            Some(Color::Gray),
            "idle badge renders light gray under palette"
        );
        assert_eq!(
            cell_fg(on.backend().buffer(), sx, sy),
            Some(Color::DarkGray),
            "stopped badge renders dark gray under palette"
        );
        assert_ne!(
            cell_fg(on.backend().buffer(), ix, iy),
            cell_fg(on.backend().buffer(), sx, sy),
            "the idle and stopped badges stay visibly distinct side by side"
        );

        // Under NO_COLOR the fg drops and the split is normal (idle) vs DIM (stopped).
        let off = render_list_buf(&m, w, h, Palette::Plain);
        let (ix, iy) = badge_at(&off, "alpha-idle", "●");
        let (sx, sy) = badge_at(&off, "bravo-stopped", "□");
        let cell_modifier = |t: &Terminal<ratatui::backend::TestBackend>, x, y| -> Modifier {
            t.backend().buffer().cell((x, y)).unwrap().modifier
        };
        assert!(
            !cell_modifier(&off, ix, iy).contains(Modifier::DIM),
            "idle badge is normal (undimmed) under NO_COLOR"
        );
        assert!(
            cell_modifier(&off, sx, sy).contains(Modifier::DIM),
            "stopped badge keeps DIM under NO_COLOR"
        );
    }

    #[test]
    fn the_pre_run_tier_earns_its_own_hue_at_24_bit_and_keeps_the_accent_at_sixteen() {
        // The AC, observed through the real list render rather than through `badge_style`: a
        // `▶ Busy` row and the two pre-run rows beside it, over the names that move a badge's
        // column — wide CJK, a long one, and a **decomposed** one whose `o` + U+0308 is one
        // grapheme in two chars. At 24-bit the pre-run cells must differ from `Busy` in
        // **foreground colour**, not merely in a modifier a terminal is free to drop; at
        // sixteen colours and under `NO_COLOR` the render is exactly what it painted before
        // this role existed.
        use crate::model::{CardModel, DashboardModel};
        let (w, h) = (110u16, 24u16);
        let card = |name: &str, badge: Badge| {
            let mut c = CardModel::seed(name, "kanban", false);
            c.badge = badge;
            c
        };
        let m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("監視サービス", Badge::Busy),
                card("groom_backlog_and_reconcile_kanban", Badge::Queued),
                card("cafe\u{301}_wo\u{308}rker", Badge::Checking),
            ],
        );

        // The badge cell on the row carrying `name` — scoped to that service's own row so it
        // can never latch the header's running-state `●`. The needle is a **single** grapheme
        // of the wide-CJK name, because a wide glyph's second column reads back as a space, so
        // the whole name never appears contiguously in a row's symbols.
        let badge_at =
            |t: &Terminal<ratatui::backend::TestBackend>, name: &str, sym: &str| -> (u16, u16) {
                let buf = t.backend().buffer();
                let y = (0..h - 1)
                    .find(|&y| row_text(buf, y, w).contains(name))
                    .unwrap_or_else(|| panic!("service {name:?} not rendered"));
                let x = (0..w)
                    .find(|&x| glyph(buf, x, y) == sym)
                    .unwrap_or_else(|| panic!("badge glyph {sym:?} not on the {name:?} row"));
                (x, y)
            };
        let cell = |t: &Terminal<ratatui::backend::TestBackend>,
                    name: &str,
                    sym: &str|
         -> (Option<Color>, Modifier) {
            let (x, y) = badge_at(t, name, sym);
            let c = t.backend().buffer().cell((x, y)).unwrap();
            (Some(c.fg), c.modifier)
        };
        let rows = |t: &Terminal<ratatui::backend::TestBackend>| {
            (
                cell(t, "監", "▶"),
                cell(t, "groom_backlog_and_reconcile_kanban", "▷"),
                cell(t, "wo\u{308}rker", "◎"),
            )
        };

        // --- 24-bit: three cells, two hues ------------------------------------------------
        let rgb = render_list_buf(&m, w, h, Palette::Rgb);
        let (busy, queued, checking) = rows(&rgb);
        assert_eq!(
            busy.0,
            Some(Color::Rgb(0x2e, 0xb8, 0xf8)),
            "busy keeps afkd's accent"
        );
        assert_eq!(
            queued.0,
            Some(Color::Rgb(0x29, 0x8a, 0xb9)),
            "queued takes the accent's darker pre-run step"
        );
        assert_eq!(checking.0, queued.0, "checking is the same pre-run tier");
        assert_ne!(
            busy.0, queued.0,
            "the pre-run tier carries a different foreground colour from busy, not merely a \
             different modifier"
        );
        // …and the weight cue is still there, so the hue was added rather than traded for it.
        assert!(busy.1.contains(Modifier::BOLD), "busy keeps its bold");
        for (what, c) in [("queued", queued), ("checking", checking)] {
            assert!(
                c.1.contains(Modifier::DIM),
                "{what} keeps its dim at 24-bit"
            );
        }

        // --- sixteen colours: unmoved, one cyan told apart by the dim ----------------------
        let ansi = render_list_buf(&m, w, h, Palette::Ansi);
        let (busy, queued, checking) = rows(&ansi);
        assert_eq!(busy.0, Some(Color::Cyan));
        assert!(busy.1.contains(Modifier::BOLD));
        for (what, c) in [("queued", queued), ("checking", checking)] {
            assert_eq!(c.0, Some(Color::Cyan), "{what} keeps busy's cyan at ansi");
            assert!(c.1.contains(Modifier::DIM), "{what} keeps its dim at ansi");
        }

        // --- NO_COLOR: no hue at all, the weight split alone -------------------------------
        let plain = render_list_buf(&m, w, h, Palette::Plain);
        let (busy, queued, checking) = rows(&plain);
        assert_eq!(
            busy.0,
            Some(Color::Reset),
            "no hue is layered under NO_COLOR"
        );
        assert!(busy.1.contains(Modifier::BOLD));
        for (what, c) in [("queued", queued), ("checking", checking)] {
            assert_eq!(
                c.0,
                Some(Color::Reset),
                "{what} paints no hue under NO_COLOR"
            );
            assert!(
                c.1.contains(Modifier::DIM),
                "{what} keeps its dim under NO_COLOR"
            );
        }
    }

    #[test]
    fn header_accent_is_plain_off_and_run_state_colored_on() {
        assert_eq!(
            header_accent_style(RunState::Running, Palette::Plain),
            Style::default()
        );
        assert_eq!(
            header_accent_style(RunState::Running, Palette::Ansi).fg,
            Some(Color::Green)
        );
        // The drain accent is DERIVED from the `Stopping` badge on both the colour and the
        // `NO_COLOR` path, so a badge re-hue moves the header with it (no literal here to
        // agree with a literal there).
        let draining = RunState::Quitting {
            since: Instant::now(),
        };
        for palette in [Palette::Ansi, Palette::Plain] {
            assert_eq!(
                header_accent_style(draining, palette),
                badge_style(Badge::Stopping, false, palette),
                "the quitting accent is the Stopping badge's style (palette = {palette:?})"
            );
        }
        assert_eq!(
            header_accent_style(draining, Palette::Plain),
            Style::default(),
            "…which is plain under NO_COLOR, like the running arm"
        );
        // The rest span is where the extent decision lives: quitting paints the whole
        // segment, running deliberately stops at the dot.
        assert_eq!(
            header_rest_style(draining, Palette::Ansi),
            header_accent_style(draining, Palette::Ansi)
        );
        assert_eq!(
            header_rest_style(RunState::Running, Palette::Ansi),
            Style::default()
        );
        assert_eq!(
            header_rest_style(RunState::Running, Palette::Plain),
            Style::default()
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
    /// [`a_fresh_drains_header_is_drawn_exactly_as_measured`] off this same fixture.
    fn quitting_board() -> (crate::model::DashboardModel, Instant) {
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
        let now = m.started + Duration::from_secs(3 * 3600 + 10 * 60);
        (m, now)
    }

    /// The header's drain segment as drawn: the `[start, end)` column range covering the dot
    /// **and** the left rest, taken from [`plan_header`] over the very view being rendered —
    /// never a re-typed string, so the assertion measures what the shell measured.
    fn drain_segment_cols(view: &crate::layout::ListView, w: u16) -> (u16, u16) {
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
    fn quitting_header_tints_the_whole_drain_segment() {
        // The one segment that says "this daemon is tearing down" reads as a single
        // coloured run — glyph, `Quitting`, the uptime, the inter-word spaces and the
        // `(1 busy)` suffix all carry the `Stopping` badge's hue, not a lonely tinted dot.
        let (w, h) = (120u16, 12u16);
        let (m, now) = quitting_board();
        let view = crate::layout::list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = list.backend().buffer();

        let row0 = row_text(buf, 0, w);
        assert!(
            row0.contains("■ Quitting 3h 10m (1 busy)"),
            "the header announces the drain: {row0:?}"
        );
        // The hue is the badge's, read off `badge_style` (with a pin on what that resolves
        // to today) — no second literal to drift.
        let hue = badge_style(Badge::Stopping, false, Palette::Ansi).fg;
        assert_eq!(hue, Some(Color::Yellow), "the drain hue today");

        let (start, end) = drain_segment_cols(&view, w);
        for x in start..end {
            assert_eq!(
                cell_fg(buf, x, 0),
                hue,
                "column {x} of the drain segment ({:?}) is untinted in {row0:?}",
                glyph(buf, x, 0),
            );
        }
        // The hue neither leaks left into the identity prefix nor swallows the pad and the
        // right telemetry cluster.
        assert_eq!(
            cell_fg(buf, start - 1, 0),
            Some(Color::Reset),
            "the `afkd <ver> · ` prefix stays plain"
        );
        let right_col = (0..w)
            .rev()
            .find(|&x| !glyph(buf, x, 0).trim().is_empty())
            .expect("the right telemetry cluster is drawn");
        assert!(right_col >= end, "the right cluster sits past the segment");
        assert_eq!(
            cell_fg(buf, right_col, 0),
            Some(Color::Reset),
            "the telemetry cluster stays plain"
        );
    }

    #[test]
    fn the_header_drain_look_is_the_stopping_badges() {
        // One fixture, one render — the header's drain glyph and the `Stopping` badge's
        // are the *same* cell content in the *same* hue, so re-glyphing or re-hueing the
        // badge (the single source) alone fails here rather than drifting silently.
        let (w, h) = (120u16, 12u16);
        let (m, now) = quitting_board();
        let view = crate::layout::list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = list.backend().buffer();

        let (dot_col, _) = drain_segment_cols(&view, w);
        // The badge cell of the one `Stopping` service, found by scanning the body rows for
        // the `■ Stopping` label rather than pinning a row/column.
        let (badge_x, badge_y) = (2..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .find(|&(x, y)| glyph(buf, x, y) == "■" && row_text(buf, y, w).contains("■ Stopping"))
            .expect("a drained service wears the Stopping badge");

        assert_eq!(
            glyph(buf, dot_col, 0),
            glyph(buf, badge_x, badge_y),
            "the header's drain glyph is the Stopping badge's"
        );
        assert_eq!(
            cell_fg(buf, dot_col, 0),
            cell_fg(buf, badge_x, badge_y),
            "…in the Stopping badge's hue"
        );
    }

    #[test]
    fn running_header_tints_only_the_dot() {
        // The calm default stays calm — a healthy header is a green dot with plain text.
        // The whole-segment tint is bounded to the tearing-down state on purpose.
        let (w, h) = (120u16, 12u16);
        let (mut m, now) = quitting_board();
        m.run_state = RunState::Running; // the same rich board, before `q`
        let view = crate::layout::list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = list.backend().buffer();

        let (start, end) = drain_segment_cols(&view, w);
        assert_eq!(glyph(buf, start, 0), "●");
        assert_eq!(
            cell_fg(buf, start, 0),
            Some(Color::Green),
            "the running dot keeps its accent"
        );
        for x in start + 1..end {
            assert_eq!(
                cell_fg(buf, x, 0),
                Some(Color::Reset),
                "the running header's text stays plain at column {x} ({:?})",
                glyph(buf, x, 0),
            );
        }
    }

    #[test]
    fn no_color_quitting_header_keeps_the_glyph_and_the_widths() {
        // A glyph is not a colour — under `NO_COLOR` the segment still reads `■ Quitting`,
        // carries no hue at all, and the row the shell draws is exactly the row `plan_header`
        // measured (the drawn-vs-measured tie, now over the `■`).
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let (w, h) = (120u16, 12u16);
        let (m, now) = quitting_board();
        let view = crate::layout::list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let buf = list.backend().buffer();

        let row0 = row_text(buf, 0, w);
        assert!(
            row0.contains("■ Quitting 3h 10m (1 busy)"),
            "the glyph survives NO_COLOR: {row0:?}"
        );
        let (start, end) = drain_segment_cols(&view, w);
        for x in start..end {
            assert_eq!(
                cell_fg(buf, x, 0),
                Some(Color::Reset),
                "no hue under NO_COLOR at column {x}"
            );
        }
        // Drawn == measured: the plan's spans reassemble the row byte-for-byte and total the
        // pane width.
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
            "the measured spans fill the pane exactly"
        );
    }

    #[test]
    fn a_fresh_drains_header_is_drawn_exactly_as_measured() {
        // The drain elapsed now starts at `0s`, the **shortest** segment this header can
        // produce — so the pad is at its widest. Rendered at the drain's own stamp, the row
        // reads `■ Quitting 0s (1 busy)` and still reassembles byte-for-byte from the spans
        // `plan_header` measured, filling the pane exactly (the same drawn-vs-measured tie
        // `no_color_quitting_header_keeps_the_glyph_and_the_widths` makes at the long end).
        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
        let (w, h) = (120u16, 12u16);
        let (m, _wedged) = quitting_board();
        let now = m.started; // the drain's own stamp: age zero
        let view = crate::layout::list_view(&m, now, stock());
        let list = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let row0 = row_text(list.backend().buffer(), 0, w);
        assert!(
            row0.contains("■ Quitting 0s (1 busy)"),
            "a drain that just began reads `0s`: {row0:?}"
        );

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
            "the measured spans fill the pane exactly at the short end too"
        );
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
                        "help row carries no bracket: {:?}",
                        line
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

    #[test]
    fn hint_line_never_whitens_the_affordance() {
        // A contextual legend footer with an active filter carries dynamic text — the
        // ` · /needle (esc)` affordance, a glued `Bare`. Only the keys (`x`, `q`) whiten; the
        // needle never does — no brackets either. The fixture is filtered on a non-ASCII
        // needle over the production wide-glyph, non-ASCII name, so the styling is read over
        // the shapes that actually ship.
        use crate::event::ServiceEvent;
        use crate::layout::list_view;
        use crate::model::{CardModel, DashboardModel, UiIntent};
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox::stäubchen-north",
                "every 5m",
                false,
            )],
        );
        // Make the one service busy (so `x stop` is live) and confirm a filter matching it.
        m.apply(
            ServiceEvent::RunStarted {
                service: "lunchbox::stäubchen-north".into(),
            },
            m.started,
        );
        m.apply_intent(UiIntent::FilterBegin);
        for c in "stäubchen".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        let v = list_view(&m, m.started, stock());
        assert!(
            crate::legend::render_text(&v.footer).contains("(esc)"),
            "the affordance is present: {:?}",
            v.footer
        );

        // `hint_line` paints a *row*, never the raw footer: the row builders own the category
        // seams, so read the flat row the shell would hand it at a fitting width.
        let row = legend::wrap_hints(&v.footer, 200).remove(0);
        let dim = Style::default().add_modifier(Modifier::DIM);
        let line = hint_line(&row, dim, Palette::Ansi);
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
        // …but no dynamic text does: the needle riding the affordance never whitens.
        for w in &white {
            assert!(
                !w.contains("stäubchen"),
                "dynamic text is never whitened: {w:?}"
            );
        }
        // The footer has exactly **two** style axes and no hue: whitening a live key cell,
        // and receding an unavailable one. So every fg is `White`, `DarkGray` or nothing at
        // all (the dim base) — and each of the two is pinned to the cell kind that owns it,
        // walking the row's hints alongside the spans it produced. Read off the rendered line
        // rather than asserted about the source. A `Busy` card carries `s start` and
        // `t run now` dim, so both axes are live in this one fixture.
        for span in &line.spans {
            assert!(
                matches!(
                    span.style.fg,
                    None | Some(Color::White) | Some(Color::DarkGray)
                ),
                "no footer span is hued, got {:?} on {:?}",
                span.style.fg,
                span.content
            );
        }
        // The hints in painted order, each with the fgs of the two spans it emitted (a key
        // cell is always `keys` + ` label`; a `Bare` is one span, glued, no separator).
        let mut spans = line.spans.iter();
        let mut recessed = 0usize;
        for (i, h) in row.iter().enumerate() {
            if i > 0 && legend::gap(&row[i - 1], h) == 2 {
                spans.next().expect("the separator span");
            }
            match h {
                Hint::Key { keys, live, .. } => {
                    let key = spans.next().expect("the key span");
                    let label = spans.next().expect("the label span");
                    if *live {
                        assert_eq!(
                            (key.style.fg, label.style.fg),
                            (Some(Color::White), None),
                            "a live cell whitens its key over a base label: {keys:?}"
                        );
                    } else {
                        recessed += 1;
                        // **Both** spans, so a half-receded cell fails here.
                        assert_eq!(
                            (key.style.fg, label.style.fg),
                            (Some(Color::DarkGray), Some(Color::DarkGray)),
                            "an unavailable cell recedes in both spans: {keys:?}"
                        );
                        assert!(
                            key.style.add_modifier.contains(Modifier::DIM)
                                && label.style.add_modifier.contains(Modifier::DIM),
                            "…over the DIM base: {keys:?}"
                        );
                    }
                }
                Hint::Note { .. } => {
                    for _ in 0..2 {
                        let span = spans.next().expect("the note's spans");
                        assert_eq!(span.style.fg, None, "a note carries neither axis");
                    }
                }
                Hint::Bare(text) => {
                    let span = spans.next().expect("the bare span");
                    assert_eq!(span.style.fg, None, "prose carries neither axis: {text:?}");
                }
                Hint::Break => {}
            }
        }
        assert_eq!(spans.next(), None, "every span is accounted for");
        assert_eq!(
            recessed, 4,
            "the Busy fixture recedes `s start`, `t run now` and the two lane-less queue \
             cells, so the dim axis is exercised"
        );
        // No bracket glyph renders anywhere, and the spans reproduce the bracket-free footer.
        let joined: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(!joined.contains('['), "no bracket renders: {joined:?}");
        assert_eq!(joined, crate::legend::render_text(&v.footer));

        // Under `NO_COLOR` the whole line reads unhued — the key degrades to the BOLD
        // baseline (covered by `hint_line_whitens_the_key_structurally_no_brackets`), and
        // nothing else asks for a colour on either path. This leg is unchanged by the third
        // weight, which is the point: the recede degrades to "the key is not bold" rather
        // than leaking `DarkGray` onto the unhued path.
        let plain = hint_line(&row, dim, Palette::Plain);
        for span in &plain.spans {
            assert_eq!(
                span.style.fg, None,
                "no hue under NO_COLOR on {:?}",
                span.content
            );
        }
        assert_eq!(
            plain
                .spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>(),
            joined,
            "NO_COLOR drops the styling, never a character"
        );
    }

    #[test]
    fn bare_footer_is_never_whitened() {
        // A non-key footer (a flash or filter prompt) is a single `Bare` — one
        // base span, no white, and a literal `[x]` in the dynamic text is left verbatim (a
        // `Bare` is never scanned for keys).
        let dim = Style::default().add_modifier(Modifier::DIM);
        let line = hint_line(&[Hint::bare("reloaded [x] configs")], dim, Palette::Ansi);
        assert_eq!(line.spans.len(), 1, "a message is one span, unscanned");
        assert_eq!(line.spans[0].style.fg, None, "no white in a message footer");
        assert_eq!(line.spans[0].content.as_ref(), "reloaded [x] configs");
    }

    #[test]
    fn hint_line_whitens_the_key_structurally_no_brackets() {
        // The key is visually distinct with no `[…]` — bright white under color, and
        // BOLD-degraded (never a bracket) under NO_COLOR, while the label keeps the base tone.
        let dim = Style::default().add_modifier(Modifier::DIM);
        let hints = vec![Hint::key("q", "quit")];

        // Color on: the `q` span is bright White (DIM dropped); the ` quit` label is base.
        let line = hint_line(&hints, dim, Palette::Ansi);
        let joined: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(joined, "q quit", "no bracket is emitted");
        let key = &line.spans[0];
        assert_eq!(key.content.as_ref(), "q");
        assert_eq!(
            key.style.fg,
            Some(Color::White),
            "the key whitens under palette"
        );
        let label = &line.spans[1];
        assert_eq!(label.content.as_ref(), " quit");
        assert!(
            label.style.add_modifier.contains(Modifier::DIM) && label.style.fg.is_none(),
            "the label keeps the base DIM tone"
        );

        // Color off: the key degrades to BOLD (the sole distinction now the brackets are
        // gone), the label stays base (no BOLD), and still no bracket renders.
        let mono = hint_line(&hints, dim, Palette::Plain);
        let joined: String = mono.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(joined, "q quit", "no bracket under NO_COLOR either");
        assert!(
            mono.spans[0].style.add_modifier.contains(Modifier::BOLD),
            "the key bolds under NO_COLOR"
        );
        assert!(
            !mono.spans[1].style.add_modifier.contains(Modifier::BOLD),
            "the label does not bold"
        );
    }

    #[test]
    fn a_dim_hint_recedes_in_both_spans() {
        // The third weight, over one row holding a live cell beside an unavailable one — the
        // shape a `Stopped` card's footer really paints, where `x stop` cannot be pressed but
        // still holds its slot. Under colour the dim cell's key **and** its label carry
        // `DarkGray` over the `DIM` base — the same muted vocabulary `recede_style` uses —
        // while the live cell keeps `White` over an unhued label.
        let dim = Style::default().add_modifier(Modifier::DIM);
        let row = vec![Hint::key("s", "start"), Hint::dim_key("x", "stop")];
        let line = hint_line(&row, dim, Palette::Ansi);
        let styled: Vec<(String, Option<Color>, bool)> = line
            .spans
            .iter()
            .map(|s| {
                (
                    s.content.to_string(),
                    s.style.fg,
                    s.style.add_modifier.contains(Modifier::DIM),
                )
            })
            .collect();
        assert_eq!(
            styled,
            [
                ("s".to_string(), Some(Color::White), false),
                (" start".to_string(), None, true),
                ("  ".to_string(), None, true),
                ("x".to_string(), Some(Color::DarkGray), true),
                (" stop".to_string(), Some(Color::DarkGray), true),
            ]
        );
        // Under `NO_COLOR` the distinction degrades to "the key is not bold": the live key
        // bolds, the dim one does not, and **no** span carries `DarkGray` — the recede rides
        // the grayscale/weight ladder, so it never invents a hue on the unhued path.
        let mono = hint_line(&row, dim, Palette::Plain);
        let bolded: Vec<(String, bool)> = mono
            .spans
            .iter()
            .map(|s| {
                (
                    s.content.to_string(),
                    s.style.add_modifier.contains(Modifier::BOLD),
                )
            })
            .collect();
        assert_eq!(
            bolded,
            [
                ("s".to_string(), true),
                (" start".to_string(), false),
                ("  ".to_string(), false),
                ("x".to_string(), false),
                (" stop".to_string(), false),
            ]
        );
        for span in &mono.spans {
            assert_eq!(
                span.style.fg, None,
                "no hue under NO_COLOR on {:?}",
                span.content
            );
        }
        // The text is the same either way — the weight is the whole difference.
        assert_eq!(
            mono.spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>(),
            crate::legend::render_text(&row)
        );
    }

    /// The one-service model with its service armed to `Idle`, so the contextual footer
    /// advertises the full legend (the idle service's `t run now`/`r restart` plus every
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
    fn contextual_footer() -> Vec<Hint> {
        use crate::layout::list_view;
        let m = idle_service_model();
        list_view(&m, m.started, stock()).footer
    }

    #[test]
    fn footer_wraps_on_hint_boundaries_never_mid_key() {
        let footer = contextual_footer();
        let rows = legend::wrap_hints(&footer, 40);
        let texts: Vec<String> = rows.iter().map(|r| crate::legend::render_text(r)).collect();
        assert!(rows.len() > 1, "a 40-col legend wraps: {texts:?}");

        // Every hint lands intact on exactly one row — no row breaks inside a hint.
        for hint in [
            "Ctrl+R reload",
            "o output",
            "i info",
            "/ find",
            "? help",
            "q quit",
            "t run now",
            "r restart",
            "Enter peek",
        ] {
            let count = texts.iter().filter(|l| l.contains(hint)).count();
            assert_eq!(count, 1, "hint {hint:?} sits intact on one row: {texts:?}");
        }
        // No bracket survives, and no row overflows the width (every atom fits 40 cols here).
        for l in &texts {
            assert!(!l.contains('['), "no bracket survives: {l:?}");
            assert!(
                UnicodeWidthStr::width(l.as_str()) <= 40,
                "no wrapped row overflows the width: {l:?}",
            );
        }
    }

    #[test]
    fn wrap_hints_is_identity_when_it_fits() {
        // Regression guard: when the legend already fits, the wrap is a no-op — one row equal
        // to the original hints, so every existing footer assertion is untouched.
        let footer = contextual_footer();
        // Modulo the zero-width category seams, which the flat projection strips first — the
        // flat fallback of a categorised footer is byte-for-byte an uncategorised one's.
        let flat: Vec<Hint> = footer
            .iter()
            .filter(|h| !matches!(h, Hint::Break))
            .cloned()
            .collect();
        assert_eq!(
            legend::wrap_hints(&footer, 200),
            vec![flat],
            "a fitting legend is returned unchanged as one row",
        );
        // A lone-`Bare` footer (a flash) survives the fits-case verbatim.
        let flash = vec![Hint::bare("Config reloaded - no changes")];
        assert_eq!(legend::wrap_hints(&flash, 200), vec![flash.clone()]);
    }

    #[test]
    fn bare_footer_stays_one_row() {
        // A filter prompt / flash is a single glued `Bare`, so it never wraps mid-word — an
        // over-wide one stays a single (clipped) row, exactly as today.
        let prompt = vec![Hint::bare("/ filter: a_long_needle_being_typed_right_now_")];
        assert_eq!(
            legend::wrap_hints(&prompt, 20),
            vec![prompt.clone()],
            "a needle prompt never breaks mid-word",
        );
    }

    /// The **uncategorised** info-view footer (`i/Esc back`, `? help`, `q quit`) — the one
    /// shape that still reaches [`legend::wrap_hints`] and its truncation.
    fn info_footer() -> Vec<Hint> {
        let mut m = idle_service_model();
        m.apply_intent(crate::model::UiIntent::InfoToggle);
        crate::infoview::info_view(&m, m.started, stock())
            .expect("the info view opens")
            .footer
    }

    #[test]
    fn footer_rows_caps_at_the_body_floor() {
        // The pathological guard: on a short terminal the footer is capped so at least
        // `FOOTER_BODY_FLOOR` rows are left for the body. A categorised footer this narrow is
        // under the ceiling, so it hides its hotkeys — one row at 20×8, comfortably inside the
        // cap of `8 - TITLE_ROWS - 3 = 3`.
        let footer = contextual_footer();
        assert_eq!(
            footer_rows(&footer, 20, 8)
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            ["? help"],
            "the hide shape fits under the cap",
        );
        // The cap never falls below one row, even on a 1-cell-tall terminal — and on a list
        // selection, which carries no header, the row it keeps is `? help` (`shed_hidden`'s
        // ranking).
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

    #[test]
    fn the_ceiling_hides_the_hotkeys_below_the_grids_width() {
        // Three rows of hotkeys is the ceiling: at 40 columns — under the service arm's
        // 66-col narrowest *shed* rung, which is itself under the 77-col full one — the footer
        // is `? help` and nothing else, no five-row reflow and no truncated flat wrap. The
        // body gets back exactly the rows the wrap used to eat.
        let (w, h) = (40u16, 24u16);
        let footer = contextual_footer();
        assert_eq!(
            legend::grid_rows(&legend::shed_dim(&footer), w as usize),
            None,
            "40 is below the shed rung too, so the hide is what is under test",
        );
        let rows = footer_rows(&footer, w, h);
        assert_eq!(
            rows.iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            ["? help"],
        );
        assert_eq!(
            legend::wrap_hints(&footer, w as usize).len() - rows.len(),
            4,
            "the body gains the four rows the flat wrap used to take",
        );
        let terminal = render_list_buf(&idle_service_model(), w, h, Palette::Plain);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        for gone in ["run now", "quit", "reload"] {
            assert!(
                !whole.contains(gone),
                "the hidden hotkey {gone:?} is not painted: {whole:?}",
            );
        }
        assert!(
            whole.contains("? help"),
            "the way into the hotkeys survives: {whole:?}",
        );
    }

    /// The armed one-service model under a wide-glyph, namespace-qualified, non-ASCII name —
    /// the shape the row's display-column math has to survive.
    fn idle_unicode_model() -> crate::model::DashboardModel {
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox::stäubchen-north",
                "Every 5m",
                false,
            )],
        );
        m.select_initial();
        m.apply(
            ServiceEvent::Armed {
                service: "lunchbox::stäubchen-north".into(),
            },
            m.started,
        );
        m
    }

    /// The rows of a rendered footer that carry a hotkey — the ladder's rung, read past the
    /// header and note rows.
    fn hotkey_rows(rows: &[Vec<Hint>]) -> usize {
        rows.iter()
            .filter(|row| row.iter().any(|h| matches!(h, Hint::Key { .. })))
            .count()
    }

    #[test]
    fn footer_rows_walks_the_ladder_then_hides() {
        // Column by column from 240 down to 20 on the service arm: every width is a rung of
        // the grid ladder, the **shed** grid, or the hide shape — never a flat wrap, never a
        // fourth hotkey row — and the rung count only ever *falls* as the terminal narrows.
        // The ladder's **order** is pinned, not just its membership: the full grid wherever it
        // fits, else the shed grid wherever *that* fits, else the hide. Above the arm's 66-col
        // narrowest (shed) rung every hint the flat wrap paints is still on screen; below it
        // exactly one key is, and it is `? help`.
        let footer = contextual_footer();
        let shed = legend::shed_dim(&footer);
        let h = 24u16;
        let mut rung = 0usize;
        for w in (20u16..=240).rev() {
            let rows = footer_rows(&footer, w, h);
            let grid = legend::grid_rows(&footer, w as usize);
            let shed_grid = legend::grid_rows(&shed, w as usize);
            let want = grid
                .clone()
                .or_else(|| shed_grid.clone())
                .or_else(|| legend::hidden_rows(&footer))
                .expect("the list arm is categorised, so it always has a shape");
            assert_eq!(rows, want, "at {w} the footer takes the ladder's next rung");
            let painted = hotkey_rows(&rows);
            assert!(painted <= 3, "the ceiling holds at {w}: {rows:?}");
            if grid.is_some() || shed_grid.is_some() {
                assert!(
                    painted >= rung,
                    "the rung never grows as the terminal widens: {painted} at {w}",
                );
                rung = painted;
            }
            let text = rows
                .iter()
                .map(|r| crate::legend::render_text(r))
                .collect::<Vec<_>>()
                .join("\n");
            let keys = [
                "x stop",
                "t run now",
                "r restart",
                "o output",
                "i info",
                "Enter peek",
                "g/G first/last",
                "v grouped",
                "b busy ○",
                "/ find",
                "Ctrl+R reload",
                "? help",
                "q quit",
            ];
            // 66 is the **shed** rung's edge — the full grid's is 77 — and the key list
            // below is exactly what a shed `Idle` footer keeps: `s start` is the only cell
            // this fixture sheds, so every one of these survives all the way down to 66.
            if w >= 66 {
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
        // The card's promise, observed differentially on a real backend: at 80×24 walk one
        // service through `Stopped → Starting → Idle → Busy` and the footer's three rows are
        // **byte-identical** every frame — only the styles move. Today each of those four
        // badges painted a different shape, and `Starting` dropped the actions column
        // outright, sliding the remaining three 13 columns left. The fixture is the
        // wide-glyph, namespace-qualified, non-ASCII name, so the row above the footer is a
        // realistic width too.
        let (w, h) = (80u16, 24u16);
        let mut m = idle_unicode_model();
        let mut frames: Vec<(Badge, Vec<String>, Vec<Option<Color>>)> = Vec::new();
        for badge in [Badge::Stopped, Badge::Starting, Badge::Idle, Badge::Busy] {
            m.cards[0].badge = badge;
            let terminal = render_list_buf(&m, w, h, Palette::Ansi);
            let buf = terminal.backend().buffer();
            let text: Vec<String> = (h - 3..h).map(|y| row_text(buf, y, w)).collect();
            // The `s start` cell's seven painted columns — the axis that *should* move.
            let (sx, sy) = find_painted(buf, w, h, "s start").expect("`s start` is painted");
            let styles: Vec<Option<Color>> = (0..7).map(|dx| cell_fg(buf, sx + dx, sy)).collect();
            frames.push((badge, text, styles));
        }
        let (_, first_text, _) = &frames[0];
        for (badge, text, _) in &frames {
            assert_eq!(
                text, first_text,
                "{badge:?} repaints the same footer strings"
            );
        }
        // …and the weight is what tracks the state: `s start` is live on the `Stopped` frame
        // and receded on the other three, key **and** label.
        for (badge, _, styles) in &frames {
            let want: Vec<Option<Color>> = if matches!(badge, Badge::Stopped) {
                // `s` whitens; the ` start` label keeps the terminal default over the DIM base.
                let mut want = vec![Some(Color::Reset); 7];
                want[0] = Some(Color::White);
                want
            } else {
                vec![Some(Color::DarkGray); 7]
            };
            assert_eq!(*styles, want, "{badge:?} weights `s start`");
        }
        assert_ne!(
            frames[0].2, frames[1].2,
            "the styles are what differ between Stopped and Starting"
        );
    }

    #[test]
    fn the_dim_cells_shed_before_the_hotkeys_hide() {
        // Between the shed rung and the full one — 58..=68 columns on the service arm —
        // the footer is the grid of the *shed* footer, which on this arm is byte-for-byte the
        // cell set the old build-time gate produced. So a narrow terminal keeps exactly
        // today's footer (jitter and all) rather than losing every hotkey to the ceiling, and
        // the stable footer is what a terminal wide enough for it gets.
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            let mut m = idle_unicode_model();
            m.cards[0].badge = badge;
            let footer = crate::layout::list_view(&m, m.started, stock()).footer;
            let shed = legend::shed_dim(&footer);
            for w in 66u16..=76 {
                assert_eq!(
                    legend::grid_rows(&footer, w as usize),
                    None,
                    "{badge:?}: the full grid does not fit {w}"
                );
                // Today's rendering, reproduced by construction rather than by freezing
                // 9 × 11 golden strings: the shed cell set *is* the old build-time gate's, so
                // today's ladder is the shed grid where it fits and the hide below it — and a
                // `Stopping` card's `x force-stop` column still costs it more than the rest
                // (69 shed against 66), so the bottom of this window is its hide shape.
                let today = legend::grid_rows(&shed, w as usize)
                    .or_else(|| legend::hidden_rows(&footer))
                    .expect("the list arm always has a shape");
                assert_eq!(
                    footer_rows(&footer, w, 24),
                    today,
                    "{badge:?}: today's footer is what paints at {w}"
                );
            }
            // A wedged card is the one arm whose shed footer still holds a cell the old gate
            // also held (`x force-stop`); everywhere else the shed set is the live set.
            assert!(
                shed.iter()
                    .all(|h| !matches!(h, Hint::Key { live, .. } if !live)),
                "{badge:?}: nothing dim survives the shed: {shed:?}"
            );
        }
        // The `Idle` and `Starting` anchors, spelled out at 70 — a width inside the window
        // above, where both badges' shed grids still take their three-row rung.
        let mut m = idle_unicode_model();
        let idle = legend::shed_dim(&crate::layout::list_view(&m, m.started, stock()).footer);
        assert_eq!(
            legend::grid_rows(&idle, 70)
                .expect("the shed idle grid fits 70")
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            [
                "x stop       o output      g/G first/last  / find    Ctrl+R reload",
                "t run now    i info        v grouped                 ? help",
                "r restart    Enter peek    b busy ○                  q quit",
            ]
        );
        m.cards[0].badge = Badge::Starting;
        let starting = legend::shed_dim(&crate::layout::list_view(&m, m.started, stock()).footer);
        assert_eq!(
            legend::grid_rows(&starting, 70)
                .expect("the shed starting grid fits 70")
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            [
                // A service still running its `init` sheds `s start`/`t run now` and keeps
                // `x stop`/`r restart` — the same 13-column actions rail the `Idle` golden
                // above opens with, `r restart` being the widest cell either way.
                "x stop       o output      g/G first/last  / find    Ctrl+R reload",
                "r restart    i info        v grouped                 ? help",
                "             Enter peek    b busy ○                  q quit",
            ]
        );
        // Below the shed rung the hide is unchanged: at 40 columns, `? help` alone.
        let footer = crate::layout::list_view(&m, m.started, stock()).footer;
        assert_eq!(
            footer_rows(&footer, 40, 24)
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>(),
            ["? help"]
        );
    }

    #[test]
    fn the_footer_never_paints_more_than_three_hotkey_rows() {
        // The ceiling and the body floor together, over every arm that reaches a categorised
        // footer × the widths and heights an operator can actually produce: at most three rows
        // of hotkeys, and never more rows than the cap leaves.
        let mut footers: Vec<Vec<Hint>> = vec![contextual_footer()];
        for badge in [
            Badge::Idle,
            Badge::Busy,
            Badge::Starting,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
            Badge::Queued,
            Badge::Checking,
        ] {
            let mut m = idle_service_model();
            m.cards[0].badge = badge;
            footers.push(crate::layout::list_view(&m, m.started, stock()).footer);
        }
        let mut poisoned = idle_service_model();
        poisoned.cards[0].badge = Badge::Crashed;
        poisoned.cards[0].poisoned = true;
        footers.push(crate::layout::list_view(&poisoned, poisoned.started, stock()).footer);
        let mut grouped = multi_service_model();
        for card in &mut grouped.cards {
            card.group = "web.conf".to_string();
            card.badge = Badge::Idle;
        }
        grouped.apply_intent(crate::model::UiIntent::ViewToggle);
        grouped.select_initial(); // the group header row
        footers.push(crate::layout::list_view(&grouped, grouped.started, stock()).footer);
        let mut unmatched = idle_service_model();
        unmatched.apply_intent(crate::model::UiIntent::FilterBegin);
        for c in "zzz".chars() {
            unmatched.apply_intent(crate::model::UiIntent::FilterPush(c));
        }
        unmatched.apply_intent(crate::model::UiIntent::FilterConfirm);
        footers.push(crate::layout::list_view(&unmatched, unmatched.started, stock()).footer);
        for focus in [Pane::Tree, Pane::Log] {
            footers.push(treeview::split_footer(focus, true, None, stock()));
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
    fn the_poisoned_note_survives_the_hide_then_sheds_first() {
        // A poisoned `Crashed` card keeps its ✕ recovery line when the hotkeys go, above
        // `? help` — at 44 columns, one under the *shed* poisoned arm's 45-col rung (its four
        // operator cells are all dim, so shedding them leaves exactly the footer the old
        // build-time gate produced). When the body-floor cap forces a cut the ranking inverts
        // the paint order: the note goes first, and on a list selection — which carries no
        // header — `? help` is last standing.
        let mut m = idle_service_model();
        m.cards[0].badge = Badge::Crashed;
        m.cards[0].poisoned = true;
        let footer = crate::layout::list_view(&m, m.started, stock()).footer;
        assert_eq!(legend::grid_rows(&footer, 44), None, "44 is under the rung");
        assert_eq!(
            legend::grid_rows(&legend::shed_dim(&footer), 44),
            None,
            "…and under the shed rung, so the hide is what is under test",
        );
        let text = |h: u16| {
            footer_rows(&footer, 44, h)
                .iter()
                .map(|r| legend::render_text(r))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            text(24),
            [
                "✕ force-abandoned; its thread has not finished yet",
                "? help",
            ],
        );
        assert_eq!(text(6), ["? help"], "the note sheds first");
    }

    #[test]
    fn the_list_footer_paints_its_columns_on_a_real_grid() {
        // Observed on a real `TestBackend`, not asserted about the pure rows: the whole footer
        // band is the grid — no header row above it — every cell of a category starts on the
        // same **screen** column, and the category seam is 4 cells against the 2 inside a
        // spilled one.
        let (w, h) = (80u16, 24u16);
        let m = idle_unicode_model();
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let painted: Vec<String> = (h - 3..h).map(|y| row_text(buf, y, w)).collect();
        assert_eq!(
            painted.iter().map(|r| r.trim_end()).collect::<Vec<_>>(),
            [
                "s start    r restart    o output      g/G first/last  / find    Ctrl+R reload",
                "x stop     + widen      i info        v grouped                 ? help",
                "t run now  - narrow     Enter peek    b busy ○                  q quit",
            ],
        );
        // The rails, read off the buffer: each column's cells begin at one screen column.
        // The movement category is four cells against a three-row rung, so `/ find` sits in a
        // sibling column of its own — one cell tall, so its rail is read from row 0 alone. The
        // actions category is six, which fills two whole columns and spills nothing.
        for column in [
            ["s start", "x stop", "t run now"],
            ["r restart", "+ widen", "- narrow"],
            ["o output", "i info", "Enter peek"],
            ["g/G first/last", "v grouped", "b busy ○"],
            ["Ctrl+R reload", "? help", "q quit"],
        ] {
            // Counted in **characters**, not bytes: the lens cell's `○` is three bytes wide
            // and one column, so a byte offset would read the rails right of it as skewed.
            let rails: Vec<Option<usize>> = column
                .iter()
                .zip(&painted[..])
                .map(|(cell, row)| row.find(cell).map(|at| row[..at].chars().count()))
                .collect();
            assert_eq!(
                rails
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                1,
                "the column {column:?} keeps one rail: {rails:?} in {painted:?}",
            );
        }
        // The seam between two categories is 4 cells wide; a spill inside a category is the
        // ordinary 2 — on both the categories that spill.
        let widest = &painted[0];
        assert!(
            widest.contains("s start    r restart"),
            "the spilled actions column sits at the 2-cell gap: {widest:?}"
        );
        assert!(
            widest.contains("g/G first/last  / find"),
            "the spilled movement column sits at the same 2-cell gap: {widest:?}"
        );
        assert!(
            widest.contains("r restart    o output"),
            "the actions cell pads to its column, then the 4-cell seam: {widest:?}"
        );
        assert!(
            widest.contains("/ find    Ctrl+R reload"),
            "the widest cell of a column is followed by the bare seam: {widest:?}"
        );
    }

    #[test]
    fn a_short_terminal_hides_the_hotkeys() {
        // A terminal too short for the width's rung hides the hotkeys rather than truncating a
        // flat wrap mid-legend. The 80-col rung is 3 rows, so `h = 7` (a cap of 2) is the first
        // height that cannot hold it — the precondition is computed off that cap rather than
        // typed out, so a rung change cannot make this vacuous. The shed rung busts the cap
        // too (shedding cells never shortens the grid), which is why the *short* leg still
        // reaches the hide.
        let footer = contextual_footer();
        let (w, h) = (80u16, 7u16);
        let cap = (h - TITLE_ROWS - FOOTER_BODY_FLOOR).max(1) as usize;
        for (name, footer) in [
            ("full", footer.clone()),
            ("shed", legend::shed_dim(&footer)),
        ] {
            assert!(
                legend::grid_rows(&footer, w as usize).is_some_and(|rows| rows.len() > cap),
                "the {name} 80-col rung wants more rows than this terminal's cap of {cap}",
            );
        }
        assert_eq!(
            footer_rows(&footer, w, h),
            legend::hidden_rows(&footer).expect("the list footer is categorised"),
        );
        // The ladder helps the short terminal for free: widen the same 7-row terminal past the
        // arm's one-row band and it takes that rung instead of hiding.
        let wide = footer_rows(&footer, 168, h);
        assert_eq!(
            wide,
            legend::grid_rows(&footer, 168).expect("the service footer grids at 168"),
        );
        assert_eq!(wide.len(), 1, "one hotkey row and nothing else: {wide:?}");
    }

    #[test]
    fn a_wide_terminal_gives_the_list_back_the_rows_the_footer_drops() {
        // The rows the footer gives up go to the body, observed on a real backend rather than
        // asserted about `footer_rows`: seventeen services (more than even the widest band can
        // paint, so the count is the viewport's and never the fixture's) at h = 20, across the
        // service arm's three bands. The footer steps 3 → 2 → 1 rows and the list paints one
        // more service at each step.
        use crate::event::ServiceEvent;
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            (0..17)
                .map(|i| CardModel::seed(format!("svc{i:02}"), "manual", false))
                .collect(),
        );
        m.select_initial();
        m.apply(
            ServiceEvent::Armed {
                service: "svc00".into(),
            },
            m.started,
        );
        let h = 20u16;
        let mut seen: Vec<(usize, usize)> = Vec::new();
        for w in [80u16, 105, 168] {
            let footer = crate::layout::list_view(&m, m.started, stock()).footer;
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            let whole = whole_buf(terminal.backend().buffer(), w, h);
            let painted = (0..17)
                .filter(|i| whole.contains(&format!("svc{i:02}")))
                .count();
            seen.push((footer_rows(&footer, w, h).len(), painted));
        }
        assert_eq!(
            seen,
            [(3, 13), (2, 14), (1, 15)],
            "each row the footer sheds becomes a service row",
        );
        // The invariant is the **+1 step**, not the absolute counts: each of those is one
        // lower than before ADR-0080 because the list's band grew a row for the host-load
        // strip (`LIST_TITLE_ROWS`). Re-baselined rather than bought back by raising `h`,
        // which would hide that geometry change from the one test measuring the list's body
        // budget.
    }

    #[test]
    fn the_run_footer_takes_the_grid_header_less_on_both_panes() {
        // The run view's footer grids on either shown pane, with the nav category
        // spilling into a sibling column — and, now the `· maximized` tag is gone (ADR-0076),
        // it composes no `Hint::bare` at all, so it contributes **no** grid header row. Every
        // painted row carries a hotkey; the confirmed filter's needle is the surviving example
        // of that header row (`the_confirmed_filter_needle_is_the_grids_header_row`).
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
    fn the_uncategorised_footers_are_unchanged() {
        // The info footer, a flash and the filter-typing prompt carry no category, so they
        // render exactly as they did — the flat wrap, at every width.
        let m = idle_unicode_model();
        let filtering = {
            let mut m = m.clone();
            m.apply_intent(crate::model::UiIntent::FilterBegin);
            for c in "stäub".chars() {
                m.apply_intent(crate::model::UiIntent::FilterPush(c));
            }
            crate::layout::list_view(&m, m.started, stock()).footer
        };
        let info = {
            let mut m = m.clone();
            m.apply_intent(crate::model::UiIntent::InfoToggle);
            crate::infoview::info_view(&m, m.started, stock())
                .expect("the info view opens")
                .footer
        };
        for footer in [
            info,
            vec![Hint::bare("Config reloaded - no changes")],
            filtering,
        ] {
            for w in [16u16, 80] {
                assert_eq!(
                    footer_rows(&footer, w, 24),
                    legend::wrap_hints(&footer, w as usize),
                    "an uncategorised footer keeps the flat wrap at {w}: {footer:?}",
                );
            }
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
            card.group = "web.conf".to_string();
            // Park the members: a bare seed is `Badge::Starting`, which now renders the *large*
            // executing diamond 🔷; this test pins the small 🔹, so hold them armed/idle.
            card.badge = crate::model::Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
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
        // No count rides the name any more, parenthesized or worded: the name ends the Service
        // cell, so only padding follows it. Since the footer stopped naming its selection the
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
    fn service_prefix_spans_peels_the_connector_at_a_reset_weight() {
        // A `├─`/`└─`-prefixed service string yields two spans — the guide at the
        // shared `connector_style` (never varying with the row's badge, so the column keeps one
        // weight) and the content raw (no fg, so it inherits the line's state tint). Exercised
        // with a realistic composed string (connector + wide default icon + separator + name),
        // not a placeholder, for both connectors and both color values.
        for connector in [TREE_CONNECTOR_MID, TREE_CONNECTOR_LAST] {
            let service = format!("{connector}🔹 harbour_grooming");
            // The layout's `name_range`: the composed prefix's length, so the name region is
            // exactly the trailing name. It holds no `::`, so the body stays one span.
            let name = service.len() - "harbour_grooming".len()..service.len();
            for palette in [Palette::Plain, Palette::Ansi] {
                let spans = service_prefix_spans(&service, name.clone(), false, palette);
                assert_eq!(spans.len(), 2, "connector row splits into guide + content");
                assert_eq!(spans[0].content, connector, "guide span is the connector");
                assert_eq!(
                    spans[0].style,
                    connector_style(palette),
                    "the guide rides the shared connector style (palette={palette:?})"
                );
                assert!(
                    !spans[0].style.add_modifier.contains(Modifier::DIM),
                    "the guide is full weight, never dimmed (palette={palette:?})"
                );
                assert!(
                    spans[1].content.ends_with("harbour_grooming"),
                    "content span carries the icon + name: {:?}",
                    spans[1].content
                );
                assert_eq!(
                    spans[1].style.fg, None,
                    "content sets no fg — it inherits the whole-line state tint"
                );
            }

            // Under color the guide names the terminal default explicitly, which is what lets it
            // escape a `Stopped` row's whole-line tint; under `!color` it is plain (no fg), so
            // the two spans re-join to a flat cell byte-for-byte.
            assert_eq!(
                service_prefix_spans(&service, name.clone(), false, Palette::Ansi)[0]
                    .style
                    .fg,
                Some(Color::Reset),
                "the guide reads terminal-default fg, not the badge tint"
            );
            assert_eq!(
                service_prefix_spans(&service, name.clone(), false, Palette::Plain)[0]
                    .style
                    .fg,
                None,
                "the guide carries no fg under !palette"
            );
        }

        // A top-level (bare, un-namespaced) row has no connector — one raw span, byte-identical to
        // today's single-string cell; an emoji icon never opens a false split.
        let flat = service_prefix_spans(
            "🔹 harbour_dev",
            3.."🔹 harbour_dev".len(),
            false,
            Palette::Ansi,
        );
        assert_eq!(flat.len(), 1, "a connector-less row stays one span");
        assert_eq!(flat[0].content, "🔹 harbour_dev");
        assert_eq!(
            flat[0].style.fg, None,
            "no tint on a connector-less content span"
        );
    }

    /// The one **shared** fixture behind every `::`-recede assertion below — pure spans, the
    /// three rendered surfaces, and the `NO_COLOR`/selected legs — so no two of them can drift
    /// onto their own hand-written name. Deliberately adversarial rather than `foo::bar`:
    ///
    /// - `lunchbox::digest` — the card's own two-level example, under its group header (so its
    ///   *row* spells the leaf and has nothing to dim, while flat view spells it in full),
    /// - `lunchbox::promo::develop` — an n-level name (ADR-0073) with **two** separators,
    /// - `harbour::夜間_backup` — a wide-unicode leaf on an **orphan** (ADR-0028) whose group is
    ///   gone, so it is a *top-level* qualified row and its cell carries the 🪦 marker ahead of
    ///   the name: the composed prefix a naive whole-cell split would misread.
    fn namespaced_fixture() -> crate::model::DashboardModel {
        use crate::model::{Badge, CardModel, DashboardModel};
        let card = |name: &str, group: &str, orphan: bool| {
            let mut c = CardModel::seed(name, "monthly", false);
            c.group = group.to_string();
            c.badge = Badge::Idle;
            c.orphan = orphan;
            c
        };
        DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![
                card("lunchbox::digest", "lunchbox", false),
                card("lunchbox::promo::develop", "lunchbox::promo", false),
                card("harbour::夜間_backup", "", true),
            ],
        )
    }

    /// The rendered `Service` cell of the row named `name`, as the shell paints it: the row the
    /// real `list_view` emits, routed through the real [`row_cell`] span split. One seam, so a
    /// test asserts over the very spans that reach the buffer.
    fn service_spans(
        m: &crate::model::DashboardModel,
        name: &str,
        selected: bool,
        palette: Palette,
    ) -> Vec<Span<'static>> {
        let row = crate::layout::list_view(m, m.started, stock())
            .rows
            .into_iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("a row for {name}"));
        service_prefix_spans(&row.service, row.name_range.clone(), selected, palette)
    }

    #[test]
    fn dim_separator_spans_dims_every_separator() {
        // Every `::` inside the displayed name recedes through the SHARED
        // `recede_style` while the namespace and leaf segments stay raw (no fg, no DIM), for a
        // two-level name, an n-level one, and a wide-unicode/orphan-marked one, under both
        // colour values. The spans are a byte partition of the cell, so the measured Service
        // width is untouched.
        // The board boots flat (ADR-0066 amendment), so every row already spells its qualified
        // name — no toggle needed.
        let flat = namespaced_fixture();
        for (name, want_seps) in [
            ("lunchbox::digest", 1),
            ("lunchbox::promo::develop", 2),
            ("harbour::夜間_backup", 1),
        ] {
            for palette in [Palette::Plain, Palette::Ansi] {
                let spans = service_spans(&flat, name, false, palette);
                let seps: Vec<_> = spans.iter().filter(|s| s.content == SEP).collect();
                assert_eq!(
                    seps.len(),
                    want_seps,
                    "{name}: every separator gets its own span (palette={palette:?}): {spans:?}"
                );
                for sep in &seps {
                    assert_eq!(
                        sep.style,
                        recede_style(true, false, palette),
                        "{name}: the separator rides the shared recede (palette={palette:?})"
                    );
                }
                // The name's own segments — and the connector-less prefix around them — keep
                // full weight: no fg of their own, no DIM to fight the separator's.
                for span in spans.iter().filter(|s| s.content != SEP) {
                    assert_eq!(
                        span.style.fg, None,
                        "{name}: {:?} keeps the line's own fg (palette={palette:?})",
                        span.content
                    );
                    assert!(
                        !span.style.add_modifier.contains(Modifier::DIM),
                        "{name}: {:?} is not dimmed (palette={palette:?})",
                        span.content
                    );
                }
                // The drawn spans concatenate back to the cell, so
                // the content-fit measurement measures exactly what renders.
                let row = crate::layout::list_view(&flat, flat.started, stock())
                    .rows
                    .into_iter()
                    .find(|r| r.name == name)
                    .expect("the flat row");
                let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
                assert_eq!(joined, row.service, "{name}: the spans partition the cell");
                assert_eq!(
                    joined.width() as u16,
                    service_cell_content_width(&row),
                    "{name}: dimming changes colour, never advance width"
                );
            }
        }
    }

    #[test]
    fn a_leaf_name_yields_no_separator_span() {
        // A `NameStyle::Leaf` row — a member under its group header — spells no
        // namespace, so there is no separator to dim and its cell comes out **byte-identical**
        // to the connector peel it renders today (the guide span, then one raw body). Asserted
        // over both an ASCII and a wide-unicode leaf, against the *empty-range* rendering of
        // the same cell rather than a hand-written span list.
        // Grouped view is where a `Leaf` row exists at all, so flip out of the flat board the
        // model boots on (ADR-0066 amendment). No `GroupExpandAll` is needed: the fixture stamps
        // its groups *before* `seed`, so `seed_expanded_groups` already put `lunchbox` and
        // `lunchbox::promo` in the collapse set and the first entry into the tree is expanded.
        let mut m = namespaced_fixture();
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        for name in ["lunchbox::digest", "lunchbox::promo::develop"] {
            for palette in [Palette::Plain, Palette::Ansi] {
                let row = crate::layout::list_view(&m, m.started, stock())
                    .rows
                    .into_iter()
                    .find(|r| r.name == name)
                    .expect("the member row");
                assert!(
                    !row.service[row.name_range.clone()].contains(SEP),
                    "{name}: a member row spells only its leaf: {:?}",
                    row.service
                );
                let spans =
                    service_prefix_spans(&row.service, row.name_range.clone(), false, palette);
                assert_eq!(
                    spans,
                    service_prefix_spans(&row.service, 0..0, false, palette),
                    "{name}: a separator-less name renders exactly today's spans (palette={palette:?})"
                );
                assert!(
                    spans.iter().all(|s| s.content != SEP),
                    "{name}: nothing is dimmed as a separator: {spans:?}"
                );
            }
        }
    }

    #[test]
    fn separator_recede_under_no_color_is_dim_only() {
        // With colour unavailable the recede carries no fg at all, so the `::` is
        // still *painted* — `DIM` alone mutes it — and the cell still spells the whole
        // qualified name. A vanished or blanked separator would make the name unparseable.
        // The board boots flat (ADR-0066 amendment), so every row already spells its qualified
        // name — no toggle needed.
        let flat = namespaced_fixture();
        let spans = service_spans(&flat, "lunchbox::promo::develop", false, Palette::Plain);
        let seps: Vec<_> = spans.iter().filter(|s| s.content == SEP).collect();
        assert_eq!(seps.len(), 2, "both separators still get their own span");
        for sep in seps {
            assert_eq!(
                sep.style,
                recede_style(true, false, Palette::Plain),
                "the separator rides the shared recede's NO_COLOR leg: {sep:?}"
            );
            assert!(
                sep.style.add_modifier.contains(Modifier::DIM),
                "the DIM carries the recede where colour is unavailable: {sep:?}"
            );
        }
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            joined.ends_with("lunchbox::promo::develop"),
            "the name still reads intact: {joined:?}"
        );
    }

    #[test]
    fn selected_separator_drops_bold_not_glyph() {
        // On the colour selection bar the separator drops its `DarkGray` (which would
        // sink into the steel-blue) and **cancels** the row's BOLD instead, so it reads quieter
        // than its neighbours without being repainted — exactly the shared recede's selected leg,
        // asserted against that helper rather than a second hand-written style.
        // The board boots flat (ADR-0066 amendment), so every row already spells its qualified
        // name — no toggle needed.
        let flat = namespaced_fixture();
        let spans = service_spans(&flat, "lunchbox::promo::develop", true, Palette::Ansi);
        let seps: Vec<_> = spans.iter().filter(|s| s.content == SEP).collect();
        assert_eq!(seps.len(), 2, "both separators are their own span");
        for sep in seps {
            assert_eq!(sep.style, recede_style(true, true, Palette::Ansi));
            assert_eq!(sep.style.fg, None, "no fg of its own on the bar");
            assert!(
                sep.style.sub_modifier.contains(Modifier::BOLD),
                "the separator cancels the selected row's BOLD: {sep:?}"
            );
            assert!(
                sep.style.add_modifier.contains(Modifier::DIM),
                "the DIM still carries the recede on the bar: {sep:?}"
            );
        }
    }

    #[test]
    fn dim_separator_spans_dims_a_group_path() {
        // A group header's cell goes through the very same split, keyed off the
        // header's own `name_range` — so any `::` a header ever spells recedes exactly like a
        // service row's, while the chevron and folder icon before it stay raw. Nothing trails
        // the name now, so the range runs to the cell's end and the tail branch never fires:
        // the last span *is* the name's, ending the cell. Driven over a group label spelling a
        // **path** (`lunchbox::promo`), which is what the header would carry if it ever spelled
        // one; that today's nested header spells only its leaf is pinned on the layout side by
        // `name_range_addresses_the_displayed_name`.
        let path = "lunchbox::promo";
        let cell = format!("⊟ 📦 {path}");
        let range = "⊟ 📦 ".len()..cell.len();
        let spans = dim_separator_spans(&cell, range, false, Palette::Ansi);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, cell, "the spans partition the label");
        let seps: Vec<_> = spans.iter().filter(|s| s.content == SEP).collect();
        assert_eq!(seps.len(), 1, "the path's separator is dimmed: {spans:?}");
        assert_eq!(seps[0].style, recede_style(true, false, Palette::Ansi));
        assert!(
            spans.last().is_some_and(|s| s.content.as_ref() == "promo"),
            "the name's last segment ends the cell — nothing trails it: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content.starts_with("⊟ 📦 ") && s.style == Style::default()),
            "the chevron + folder icon stay raw: {spans:?}"
        );
    }

    /// Render just the run view's **pinned list-row header** for `row` — the real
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

    /// The columns of the `::` on row `y` — every `:` glyph cell, in order.
    fn separator_cols(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> Vec<u16> {
        (0..w).filter(|&x| glyph(buf, x, y) == ":").collect()
    }

    #[test]
    fn a_qualified_name_dims_its_separator_in_list_flat_and_run_header() {
        // On every `:` cell: DIM + the recede's DarkGray; on the name glyphs either side of it:
        // neither.
        //
        // The board boots **flat** (ADR-0066 amendment), so it is the *grouped* term that takes
        // the toggle — keeping the two list surfaces genuinely distinct rather than collapsing
        // both onto the same render. Grouped view opens expanded (the fixture stamps its groups
        // before `seed`), which only adds the `lunchbox`/`lunchbox::promo` headers and their leaf
        // members above the needle: the orphan `harbour::夜間_backup` has no group, so it renders
        // top-level and qualified with its 🪦 marker either way, and all five rows still fit the
        // 120×12 grid.
        let flat = namespaced_fixture();
        let mut m = flat.clone();
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        let (w, h) = (120u16, 12u16);

        // Each surface as (what it is, its buffer, the row carrying the qualified name).
        let grouped_term = render_list_buf(&m, w, h, Palette::Ansi);
        let flat_term = render_list_buf(&flat, w, h, Palette::Ansi);
        let header_row = crate::layout::service_row(
            &m,
            m.cards
                .iter()
                .find(|c| c.name == "lunchbox::promo::develop")
                .expect("the card"),
            "",
            crate::layout::NameStyle::Qualified,
            m.started,
        );
        let header_term = render_header_buf(&header_row, w, Palette::Ansi);
        let surfaces: [(&str, &ratatui::buffer::Buffer, &str); 3] = [
            // The grouped list: the orphan's group is gone, so it renders top-level and
            // qualified — with its 🪦 marker ahead of the name.
            ("grouped list", grouped_term.backend().buffer(), "harbour"),
            ("flat view", flat_term.backend().buffer(), "develop"),
            ("run header", header_term.backend().buffer(), "develop"),
        ];
        for (what, buf, needle) in surfaces {
            let y = (0..h)
                .find(|&y| {
                    row_text(buf, y, w).contains(needle) && row_text(buf, y, w).contains(':')
                })
                .unwrap_or_else(|| panic!("{what}: a row spelling a qualified name"));
            let cols = separator_cols(buf, y, w);
            assert!(
                !cols.is_empty() && cols.len().is_multiple_of(2),
                "{what}: the separators paint as whole `::` pairs: {cols:?} in {:?}",
                row_text(buf, y, w)
            );
            for x in &cols {
                assert!(
                    cell_mod(buf, *x, y).contains(Modifier::DIM),
                    "{what}: the separator at {x} is dimmed: {:?}",
                    row_text(buf, y, w)
                );
                assert_eq!(
                    cell_fg(buf, *x, y),
                    Some(Color::DarkGray),
                    "{what}: the separator at {x} recedes to DarkGray"
                );
            }
            // The name glyph immediately left of the first separator, and right of the last,
            // keep full weight — the leaf and the namespace read at the same weight as ever.
            for x in [cols[0] - 1, cols[cols.len() - 1] + 1] {
                assert!(
                    !cell_mod(buf, x, y).contains(Modifier::DIM),
                    "{what}: the name glyph at {x} is not dimmed: {:?}",
                    row_text(buf, y, w)
                );
                assert_ne!(
                    cell_fg(buf, x, y),
                    Some(Color::DarkGray),
                    "{what}: the name glyph at {x} keeps full weight"
                );
            }
        }
    }

    #[test]
    fn no_color_keeps_the_separator_legible() {
        // With colour unavailable the separator must still be *painted* and
        // carry its meaning through the recede's `DIM` — a blanked or vanished `::` would leave
        // `lunchboxpromodevelop` on screen, unparseable. Same shared fixture, flat view (which
        // spells every name in full).
        // The board boots flat (ADR-0066 amendment), so every row already spells its qualified
        // name — no toggle needed.
        let flat = namespaced_fixture();
        let (w, h) = (120u16, 12u16);
        let term = render_list_buf(&flat, w, h, Palette::Plain);
        let buf = term.backend().buffer();
        let y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("lunchbox::promo::develop"))
            .expect("the n-level row renders");
        let cols = separator_cols(buf, y, w);
        assert_eq!(cols.len(), 4, "both `::` still paint, all four colons");
        for x in &cols {
            assert_eq!(glyph(buf, *x, y), ":", "the glyph is not blanked");
            assert!(
                cell_mod(buf, *x, y).contains(Modifier::DIM),
                "the DIM carries the recede under NO_COLOR (x={x})"
            );
        }
        assert!(
            row_text(buf, y, w).contains("lunchbox::promo::develop"),
            "the whole name still reads: {:?}",
            row_text(buf, y, w)
        );
    }

    #[test]
    fn a_selected_rows_separator_is_quiet_on_the_bar() {
        // On the selection bar the separator must read *quieter* than its
        // neighbours without losing legibility — the `::` cells keep the bar's background (not
        // blanked, not repainted), carry DIM, and drop the row's BOLD, while the name glyphs on
        // the same row keep that BOLD. This is `recede_style`'s selected leg used mid-string for
        // the first time, so it is asserted through the buffer, not just the helper.
        // The board boots flat (ADR-0066 amendment) with the cursor already on row 0 — the first
        // service, since flat view has no headers — so every row spells its qualified name and
        // the selection is where this test wants it, with no key pressed.
        let flat = namespaced_fixture();
        let (w, h) = (120u16, 12u16);
        let term = render_list_buf(&flat, w, h, Palette::Ansi);
        let buf = term.backend().buffer();
        let y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("lunchbox::digest"))
            .expect("the selected row renders");
        let cols = separator_cols(buf, y, w);
        assert_eq!(cols.len(), 2, "the `::` paints as two cells: {cols:?}");
        for x in &cols {
            assert_eq!(
                glyph(buf, *x, y),
                ":",
                "the separator is not blanked on the bar"
            );
            assert_eq!(
                cell_bg(buf, *x, y),
                Some(SELECTION_BG),
                "the separator keeps the selection bar under it (x={x})"
            );
            assert!(
                cell_mod(buf, *x, y).contains(Modifier::DIM),
                "the separator is dim on the bar (x={x})"
            );
            assert!(
                !cell_mod(buf, *x, y).contains(Modifier::BOLD),
                "the separator drops the selected row's BOLD (x={x})"
            );
        }
        for x in [cols[0] - 1, cols[1] + 1] {
            assert!(
                cell_mod(buf, x, y).contains(Modifier::BOLD),
                "the name glyph at {x} keeps the selected row's BOLD: {:?}",
                row_text(buf, y, w)
            );
        }
    }

    #[test]
    fn a_stopped_service_keeps_its_tree_connector_at_full_weight() {
        // A group with a mix of an
        // Idle and a Stopped member (the exact realistic mix the card cites — a stack of
        // `Stopped` services fading the guide). Under color, the Stopped row's `└─` connector
        // must escape the whole-line DarkGray tint that mutes its name, and must read the *same*
        // weight as the Idle sibling's `├─` connector — one unbroken, full-weight guide down the
        // group.
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut idle = CardModel::seed("harbour_dev", "kanban", false);
        idle.badge = Badge::Idle;
        let mut stopped = CardModel::seed("harbour_grooming", "kanban", false);
        stopped.badge = Badge::Stopped;
        let mut m = DashboardModel::seed("root.conf", Instant::now(), vec![idle, stopped]);
        for card in &mut m.cards {
            card.group = "harbour.conf".to_string();
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the harbour.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();

        // The `(x, y)` of the first cell holding `g` on the row carrying `name`.
        let cell_at = |name: &str, g: &str| -> (u16, u16) {
            let y = (0..h - 1)
                .find(|&y| row_text(buf, y, w).contains(name))
                .unwrap_or_else(|| panic!("service {name:?} not rendered"));
            let x = (0..w)
                .find(|&x| glyph(buf, x, y) == g)
                .unwrap_or_else(|| panic!("glyph {g:?} not on the {name:?} row"));
            (x, y)
        };

        // Stopped row: the connector escapes the whole-line tint while the name still
        // recedes under it, and the connector carries no dim of its own.
        let (cx, cy) = cell_at("harbour_grooming", "└");
        let (nx, ny) = cell_at("harbour_grooming", "v"); // first letter of the name
        assert_ne!(
            cell_fg(buf, cx, cy),
            Some(Color::DarkGray),
            "the Stopped service's connector escapes the whole-line dim"
        );
        assert!(
            !cell_mod(buf, cx, cy).contains(Modifier::DIM),
            "the Stopped service's connector renders at full weight, not dimmed"
        );
        assert_eq!(
            cell_fg(buf, nx, ny),
            Some(Color::DarkGray),
            "the Stopped service's name still recedes (the receded look is preserved)"
        );

        // The Stopped connector reads the *same* weight as the Idle sibling's — a
        // constant-weight guide, asserted as a read-equality of the two buffer cells in both fg
        // and modifier, over one shared render.
        let (ix, iy) = cell_at("harbour_dev", "├");
        assert_eq!(
            (cell_fg(buf, cx, cy), cell_mod(buf, cx, cy)),
            (cell_fg(buf, ix, iy), cell_mod(buf, ix, iy)),
            "the Stopped and Idle connectors read one unbroken weight down the group"
        );
    }

    #[test]
    fn a_selected_grouped_member_keeps_its_connector_legible_on_the_bar() {
        // On the selection bar the connector must stay legible — the terminal-default fg
        // reads on the blue, and the connector rides the bar at the same weight as the rest of
        // the row. Asserted at two levels, kept apart on purpose: the span level, where the
        // explicit `Reset` is a real fact, and the buffer level, where only what survives the
        // line→cell→span cascade can be seen.
        assert_eq!(
            connector_style(Palette::Ansi).fg,
            Some(Color::Reset),
            "on the bar the connector keeps the terminal default, which reads on the blue"
        );
        assert!(
            !connector_style(Palette::Ansi)
                .add_modifier
                .contains(Modifier::DIM),
            "the connector carries no dim on the bar either"
        );

        // Buffer level, over the same realistic Idle/Stopped group as the uniformity test: the
        // selected member's own state must not change the answer (a Stopped row tints its line
        // DarkGray), so walk selection onto each in turn and check both against one constant.
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut idle = CardModel::seed("harbour_dev", "kanban", false);
        idle.badge = Badge::Idle;
        let mut stopped = CardModel::seed("harbour_grooming", "kanban", false);
        stopped.badge = Badge::Stopped;
        let base = DashboardModel::seed("root.conf", Instant::now(), vec![idle, stopped]);
        let (w, h) = (120u16, 12u16);
        // One expected fg for both rows — an untinted Idle line and a DarkGray-tinted Stopped one
        // — which is the uniformity property holding *on* the bar too.
        for (name, connector) in [("harbour_dev", "├"), ("harbour_grooming", "└")] {
            let mut m = base.clone();
            for card in &mut m.cards {
                card.group = "harbour.conf".to_string();
            }
            // The board boots flat (ADR-0066 amendment) and this test renders the grouped
            // tree, so flip it; the group stamps land after `seed`, so the collapse set is empty.
            m.apply_intent(crate::model::UiIntent::ViewToggle);
            m.select_initial(); // row 0 — the harbour.conf header
            m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
            while m.selected_card().map(|c| c.name.as_str()) != Some(name) {
                m.apply_intent(crate::model::UiIntent::SelectDown);
            }
            let terminal = render_list_buf(&m, w, h, Palette::Ansi);
            let buf = terminal.backend().buffer();
            let y = (0..h - 1)
                .find(|&y| row_text(buf, y, w).contains(name))
                .unwrap_or_else(|| panic!("service {name:?} not rendered"));
            let cx = (0..w)
                .find(|&x| glyph(buf, x, y) == connector)
                .unwrap_or_else(|| panic!("connector {connector:?} not on the {name:?} row"));
            let nx = (0..w)
                .find(|&x| glyph(buf, x, y) == "v")
                .unwrap_or_else(|| panic!("the name's first letter is not on the {name:?} row"));
            assert_eq!(
                cell_bg(buf, cx, y),
                Some(SELECTION_BG),
                "{name}: the selection bar runs unbroken under the connector"
            );
            assert!(
                !cell_mod(buf, cx, y).contains(Modifier::DIM),
                "{name}: the selected row's connector is not dimmed into the bar"
            );
            assert_eq!(
                cell_mod(buf, cx, y),
                cell_mod(buf, nx, y),
                "{name}: the connector reads at the same weight as its own name cell \
                 (both BOLD, inherited from the selected row)"
            );
            assert!(
                cell_mod(buf, cx, y).contains(Modifier::BOLD),
                "{name}: the connector rides the selected row's BOLD"
            );
            assert_eq!(
                cell_fg(buf, cx, y),
                Some(Color::Reset),
                "{name}: the connector keeps the terminal default on the bar, whatever the \
                 row's own state tint"
            );
        }
    }

    /// The stopped member of [`stopped_row_fixture`] — wide CJK in its tail, and no `::`.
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
    /// (a stale age, a far `Next`) are provably absent; no name here holds a `::` either, the
    /// third standing exemption ([`dim_separator_spans`]).
    fn stopped_row_fixture() -> crate::model::DashboardModel {
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut idle = CardModel::seed("harbour_dev", "Monthly at 09:15", false);
        idle.badge = Badge::Idle;
        let mut stopped = CardModel::seed(STOPPED_MEMBER, STOPPED_MEMBER_TRIGGER, false);
        stopped.badge = Badge::Stopped;
        let mut m = DashboardModel::seed("root.conf", Instant::now(), vec![idle, stopped]);
        for card in &mut m.cards {
            card.group = "harbour.conf".to_string();
            card.last_activity_at = Some(m.started);
        }
        // The board boots flat (ADR-0066 amendment) and these tests render the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the harbour.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
        m
    }

    /// The 18-cell jittered cadence [`stopped_row_fixture`]'s stopped member carries — the one
    /// label in the vocabulary that outgrows [`TRIGGER_COL_WIDTH`], and the reason its cell
    /// carries an elision `…` at all.
    const STOPPED_MEMBER_TRIGGER: &str = "Every 100ms..500ms";

    /// The terminal width the stopped-row weight tests render at: the **widest** one whose
    /// `Trigger` column is still narrower than [`STOPPED_MEMBER_TRIGGER`], so the cell keeps the
    /// elision the AC reads. Derived rather than typed — the stretch spends a quarter of the
    /// slack on `Trigger` ([`trigger_col_width`]), so this walks up with the share and the cap
    /// instead of going stale — and comfortably past the fixture's own name cell, whose wide
    /// tail [`an_unselected_stopped_row_reads_at_its_badges_weight`] reads by its `監` needle.
    fn stopped_row_width() -> u16 {
        (stretch_floor()..)
            .take_while(|&w| trigger_col_width(w) < STOPPED_MEMBER_TRIGGER.width() as u16)
            .last()
            .expect("the fixture's cadence outgrows the column at the stretch floor")
    }

    /// The `(x, y)` where `needle` begins on the row carrying `service` — scanned in **screen
    /// columns**, so a wide glyph left of it (the ▪️ icon, a CJK name) shifts a byte index but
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
        // An **unselected** stopped row must
        // read at *one* weight — its own `□ Stopped` badge's. The name, the `Trigger` cadence
        // (through its elision `…`) and the `Last Activity` age each read the same `(fg,
        // modifier)` as that row's `State` cell, asserted as a read-equality of buffer cells on
        // one render rather than against a re-typed `DarkGray + DIM` literal. On both `color`
        // legs: the recede rides the `DIM`, so it survives with no palette — which is what makes
        // a stopped row tell itself apart from an idle one under `NO_COLOR` by more than its
        // badge and its ▪️ icon.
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
        }
    }

    #[test]
    fn a_selected_stopped_row_lifts_its_recede_and_restores_it_off_the_cursor() {
        // Under the cursor the recede lifts entirely — `DarkGray` sinks into the
        // `SELECTION_BG` bar and `DIM` under `REVERSED` is no better, so the one row the
        // operator is looking at trades the cue for legibility (it still says "off" by shape:
        // `□ Stopped`, the ▪️ icon, the blank `Next Run`). Asserted as a scan of the **whole**
        // row — no cell carrying `DIM` or a `DarkGray` fg — which is sound for this fixture
        // precisely because it holds none of the three cells the non-goals leave receding on a
        // selected row: no `::` in the name, a fresh age, and a blank `Next`.
        let mut m = stopped_row_fixture();
        let stopped = STOPPED_MEMBER_HEAD;
        while m.selected_card().map(|c| c.name.as_str()) != Some(STOPPED_MEMBER) {
            m.apply_intent(crate::model::UiIntent::SelectDown);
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

        m.apply_intent(crate::model::UiIntent::SelectUp);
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
        // whole cell, that name truncates gracefully via the existing path (no panic, no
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
            card.group = long.to_string();
            card.badge = crate::model::Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the group header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand it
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
    fn group_name_style_is_bold_not_dim() {
        // The group-header name style is BOLD (a section-header weight) and never DIM, and sets
        // no fg/bg — so it composes over whatever line style the row carries (plain, selection
        // bar, or `REVERSED`) without masking a colour.
        let s = group_name_style();
        assert!(
            s.add_modifier.contains(Modifier::BOLD),
            "the group name is bold",
        );
        assert!(
            !s.add_modifier.contains(Modifier::DIM),
            "the group name carries no dim",
        );
        assert_eq!(
            s.fg, None,
            "the group name style sets no fg (composes over the line)"
        );
        assert_eq!(
            s.bg, None,
            "the group name style sets no bg (the selection bar survives)"
        );
    }

    #[test]
    fn a_group_header_name_is_bold_but_a_service_name_is_not() {
        // A group/config-file header's NAME renders bold (a section-header weight) while an
        // *unselected* service under it keeps its base weight. Observed on a real `TestBackend`
        // over a realistic config-file group, for both colour values (bold is a modifier, so
        // `NO_COLOR`-safe). Here the selection sits on the first *member*, so the group header is
        // unselected — proving the bold is the group's own weight, not the selection's — and the
        // base-weight assertion reads the *second, unselected* member (a selected row now also
        // bolds as its second cue, so the plain-service proof must avoid the cursor row).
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
            c.group = "lunchbox.conf".to_string();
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
    }

    #[test]
    fn a_selected_group_keeps_bold_and_shows_the_bar() {
        // Selecting a group shows the selection background bar AND keeps the bold
        // — the two compose (bg = selected, bold = it's a group) with no ambiguity. Observed
        // under color on a real `TestBackend`; selection sits on the group header (row 0).
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_lunchbox", "manual", false),
                CardModel::seed("nightly_backup", "manual", false),
            ],
        );
        for c in &mut m.cards {
            c.group = "lunchbox.conf".to_string();
            c.badge = Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the lunchbox.conf header stays selected
        let (w, h) = (120u16, 12u16);
        let terminal = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();
        let gy = (0..h)
            .find(|&y| row_text(buf, y, w).contains("lunchbox.conf"))
            .expect("the group header row renders");
        let gx = text_col(buf, gy, w, "lunchbox").expect("the group name on its row");
        assert!(
            cell_mod(buf, gx, gy).contains(Modifier::BOLD),
            "the selected group name keeps its bold",
        );
        assert_eq!(
            cell_bg(buf, gx, gy),
            Some(SELECTION_BG),
            "the selected group name carries the selection bar under it",
        );
    }

    #[test]
    fn a_group_row_shows_its_most_recent_member_activity() {
        // ADR-0030: with no member in flight, the group header's `Liveness` cell rolls up
        // the **most-recent** member's last-output age, not a sum — observed through the real
        // render. Member `b` emitted more recently (a larger anchor ⇒ a smaller age), so the
        // header reads its age token.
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
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        // Forward-only anchors off `m.started`, rendered 90s later: `a` last emitted 90s ago
        // (⇒ "1m"), `b` 30s ago (⇒ "30s", the newer). The group rolls up to `b`'s "30s".
        m.cards[0].last_activity_at = Some(m.started); // 90s old at render
        m.cards[1].last_activity_at = Some(m.started + Duration::from_secs(60)); // 30s old (newer)
        let (w, h) = (120u16, 12u16);
        let now = m.started + Duration::from_secs(90);
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let gy = (0..h)
            .find(|&y| row_text(buf, y, w).contains("web.conf"))
            .expect("the group header row renders");
        let row = row_text(buf, gy, w);
        assert!(
            row.contains("30s"),
            "the group Activity is the most-recent member's age (30s), not the older 1m: {row:?}",
        );
        assert!(
            !row.contains("1m"),
            "the older member's age does not win the rollup: {row:?}",
        );
    }

    #[test]
    fn a_group_activity_survives_a_narrow_terminal() {
        // `Last Activity` is the live signal the ladder sheds **last**, so the
        // narrow shed gives up `Trigger` and then `Next Run` before it — 80 cols is still inside
        // the four-column band — and a group's Liveness cell renders at 80 cols and 120 alike,
        // the group row staying aligned (icon/name/connectors intact, no panic).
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
            // Park the members so they render the small 🔹 this test pins (a bare seed is
            // `Badge::Starting` → the large executing 🔷).
            c.badge = crate::model::Badge::Idle;
        }
        // A member last emitted 90s ago ⇒ the group Liveness reads "1m 30s" — the "1m" needle.
        m.cards[0].last_activity_at = Some(m.started);
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        // Expand so a member connector renders.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the web.conf header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let h = 12u16;
        let now = m.started + Duration::from_secs(90);

        // Locate the group header by its icon (📜), not its name: the Service column is
        // content-fit and squeezes on a narrow terminal, so the name is the one cell that can
        // truncate here — the Liveness age still renders in its fixed cell, which is what this
        // test pins. The header is the only 📜 row: no footer echoes the icon.
        let group_row = |t: &Terminal<ratatui::backend::TestBackend>, w: u16| {
            let buf = t.backend().buffer();
            (0..h)
                .find(|&y| row_text(buf, y, w).contains("📜"))
                .map(|y| row_text(buf, y, w))
                .expect("the group header row renders")
        };

        for w in [80u16, 120u16] {
            let t = render_list_buf_at(&m, now, w, h, Palette::Plain);
            let whole = whole_buf(t.backend().buffer(), w, h);
            assert!(
                whole.contains("Last Activity"),
                "the Last Activity header shows at {w}: {whole:?}",
            );
            assert!(
                group_row(&t, w).contains("1m"),
                "the group Liveness age shows at {w}: {:?}",
                group_row(&t, w),
            );
            // The group row still aligns: icon, name, and a member connector all render.
            assert!(
                whole.contains("📜"),
                "the group icon renders at {w}: {whole:?}"
            );
            assert!(
                whole.contains("web.conf"),
                "the group name renders at {w}: {whole:?}"
            );
            assert!(
                whole.contains("├─ 🔹") || whole.contains("└─ 🔹"),
                "a member connector renders at {w}: {whole:?}",
            );
        }
    }

    #[test]
    fn footer_never_swallows_the_list() {
        // AC "guard the pathological case": on a tiny terminal the hotkeys are hidden and the
        // table keeps its floor — the list does not vanish.
        use crate::layout::list_view;
        let (w, h) = (20u16, 8u16);
        let m = idle_service_model();
        let view = list_view(&m, m.started, stock());
        assert!(
            legend::wrap_hints(&view.footer, w as usize).len()
                > (h - TITLE_ROWS - FOOTER_BODY_FLOOR) as usize,
            "the legend would wrap past the cap here",
        );
        assert_eq!(
            footer_rows(&view.footer, w, h),
            legend::hidden_rows(&view.footer).expect("the list footer is categorised"),
            "the footer hides its hotkeys rather than eating the body",
        );
        assert!(
            footer_rows(&view.footer, w, h).len() <= (h - TITLE_ROWS - FOOTER_BODY_FLOOR) as usize,
            "and stays inside the body floor",
        );
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let whole = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            whole.contains("svc"),
            "the table still shows its service row — the list did not vanish: {whole:?}",
        );
    }

    #[test]
    fn split_footer_wraps_at_eighty_columns() {
        // AC "applies to the run view": the log-focus split footer wraps at 80 cols with
        // `q quit` still visible on some row (the wrap keeps every `keys label` hint intact).
        let (w, h) = (80u16, 24u16);
        let footer = treeview::split_footer(Pane::Log, true, None, stock());
        let rows = footer_rows(&footer, w, h);
        assert!(
            rows.len() >= 2,
            "the run-view footer wraps at 80 cols: {rows:?}"
        );
        let text = rows
            .iter()
            .map(|r| crate::legend::render_text(r))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("q quit"),
            "wrapped footer keeps q quit: {text}"
        );
    }

    #[test]
    fn info_footer_wraps_when_narrow() {
        // AC "applies to info": a width that overflows the info legend wraps it to two rows,
        // both `back` and `quit` staying visible.
        use ratatui::backend::TestBackend;
        let view = InfoView {
            title: "afkd › svc · idle".to_string(),
            about: None,
            sections: vec![crate::infoview::Section {
                header: "Identity".to_string(),
                rows: vec![InfoRow::Field(("state".to_string(), "idle".to_string()))],
            }],
            state_badge: Badge::Idle,
            footer: vec![
                Hint::key("i/Esc", "back"),
                Hint::key("?", "help"),
                Hint::key("q", "quit"),
            ],
        };
        let (w, h) = (16u16, 12u16);
        assert!(
            footer_rows(&view.footer, w, h).len() > 1,
            "the info footer wraps at 16 cols",
        );
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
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
    fn row_style_bars_selected_and_leaves_unselected_plain() {
        // Unselected → plain `Style::default()` (both color values): no DIM, no BOLD, no fg,
        // no bg — the board returns to full brightness now that the bar carries selection.
        for palette in [Palette::Plain, Palette::Ansi] {
            let unsel = row_style(false, palette);
            assert_eq!(unsel, Style::default(), "unselected is plain");
        }

        // Selected + color → a background bar (`SELECTION_BG`) + BOLD (the theme-independent
        // second cue), no forced fg, no DIM — the status tint survives on top.
        let sel = row_style(true, Palette::Ansi);
        assert_eq!(sel.bg, Some(SELECTION_BG), "selected carries the bar bg");
        assert_eq!(sel.fg, None, "selected forces no fg (status tint survives)");
        assert!(
            sel.add_modifier.contains(Modifier::BOLD),
            "selected bolds as the palette-independent second cue"
        );
        assert!(!sel.add_modifier.contains(Modifier::DIM));

        // Selected + NO_COLOR → REVERSED (no palette to fill), still no bg, no fg.
        let sel_plain = row_style(true, Palette::Plain);
        assert!(
            sel_plain.add_modifier.contains(Modifier::REVERSED),
            "NO_COLOR selection reverses"
        );
        assert_eq!(sel_plain.bg, None, "NO_COLOR selection sets no bg");
        assert_eq!(sel_plain.fg, None);
    }

    #[test]
    fn recede_style_dims_both_columns() {
        // The ONE shared recede style backs both the `Last Activity`
        // stale dim and the `Next` far dim — a `DarkGray` fg + `Modifier::DIM` when receded and
        // plain otherwise, the "assert the style differs" leg at the paint boundary. The fg + DIM
        // are complementary: with color the fg mutes, and under `NO_COLOR` (fg dropped) the DIM
        // alone still separates receded from full-weight.
        let off_bar = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM);
        let receded = recede_style(true, false, Palette::Ansi);
        assert_eq!(
            receded, off_bar,
            "an unselected receded cell is exactly DarkGray + DIM"
        );
        // Selection-aware leg: on the color selection bar the `DarkGray` would sink into
        // `SELECTION_BG` and the row's BOLD would union over the DIM, so the cell drops its own
        // fg (inherits the row's) and removes the BOLD — DIM alone carries the mute.
        let on_bar = recede_style(true, true, Palette::Ansi);
        assert_eq!(
            on_bar.fg, None,
            "a receded cell on the bar sets no fg of its own (nothing sinks into the blue)"
        );
        assert!(
            on_bar.add_modifier.contains(Modifier::DIM),
            "the recede is still carried by DIM on the bar"
        );
        assert!(
            on_bar.sub_modifier.contains(Modifier::BOLD),
            "the row's BOLD is cancelled for this cell so the recede is not defeated"
        );
        // NO_COLOR is selection-blind: the selection is `REVERSED` (no bar, no BOLD), so both
        // selection states keep today's DarkGray + DIM byte-for-byte.
        assert_eq!(recede_style(true, true, Palette::Plain), off_bar);
        assert_eq!(recede_style(true, false, Palette::Plain), off_bar);
        // A full-weight cell is untouched everywhere — no selection/color combination styles it.
        for selected in [false, true] {
            for palette in [Palette::Plain, Palette::Ansi] {
                assert_eq!(
                    recede_style(false, selected, palette),
                    Style::default(),
                    "a full-weight cell keeps the base"
                );
                assert!(
                    recede_style(true, selected, palette) != recede_style(false, selected, palette),
                    "the two states render differently"
                );
                // NO_COLOR leg: with the fg ignored, the DIM modifier alone still separates the
                // two — full-weight carries no DIM, so the recede survives a gone palette.
                assert!(
                    recede_style(true, selected, palette)
                        .add_modifier
                        .contains(Modifier::DIM),
                    "receded still differs from full-weight via DIM when the fg is dropped"
                );
            }
        }
        // The cross-column parity (a stale `Last Activity` and a far `Next` resolve to the same
        // look) is proven at the paint boundary by `a_stale_activity_and_a_far_next_render_the_
        // same_recede`, which reads the two real cells — asserting it here as
        // `recede_style(…) == recede_style(…)` would only compare a call to itself.
    }

    #[test]
    fn peek_line_style_italicizes_only_the_empty_placeholder() {
        // A peek row is always DIM (never selected); the `empty` placeholder adds ITALIC so it
        // reads as an absence, a real activity line does not. The distinction is a modifier, so
        // it holds with color on or off. Under color the recede also takes the fg rung — the
        // *same* one `recede_style` gives the `Liveness`/`Next` columns off the bar, asserted
        // against that helper's own output (one knob for the shade, not a second literal).
        for palette in [Palette::Plain, Palette::Ansi] {
            let empty = peek_line_style(true, palette);
            assert!(
                empty.add_modifier.contains(Modifier::DIM),
                "the empty peek stays dim"
            );
            assert!(
                empty.add_modifier.contains(Modifier::ITALIC),
                "the empty placeholder italicizes as an absence"
            );

            let line = peek_line_style(false, palette);
            assert!(
                line.add_modifier.contains(Modifier::DIM),
                "a real activity line stays dim"
            );
            assert!(
                !line.add_modifier.contains(Modifier::ITALIC),
                "a real activity line is not italic"
            );

            // The fg leg, mirroring `recede_style_dims_both_columns`: under color the body
            // recedes exactly like an off-bar receded cell; under `NO_COLOR` it is bare DIM,
            // byte-for-byte today's style (no fg at all).
            let expected = if palette.on() {
                recede_style(true, false, Palette::Ansi)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            };
            assert_eq!(
                line, expected,
                "a peek body recedes on the shared ladder (palette={palette:?})"
            );
            assert_eq!(
                empty,
                expected.add_modifier(Modifier::ITALIC),
                "the placeholder is that recede plus ITALIC (palette={palette:?})"
            );
            assert_eq!(
                line.fg,
                palette.hue(Hue::Muted),
                "the peek body takes the recede's fg under palette and none under NO_COLOR"
            );
        }
    }

    #[test]
    fn row_line_style_tints_stopped_but_leaves_crashed_neutral_and_preserves_selection() {
        // The whole-row recede composes over `row_style`: under color only `stopped` sets the
        // row fg (dark-gray de-emphasis) — plus the `DIM` that puts the whole line at its own
        // badge's weight. `crashed` is an alarm and stays neutral — its red lives in the badge
        // cell, not the whole line — as do idle and the live/transitional states: the "don't
        // paint everything" assumption.
        let unsel_stopped = row_line_style(Badge::Stopped, false, Palette::Ansi);
        assert_eq!(unsel_stopped.fg, Some(Color::DarkGray));
        assert!(
            unsel_stopped.add_modifier.contains(Modifier::DIM),
            "the unselected stopped line recedes at its badge's weight, dim included"
        );
        for neutral in [
            Badge::Crashed,
            Badge::Starting,
            Badge::Busy,
            Badge::Stopping,
        ] {
            assert_eq!(
                row_line_style(neutral, false, Palette::Ansi).fg,
                None,
                "crashed and the live/transitional states carry no whole-row tint"
            );
        }

        // The crash alarm did not vanish — it moved to the `state` badge cell, which stays
        // red+bold (`badge_style`), so a crashed service still stands out where the eye lands.
        let crash_badge = badge_style(Badge::Crashed, false, Palette::Ansi);
        assert_eq!(crash_badge.fg, Some(Color::Red));
        assert!(crash_badge.add_modifier.contains(Modifier::BOLD));

        // Selection stays distinct on the now-neutral crashed row: the background **bar** +
        // BOLD carry it, independent of the fg — and crucially the fg stays unmasked. A selected
        // crashed row takes the `SELECTION_BG` bar + BOLD with **no** forced fg (the old scheme
        // flattened it to White); an unselected one is plain (no DIM) with no fg.
        let sel_crashed = row_line_style(Badge::Crashed, true, Palette::Ansi);
        assert_eq!(sel_crashed.bg, Some(SELECTION_BG));
        assert_eq!(
            sel_crashed.fg, None,
            "the bar leaves the crashed fg unmasked"
        );
        assert!(
            sel_crashed.add_modifier.contains(Modifier::BOLD),
            "the selected crashed row bolds as the second cue"
        );
        let unsel_crashed = row_line_style(Badge::Crashed, false, Palette::Ansi);
        assert_eq!(
            unsel_crashed,
            Style::default(),
            "unselected crashed is plain"
        );

        // A selected **stopped** row **lifts** the recede instead of riding the bar with it:
        // `DarkGray` sinks into `SELECTION_BG` (the steel-blue `Indexed(24)`) and the dim on top
        // of it is worse still, so the row the operator is *on* trades the cue for legibility —
        // it is styled exactly like a selected idle one, and still says "off" by shape (the
        // `□ Stopped` word, the ▪️ icon, the blank `Next Run`).
        let sel_stopped = row_line_style(Badge::Stopped, true, Palette::Ansi);
        assert_eq!(sel_stopped.bg, Some(SELECTION_BG));
        assert_eq!(
            sel_stopped.fg, None,
            "no gray lands on the bar: the selected stopped row drops the tint"
        );
        assert!(
            !sel_stopped.add_modifier.contains(Modifier::DIM),
            "and drops the dim with it — legibility on the bar beats the recede"
        );
        assert!(
            sel_stopped.add_modifier.contains(Modifier::BOLD),
            "the lifted row still reads as selected: bar + bold"
        );
        assert_eq!(
            sel_stopped,
            row_line_style(Badge::Idle, true, Palette::Ansi),
            "a selected stopped row is styled exactly like a selected idle one"
        );

        // A **receded** cell on a selected row (recede_style patched over the row's bar+BOLD):
        // it keeps the bar but sets **no** fg — a `DarkGray` would sink into the blue — and the
        // row's BOLD is cancelled, so `DIM` alone mutes it and it reads quieter than its
        // full-weight (bold) neighbours on the same bar.
        let receded_selected = row_line_style(Badge::Idle, true, Palette::Ansi)
            .patch(recede_style(true, true, Palette::Ansi));
        assert_eq!(receded_selected.bg, Some(SELECTION_BG));
        assert_eq!(
            receded_selected.fg, None,
            "nothing sinks into the bar: the receded cell inherits the row's fg"
        );
        assert!(
            receded_selected.add_modifier.contains(Modifier::DIM),
            "the recede survives on a selected row"
        );
        assert!(
            !receded_selected.add_modifier.contains(Modifier::BOLD),
            "the row's BOLD is dropped so the recede is not defeated"
        );

        // Its unselected twin, side by side: no bar, and the recede is carried the old way —
        // `DarkGray` fg + DIM, unchanged by this scheme.
        let receded_unselected = row_line_style(Badge::Idle, false, Palette::Ansi)
            .patch(recede_style(true, false, Palette::Ansi));
        assert_eq!(receded_unselected.bg, None);
        assert_eq!(receded_unselected.fg, Some(Color::DarkGray));
        assert!(receded_unselected.add_modifier.contains(Modifier::DIM));

        // An idle row: selected takes the bar with no fg, unselected adds no fg.
        assert_eq!(
            row_line_style(Badge::Idle, true, Palette::Ansi).bg,
            Some(SELECTION_BG)
        );
        assert_eq!(row_line_style(Badge::Idle, true, Palette::Ansi).fg, None);
        assert_eq!(row_line_style(Badge::Idle, false, Palette::Ansi).fg, None);

        // NO_COLOR equivalence: for every badge but `Stopped`, and either selection, the row
        // line style is exactly `row_style` — the hue is color-only, so the no-color render is
        // unchanged.
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Busy,
            Badge::Queued,
            Badge::Checking,
            Badge::Stopping,
            Badge::Crashed,
        ] {
            for selected in [false, true] {
                assert_eq!(
                    row_line_style(badge, selected, Palette::Plain),
                    row_style(selected, Palette::Plain),
                    "NO_COLOR carries no whole-row tint"
                );
            }
        }
        // `Stopped` is the one arm lifted out of that loop: its recede rides the `DIM`, an SGR
        // attribute rather than a colour, so it is the one weight cue left where there is no
        // palette (a stopped row is otherwise byte-identical to an idle one but for its badge
        // cell and its ▪️ icon). Selected, it lifts here exactly as it does under colour.
        assert_eq!(
            row_line_style(Badge::Stopped, false, Palette::Plain),
            row_style(false, Palette::Plain).add_modifier(Modifier::DIM),
            "NO_COLOR still carries the stopped recede, as a dim with no fg"
        );
        assert_eq!(
            row_line_style(Badge::Stopped, false, Palette::Plain).fg,
            None,
            "and no fg sneaks in with the palette off"
        );
        assert_eq!(
            row_line_style(Badge::Stopped, true, Palette::Plain),
            row_style(true, Palette::Plain),
            "a selected stopped row lifts under NO_COLOR too — REVERSED + DIM is as unreadable \
             as gray on the bar"
        );
    }

    #[test]
    fn liveness_cell_fits_its_column() {
        use crate::layout::liveness_cell;
        use unicode_width::UnicodeWidthStr;

        // A fixed-`Length` `Table` cell truncates without an ellipsis, so every value the
        // `Last Activity` column can render must fit LIVENESS_COL_WIDTH, or a long-idle row
        // silently clips (ADR-0030). The run elapsed moved onto the `▶ Busy` badge
        // ([`state_cell_fits_its_column`]), so the widest cell here is now just the bare age
        // `{age}` — and the `"Last Activity"` header is wider still, so it sets the floor.
        // The width is format-**derived** (the 3-digit-day ceiling), so drive `liveness_cell` at
        // every unit band and pin the real worst case, not a hand-typed string.
        let now = Instant::now();
        // Each unit boundary plus the 3-digit-day upper bound the width reserves for.
        let bounds = [
            0u64,
            59,
            60,
            59 * 60,
            3600,
            23 * 3600,
            86_400,
            365 * 86_400 + 23 * 3600,
        ];
        for &a in &bounds {
            // Age-only, in-flight or idle alike — the cell is a bare `{age}` at every band (an
            // open leaf instead reads `now`, 3 chars, which trivially fits).
            for in_flight in [None, Some(now)] {
                let cell =
                    liveness_cell(in_flight, Some(now), false, now + Duration::from_secs(a)).text;
                assert!(
                    UnicodeWidthStr::width(cell.as_str()) as u16 <= LIVENESS_COL_WIDTH,
                    "the Last Activity cell {cell:?} must fit LIVENESS_COL_WIDTH ({LIVENESS_COL_WIDTH})",
                );
            }
        }
        // The `Last Activity` header must itself fit the column (it is the floor now, ≥ any
        // value), or the title clips instead of the values.
        assert!(
            Column::Liveness.label().chars().count() as u16 <= LIVENESS_COL_WIDTH,
            "the {:?} header must fit LIVENESS_COL_WIDTH ({LIVENESS_COL_WIDTH})",
            Column::Liveness.label(),
        );
    }

    #[test]
    fn state_cell_fits_its_column() {
        use crate::layout::format_elapsed;
        use unicode_width::UnicodeWidthStr;

        // A fixed-`Length` `Table` cell truncates without an ellipsis, so every `State` cell —
        // the bare badge labels *and* every `{label} {elapsed}` composite (ADR-0030) — must fit
        // STATE_COL_WIDTH, or a long-running row's badge silently clips. The width is
        // format-**derived** (the 3-digit-day elapsed ceiling), so drive `badge_state_text` (the
        // exact string `badge_cell` paints) with the real formatter at every unit band up to that
        // ceiling and pin the worst case, not a hand-typed string. The composite-bearing badges
        // are Busy (run age) and the dwell-bearing Queued/Checking/Starting/Stopping — the five
        // the layout's elapsed arm walks; the widest is `■ Stopping 365d 23h`, which is what
        // drives the 19-cell reserve (`◎ Checking 365d 23h` **ties** it, so the new state costs
        // the reserve nothing, while `▷ Queued 365d 23h` is 17). This pins
        // the *const*; that the rendered column is actually that wide is the narrow shed's job
        // (`the_visible_set_and_the_service_column_always_fit_the_terminal`) — before it, a
        // 60-col terminal laid `State` out at 13 and cut the badge to `▶ Busy 1m 3`.
        let bounds = [
            0u64,
            59,
            60,
            59 * 60,
            3600,
            23 * 3600,
            86_400,
            365 * 86_400 + 23 * 3600,
        ];
        for badge in [
            Badge::Busy,
            Badge::Starting,
            Badge::Queued,
            Badge::Checking,
            Badge::Stopping,
        ] {
            for &e in &bounds {
                let elapsed = format_elapsed(Duration::from_secs(e));
                let text = badge_state_text(badge, Some(&elapsed));
                assert!(
                    UnicodeWidthStr::width(text.as_str()) as u16 <= STATE_COL_WIDTH,
                    "the {badge:?} State cell {text:?} must fit STATE_COL_WIDTH ({STATE_COL_WIDTH})",
                );
            }
        }
        // Every bare badge label (no elapsed) fits too — the widest is
        // `Starting`/`Stopping`/`Checking`, all 8.
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            let text = badge_state_text(badge, None);
            assert!(
                UnicodeWidthStr::width(text.as_str()) as u16 <= STATE_COL_WIDTH,
                "the bare {badge:?} State cell {text:?} must fit STATE_COL_WIDTH ({STATE_COL_WIDTH})",
            );
        }
        // The `State` header must itself fit the column, or the title clips instead of values.
        assert!(
            Column::State.label().chars().count() as u16 <= STATE_COL_WIDTH,
            "the {:?} header must fit STATE_COL_WIDTH ({STATE_COL_WIDTH})",
            Column::State.label(),
        );
    }

    #[test]
    fn badge_state_text_appends_elapsed_for_any_some() {
        // The `State` cell composition (ADR-0030): given a `Some` elapsed, `badge_state_text`
        // renders `{glyph} {label} {elapsed}` for *any* badge — the gating of *which* badges
        // carry one lives in the layout, not here. The caller feeds a `Some` for a live `▶ Busy`
        // run (run age) and a transitional `Starting`/`Stopping` (dwell time), so the elapsed
        // reads next to the state word, not in the far-right cell.
        assert_eq!(
            badge_state_text(Badge::Busy, Some("3m 45s")),
            "▶ Busy 3m 45s",
            "a live Busy run carries its run elapsed on the badge"
        );
        assert_eq!(
            badge_state_text(Badge::Stopping, Some("8m")),
            "■ Stopping 8m",
            "a draining Stopping carries its dwell time on the badge"
        );
        assert_eq!(
            badge_state_text(Badge::Starting, Some("1m 2s")),
            "◌ Starting 1m 2s",
            "an arming Starting carries its dwell time on the badge"
        );
        // A `None` elapsed renders the bare `{glyph} {label}` for every badge.
        assert_eq!(badge_state_text(Badge::Busy, None), "▶ Busy");
        assert_eq!(badge_state_text(Badge::Stopping, None), "■ Stopping");
        assert_eq!(badge_state_text(Badge::Starting, None), "◌ Starting");
        assert_eq!(badge_state_text(Badge::Idle, None), "● Idle");
        assert_eq!(badge_state_text(Badge::Crashed, None), "✕ Crashed");
    }

    #[test]
    fn a_busy_row_shows_its_run_elapsed_on_the_badge_not_the_age_cell() {
        // End-to-end through the real list render (ADR-0030): a busy service running 5m 25s,
        // last silent 3m 45s, shows `Busy 5m 25s` in the `State` column and a bare `3m 45s` in
        // `Last Activity` — the run elapsed rides the badge, the age cell carries one number.
        // The lowercase `busy` composite is gone from the row. The age is read out of its own
        // column, not off the whole buffer: both numbers are bare two-unit tokens now, so only
        // the column says which cell one came from.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since = Some(m.started); // run started at t0
        m.cards[0].last_activity_at = Some(m.started + Duration::from_secs(100)); // last output 100s in
        let now = m.started + Duration::from_secs(325); // 5m 25s elapsed, 3m 45s since output
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let text = whole_buf(buf, w, h);
        assert!(
            text.contains("Busy 5m 25s"),
            "the run elapsed rides the ▶ Busy badge in the State column: {text:?}"
        );
        assert_eq!(
            column_cell(buf, w, h, "Last Activity", "svc").as_deref(),
            Some("3m 45s"),
            "the Last Activity cell shows the bare silence age: {text:?}"
        );
        // The composite is gone from the board: the only lowercase `busy ` left on screen is
        // the footer's own `b busy ○` lens cell, which is a key hint and not an elapsed.
        assert_eq!(
            text.matches("busy ").count(),
            1,
            "the lowercase `busy …` composite is gone from the age cell, leaving only the \
             footer's lens cell: {text:?}"
        );
    }

    #[test]
    fn transitional_rows_show_a_yellow_dwell_elapsed_in_the_state_cell() {
        // End-to-end through the real list render: two transitional services in one
        // frame — `arming` in `Starting` for 1m 2s, `draining` in `Stopping` for 3m 5s (a wedged
        // drain worth watching). Each `State` cell shows `{label} {elapsed}` painted Yellow
        // (transitional/caution), distinct from a Busy cyan. Realistic dwell times across the
        // minute boundary, both bands, in the same colored frame.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("arming", "manual", false),
                CardModel::seed("draining", "manual", false),
            ],
        );
        let (w, h) = (120u16, 12u16);
        let now = m.started + Duration::from_secs(10 * 60);
        m.cards[0].badge = Badge::Starting;
        m.cards[0].state_entered_at = Some(now - Duration::from_secs(62)); // 1m 2s arming
        m.cards[1].badge = Badge::Stopping;
        m.cards[1].state_entered_at = Some(now - Duration::from_secs(3 * 60 + 5)); // 3m 5s draining
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();

        for (name, want, glyph) in [
            ("arming", "◌ Starting 1m 2s", "◌"),
            ("draining", "■ Stopping 3m 5s", "■"),
        ] {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(name))
                .unwrap_or_else(|| panic!("the {name} row renders"));
            let row = row_text(buf, y, w);
            assert!(
                row.contains(want),
                "the {name} State cell shows the dwell composite {want:?}: {row:?}"
            );
            // The whole badge (glyph + label + elapsed) is Yellow. Probe the glyph cell, which
            // starts the styled `State` cell.
            let gx = text_col(buf, y, w, glyph).unwrap_or_else(|| panic!("the {name} glyph"));
            assert_eq!(
                cell_fg(buf, gx, y),
                Some(Color::Yellow),
                "the {name} transitional badge is Yellow: {row:?}"
            );
        }
    }

    #[test]
    fn a_stale_activity_cell_recedes_while_a_fresh_one_keeps_full_weight() {
        // Two services in one frame —
        // `printouts` last active 27s ago (fresh) and `nightly` last active 37m ago (stale). The
        // stale row's `Last Activity` cell renders muted (DarkGray fg + DIM, recedes); the fresh
        // one renders plain (full weight, default fg), in the *same* frame. Color on, so the
        // DarkGray mute is the emphasis and stays in the `Stopped`-badge muted vocabulary. A
        // realistic mixed frame (both text bands), not a single placeholder.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("printouts", "manual", false),
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for c in &mut m.cards {
            c.badge = Badge::Idle;
        }
        let (w, h) = (120u16, 12u16);
        let now = m.started + Duration::from_secs(37 * 60);
        m.cards[0].last_activity_at = Some(now - Duration::from_secs(27)); // 27s ago — fresh
        m.cards[1].last_activity_at = Some(m.started); // 37m ago — stale
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();

        let fresh_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("printouts"))
            .expect("the fresh service row renders");
        let stale_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly"))
            .expect("the stale service row renders");
        let fresh_x = text_col(buf, fresh_y, w, "27s").expect("the 27s age on the fresh row");
        let stale_x = text_col(buf, stale_y, w, "37m").expect("the 37m age on the stale row");
        assert!(
            cell_mod(buf, stale_x, stale_y).contains(Modifier::DIM),
            "the stale 37m cell recedes (DIM): {:?}",
            row_text(buf, stale_y, w)
        );
        assert_eq!(
            cell_fg(buf, stale_x, stale_y),
            Some(Color::DarkGray),
            "the stale 37m cell mutes to DarkGray: {:?}",
            row_text(buf, stale_y, w)
        );
        assert!(
            !cell_mod(buf, fresh_x, fresh_y).contains(Modifier::DIM),
            "the fresh 27s cell keeps the full-weight base (no DIM): {:?}",
            row_text(buf, fresh_y, w)
        );
        assert_ne!(
            cell_fg(buf, fresh_x, fresh_y),
            Some(Color::DarkGray),
            "the fresh 27s cell keeps its default fg, not the muted DarkGray: {:?}",
            row_text(buf, fresh_y, w)
        );
    }

    #[test]
    fn a_far_next_cell_recedes_while_a_soon_one_keeps_full_weight() {
        // Two Idle services in one frame — `soon`
        // due in 45s and `nightly` due in 59m. The far row's `Next` cell renders muted
        // (DarkGray fg + DIM, recedes); the soon one renders plain (full weight, default fg), in
        // the *same* frame. Color on, so the DarkGray mute is the emphasis. A realistic mixed
        // frame (both countdown bands), not a single placeholder.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("soon", "interval 1m", false),
                CardModel::seed("nightly", "interval 1h", false),
            ],
        );
        for c in &mut m.cards {
            c.badge = Badge::Idle;
        }
        let (w, h) = (120u16, 12u16);
        let now = m.started;
        m.cards[0].next_run_at = Some(now + Duration::from_secs(45)); // 45s out — soon
        m.cards[1].next_run_at = Some(now + Duration::from_secs(59 * 60)); // 59m out — far
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();

        let soon_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("soon"))
            .expect("the soon service row renders");
        let far_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly"))
            .expect("the far service row renders");
        let soon_x = text_col(buf, soon_y, w, "45s").expect("the 45s countdown on the soon row");
        let far_x = text_col(buf, far_y, w, "59m").expect("the 59m countdown on the far row");
        assert!(
            cell_mod(buf, far_x, far_y).contains(Modifier::DIM),
            "the far 59m cell recedes (DIM): {:?}",
            row_text(buf, far_y, w)
        );
        assert_eq!(
            cell_fg(buf, far_x, far_y),
            Some(Color::DarkGray),
            "the far 59m cell mutes to DarkGray: {:?}",
            row_text(buf, far_y, w)
        );
        assert!(
            !cell_mod(buf, soon_x, soon_y).contains(Modifier::DIM),
            "the soon 45s cell keeps the full-weight base (no DIM): {:?}",
            row_text(buf, soon_y, w)
        );
        assert_ne!(
            cell_fg(buf, soon_x, soon_y),
            Some(Color::DarkGray),
            "the soon 45s cell keeps its default fg, not the muted DarkGray: {:?}",
            row_text(buf, soon_y, w)
        );
    }

    #[test]
    fn a_stale_activity_and_a_far_next_render_the_same_recede() {
        // Asserted over one realistic fixture (both bands live on the same frame), reading the
        // two cells' painted attributes, not two hand-written styles. The receded service sits at
        // index 1 so it is *not* the cursor's row; the selected-row parity is its own test
        // (`a_selected_receded_cell_stays_legible_on_the_selection_bar`).
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("printouts", "webhook", false),
                CardModel::seed("nightly", "interval 1h", false),
            ],
        );
        for c in &mut m.cards {
            c.badge = Badge::Idle;
        }
        let (w, h) = (120u16, 12u16);
        let now = m.started + Duration::from_secs(37 * 60);
        m.cards[1].last_activity_at = Some(m.started); // 37m ago — stale Last Activity
        m.cards[1].next_run_at = Some(now + Duration::from_secs(59 * 60)); // 59m out — far Next
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();

        let y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly"))
            .expect("the service row renders");
        let liveness_x = text_col(buf, y, w, "37m").expect("the 37m age cell");
        let next_x = text_col(buf, y, w, "59m").expect("the 59m countdown cell");
        assert_eq!(
            cell_fg(buf, liveness_x, y),
            cell_fg(buf, next_x, y),
            "both receded columns paint the same fg: {:?}",
            row_text(buf, y, w)
        );
        assert_eq!(
            cell_mod(buf, liveness_x, y).contains(Modifier::DIM),
            cell_mod(buf, next_x, y).contains(Modifier::DIM),
            "both receded columns carry the same DIM: {:?}",
            row_text(buf, y, w)
        );
        // And it is genuinely the receded look, not two coincidentally-plain cells.
        assert_eq!(cell_fg(buf, next_x, y), Some(Color::DarkGray));
        assert!(cell_mod(buf, next_x, y).contains(Modifier::DIM));
    }

    #[test]
    fn a_selected_receded_cell_stays_legible_on_the_selection_bar() {
        // A `DarkGray` recede sank into the
        // steel-blue `SELECTION_BG` (and the row's BOLD unioned over its DIM), so on the *selected*
        // row a receded cell drops the fg and the bold and mutes by DIM alone. One realistic mixed
        // frame: two Idle services, both stale **and** far, at distinct magnitudes per row (the
        // card's own `20m 43s` age + a 59m `Next` on the selected row, an hour-band `1h 5m` +
        // `2h` on the unselected one) so every needle resolves unambiguously, with a non-ASCII and
        // a long name so the columns are measured against realistic widths, not `foo`.
        use crate::model::{CardModel, DashboardModel};
        fn model() -> DashboardModel {
            let mut m = DashboardModel::seed(
                "lunchbox-promo.conf",
                Instant::now(),
                vec![
                    CardModel::seed("stäubchen-north", "webhook", false),
                    CardModel::seed("nightly-backup-and-report-rotation", "manual", false),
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
        let now = m.started + Duration::from_secs(2 * 3600);
        m.cards[0].last_activity_at = Some(now - Duration::from_secs(20 * 60 + 43)); // 20m 43s ago
        m.cards[0].next_run_at = Some(now + Duration::from_secs(59 * 60)); // 59m out — far
        m.cards[1].last_activity_at = Some(now - Duration::from_secs(65 * 60)); // 1h 5m ago
        m.cards[1].next_run_at = Some(now + Duration::from_secs(2 * 3600)); // 2h out — far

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

        // The unselected row's receded cells are unchanged — DarkGray +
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

        // Under NO_COLOR the selection is REVERSED (no bar, no BOLD), so the recede is
        // selection-blind — the selected row's cells keep today's DarkGray + DIM.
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
    fn next_cell_fits_its_column() {
        use crate::layout::format_elapsed;
        use unicode_width::UnicodeWidthStr;

        // A fixed-`Length` `Table` cell truncates without an ellipsis, so every value the
        // `Next` countdown can render — the bare two-unit token, poller and scheduler alike —
        // must fit NEXT_COL_WIDTH, or a ticking countdown silently clips (the whole failure
        // mode of the column, ADR-0070). The width is format-**derived**, so it reads the one
        // shared formatter the cell itself renders through. Cover the widest value in every
        // tier (each unit's boundary *and* its ceiling, where the low component is widest)
        // plus a long-interval upper bound.
        let bounds = [
            0u64,
            59,
            60,
            100,
            59 * 60 + 59,
            3600,
            23 * 3600 + 59 * 60,
            86_400,
            365 * 86_400 + 23 * 3600,
        ];
        let widest = bounds
            .into_iter()
            .map(|secs| {
                let bare = format_elapsed(Duration::from_secs(secs));
                let w = UnicodeWidthStr::width(bare.as_str()) as u16;
                assert!(
                    w <= NEXT_COL_WIDTH,
                    "the bare Next cell {bare:?} must fit NEXT_COL_WIDTH ({NEXT_COL_WIDTH})",
                );
                w
            })
            .max()
            .expect("the bounds corpus is non-empty");
        // The reserve is exactly saturated by `365d 23h` (8) — no dead cells held off the
        // content-fit `Service` column, and any future shape that grows the token by one cell
        // trips here rather than clipping in silence.
        assert_eq!(
            widest, NEXT_COL_WIDTH,
            "the widest Next countdown must saturate NEXT_COL_WIDTH exactly",
        );
        // The `Next` header must itself fit, or the title clips instead of the values.
        assert!(
            Column::Next.label().chars().count() as u16 <= NEXT_COL_WIDTH,
            "the {:?} header must fit NEXT_COL_WIDTH ({NEXT_COL_WIDTH})",
            Column::Next.label(),
        );
    }

    #[test]
    fn trigger_cell_fits_its_column() {
        use unicode_width::UnicodeWidthStr;

        // The `Trigger` cell is the app's described cadence, so unlike its three siblings the
        // width is **vocabulary**-derived, not format-derived — and the vocabulary lives one
        // crate up, where the label is computed (the DAG runs `afkd-app → afkd-tui`, so this
        // guard cannot call it). The split: the app's own
        // `trigger_label_names_every_registered_kind` imports TRIGGER_COL_WIDTH and proves no
        // label in the vocabulary exceeds it; this side pins the reserve itself — that it is
        // exactly saturated by the widest label that vocabulary emits, so no dead cells are
        // held off the content-fit `Service` column and a future label one cell wider (a
        // longer vendor noun, a five-character time) fails the app-side half rather than
        // eliding in silence.
        let widest = "Monthly at 09:15";
        assert_eq!(
            UnicodeWidthStr::width(widest) as u16,
            TRIGGER_COL_WIDTH,
            "the widest trigger label {widest:?} must saturate TRIGGER_COL_WIDTH exactly",
        );
        // The `Trigger` header must itself fit, or the title clips instead of the values.
        assert!(
            Column::Trigger.label().chars().count() as u16 <= TRIGGER_COL_WIDTH,
            "the {:?} header must fit TRIGGER_COL_WIDTH ({TRIGGER_COL_WIDTH})",
            Column::Trigger.label(),
        );
    }

    #[test]
    fn over_long_trigger_label_elides_in_its_column() {
        use crate::model::{CardModel, DashboardModel};

        // A cadence is echoed verbatim from config, so a jittered `every 100ms..500ms` builds
        // an 18-cell label the app has no way to bound — it never learns the column's width.
        // Painted through a bare `Constraint::Length` that clipped to `Every 100ms..50` and
        // said nothing; it must now end in `…`, which does. Elision *inside* a token is fine
        // — the marker is what the AC is about, not the cut point.
        let now = Instant::now();
        let m = DashboardModel::seed(
            "jitter.conf",
            now,
            vec![
                CardModel::seed("weather::keep_alive", "Every 100ms..500ms", false),
                // Exactly at the budget: the boundary must render whole, with no `…`.
                CardModel::seed("lunchbox::announcer", "Monthly at 09:15", false),
            ],
        );
        // The stretch floor: the narrowest terminal that shows all five columns, and the last
        // one at which the `Trigger` column is its bare `TRIGGER_COL_WIDTH` reserve — so this is
        // the elision's own boundary. `the_trigger_cell_elides_against_its_stretched_width`
        // carries the other side, where the column has grown and the same label renders whole.
        let (w, h) = (stretch_floor(), 12u16);
        let term = render_list_buf_at(&m, now, w, h, Palette::Plain);
        let buf = term.backend().buffer();
        let x = header_x(buf, w, Column::Trigger.label()).expect("the Trigger header");

        let cell_at = |needle: &str| -> String {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(needle))
                .unwrap_or_else(|| panic!("the {needle} row renders"));
            row_text(buf, y, w)
                .chars()
                .skip(x)
                .take(trigger_col_width(w) as usize)
                .collect()
        };

        let over = cell_at("keep_alive");
        assert_eq!(
            over, "Every 100ms..50…",
            "an over-long cadence elides with a trailing … inside its column",
        );
        assert!(
            !row_text(
                buf,
                (0..h)
                    .find(|&y| row_text(buf, y, w).contains("keep_alive"))
                    .expect("the keep_alive row renders"),
                w
            )
            .contains("500ms"),
            "no unmarked remainder survives the elision",
        );
        // The saturating label is the boundary: 16 cells render whole, no ellipsis.
        assert_eq!(cell_at("announcer"), "Monthly at 09:15");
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
        assert!(!no_color_disables(None), "unset → palette on");
        assert!(
            !no_color_disables(Some(OsStr::new(""))),
            "empty → palette on"
        );
        assert!(
            no_color_disables(Some(OsStr::new("1"))),
            "non-empty → palette off"
        );
        assert!(
            no_color_disables(Some(OsStr::new("anything"))),
            "non-empty → palette off"
        );
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> String {
        (0..w)
            .map(|x| buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(""))
            .collect()
    }

    /// The `Table`'s column-header row: the first row of `render_list`'s flexing chunk, i.e.
    /// exactly `y == LIST_TITLE_ROWS` under the list's pinned title band (title · host-load
    /// strip · spacer, ADR-0080). Read **positionally** rather than
    /// by sniffing a row that spells `Service` and `Trigger`: `Trigger` is the **first** column
    /// the ladder sheds, so it is absent below the top rung (90 cols today —
    /// `visible_columns`), and a whole-buffer scan can match a peek rail or a body cell that
    /// carries the same word — the shape of false positive `narrow_render_truncates_no_cell`
    /// once rode on. If the **list's** title band ever changes height again every caller fails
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
    fn body_rows(m: &crate::model::DashboardModel, now: Instant, w: u16, h: u16) -> Vec<String> {
        let view = crate::layout::list_view(m, now, stock());
        let footer_h = footer_rows(&view.footer, w, h).len() as u16;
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
    /// in the `State` cell, so a whole-buffer `contains` can no longer say which cell a token
    /// came from — the column can. The label's own width *is* the column width for both users
    /// (`"Last Activity"` = 13 = [`LIVENESS_COL_WIDTH`], `"Next Run"` = 8 = [`NEXT_COL_WIDTH`]),
    /// so nothing here has to restate a const. Reads per-cell symbols, not the joined row text:
    /// a wide `🔷` in the `Service` cell would defeat char-index slicing.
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
        Some(column_slice(buf, w, x, width, y).trim().to_string())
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

    fn header_row(m: &crate::model::DashboardModel, w: u16) -> String {
        let terminal = render_list_buf(m, w, 24, Palette::Plain);
        header_line(terminal.backend().buffer(), w)
    }

    #[test]
    fn the_full_column_set_first_fits_at_the_derived_threshold() {
        // Every rung is
        // **computed** from the column widths + `SERVICE_COL_WANT` via `column_reserve`
        // (`shed_rung`), so widening any column makes this test say the new number instead of a
        // bare set mismatch scattered across the six guards that drive `shed_rung(n)`. 90 is
        // also exactly where the five-column layout stops truncating a real `ns::leaf` name
        // today, so no terminal that renders correctly now changes.
        let reserve = column_reserve(COLUMN_ORDER.into_iter());
        let top = shed_rung(0);
        assert_eq!(
            top, 90,
            "the full set first leaves a {SERVICE_COL_WANT}-cell name its budget at {top} cols \
             (reserve {reserve} + want {SERVICE_COL_WANT})",
        );
        assert_eq!(
            top,
            stretch_floor(),
            "the ladder's top rung is the stretch floor by construction",
        );
        for (shed, want, dropped) in [(1usize, 71u16, "Trigger"), (2, 60, "Next Run")] {
            let reserve = column_reserve(kept_columns(shed));
            assert_eq!(
                shed_rung(shed),
                want,
                "the set without {dropped} first fits at {} cols (reserve {reserve} + want \
                 {SERVICE_COL_WANT})",
                shed_rung(shed),
            );
        }
        assert!(
            visible_columns(top).eq(COLUMN_ORDER),
            "all five columns at the threshold",
        );
        assert_eq!(column_count(top), 5);
        assert_eq!(column_count(200), 5, "and at any width above it");
        // One cell narrower sheds exactly the first rung of the ladder, nothing else.
        assert!(
            visible_columns(top - 1).eq(COLUMN_ORDER.into_iter().filter(|c| *c != Column::Trigger)),
            "one cell below the threshold drops exactly `Trigger`",
        );
    }

    #[test]
    fn the_list_sheds_along_the_ladder() {
        // Both sides of every boundary, each rung *derived* through `shed_rung` rather than
        // written down: the static `Trigger` label goes first, then the `Next Run` countdown,
        // and the `Last Activity` age is the last column the ladder sheds. Pure set *and* the
        // header the table actually draws, so a rung that the arithmetic sheds but the render
        // keeps (or vice versa) fails here.
        use Column::{Liveness, Next, Service, State, Trigger};
        let ladder: [(u16, &[Column]); 7] = [
            (shed_rung(0), &[Service, State, Trigger, Liveness, Next]),
            (shed_rung(0) - 1, &[Service, State, Liveness, Next]),
            (shed_rung(1), &[Service, State, Liveness, Next]),
            (shed_rung(1) - 1, &[Service, State, Liveness]),
            (shed_rung(2), &[Service, State, Liveness]),
            (shed_rung(2) - 1, &[Service, State]),
            (30, &[Service, State]),
        ];
        // The service is `svc`, so no body text can spell a header label by accident.
        let m = one_service_model();
        for (w, want) in ladder {
            assert!(
                visible_columns(w).eq(want.iter().copied()),
                "the visible set at {w} cols is {want:?}, got {:?}",
                visible_columns(w).collect::<Vec<_>>(),
            );
            let header = header_row(&m, w);
            for col in want {
                assert!(
                    header.contains(col.label()),
                    "{:?} renders at {w}: {header:?}",
                    col.label(),
                );
            }
            for col in COLUMN_ORDER.iter().filter(|c| !want.contains(c)) {
                assert!(
                    !header.contains(col.label()),
                    "{:?} is shed at {w}: {header:?}",
                    col.label(),
                );
            }
            // The two accumulators ADR-0030 deleted stay deleted at every rung. (The merged
            // header spells `Last Activity`, so the old standalone `Activity` header survives
            // only as that substring; `Elapsed` is the clean drift witness.)
            for gone in ["Runs", "Errors", "Elapsed"] {
                assert!(
                    !header.contains(gone),
                    "the {gone} column is gone at {w}: {header:?}",
                );
            }
        }

        // No rung can drop the irreducible core — at *any* width, not just the ladder's.
        for w in 1..=200u16 {
            let cols: Vec<Column> = visible_columns(w).collect();
            assert_eq!(
                &cols[..2],
                &[Service, State],
                "Service and State survive {w} cols: {cols:?}",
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
    fn duration_band_model() -> (crate::model::DashboardModel, Instant) {
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("secs", "Every 30s", false),
                CardModel::seed("hourly", "Every 1h", false),
                CardModel::seed("yearly", "Daily at 09:15", false),
                CardModel::seed("fresh", "Every 15s", false),
                CardModel::seed("never", "Every 100ms..500ms", false),
            ],
        );
        // Far enough past the seed instant that a 365-day-old anchor is still a real `Instant`.
        let now = m.started + Duration::from_secs(400 * 86_400);
        let ago = |secs: u64| Some(now - Duration::from_secs(secs));
        let due = |secs: u64| Some(now + Duration::from_secs(secs));
        const YEAR_ISH: u64 = 365 * 86_400 + 23 * 3600;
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
        m.cards[4].in_flight_since = Some(now - Duration::from_secs(90));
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
        // ends on the column's right boundary" — so every cell ending there *is* the card's
        // "each column's cells end on one screen column".
        let (m, now) = duration_band_model();
        let h = 24u16;
        // Every band the ladder has for `Last Activity`, derived through `shed_rung`:
        // `shed_rung(0)` is the top rung (all five columns —
        // `the_full_column_set_first_fits_at_the_derived_threshold`); one cell below it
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

                // The columns that stay **left** are untouched. The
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
                // no chevron column — so does its *content*: the row opens on its status icon
                // (pre-existing geometry, nothing to do with alignment).
                assert!(
                    column_span(buf, w, Column::Service).is_none(),
                    "the content-fit `Service` column reserves no width",
                );
                let row = row_text(buf, y, w);
                let icon = glyph(buf, 0, y);
                assert!(
                    !icon.trim().is_empty(),
                    "a flat Service cell opens on its status icon at column 0, {w} cols: {row:?}",
                );
            }
        }
    }

    #[test]
    fn the_list_header_is_unchanged_by_the_duration_flush() {
        // `"Last Activity"` (13) and `"Next Run"` (8) exactly saturate their columns
        // ([`liveness_cell_fits_its_column`] / [`next_cell_fits_its_column`] pin the widths), so
        // routing the header through `column_alignment` cannot move a glyph — the on-screen
        // change is provably **body**-only. The two literals are captured from the render, never
        // hand-edited; they last moved when the table began to **stretch** above the floor
        // (ADR-0070 §6 as amended), which spent the right-hand dead space on `Service` and
        // `Trigger` — so both rows now end on `"Next Run"`'s last cell instead of on a run of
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
    fn the_run_header_duration_cells_track_the_lists() {
        // The run view's pinned list-row header renders through the *same*
        // `row_cell` and the same `column_constraint` widths, so its age/countdown cells land
        // on the same screen columns as the list body's. One fixture, one predicate, both
        // surfaces — not two hand-written expected strings.
        use crate::layout::{service_row, top_level_lead, NameStyle};
        let h = 24u16;
        let mut m = one_service_model();
        let now = m.started + Duration::from_secs(3600);
        m.cards[0].badge = Badge::Idle;
        m.cards[0].last_activity_at = Some(now - Duration::from_secs(2 * 60 + 5)); // `2m 5s`
        m.cards[0].next_run_at = Some(now + Duration::from_secs(45 * 60 + 30)); // `45m 30s`

        // The row the run view pins: the shared `service_row` seam with an **empty** connector
        // (a header sits at column 0, not under a group).
        let header_row = service_row(&m, &m.cards[0], "", NameStyle::Qualified, now);
        // The row the *list* draws for the same card: `list_view`'s `depth == 0` arm spends the
        // view-keyed `top_level_lead` before the icon — nothing on this flat board, the grouped
        // tree's 2-cell chevron lead-in after a `v`.
        let lead = top_level_lead(&m);
        let list_row = service_row(&m, &m.cards[0], lead, NameStyle::Qualified, now);

        // The stretch floor, then three stretched widths. Above the floor the two surfaces
        // must land on the same columns for a *second* reason — both resolve the widened
        // `Service`/`Trigger` through the one `column_render_width` family — so a header that
        // stretched on its own ladder would show up here as a shifted cell.
        for w in [stretch_floor(), 100, 160, 200] {
            // The premise "the same screen columns" rides on, pinned before anything is compared:
            // the content-fit `Service` column resolves to the same width on both surfaces. Flat,
            // that is by construction (the list row *is* the header row); grouped it would still
            // hold for this fixture, both flooring at `SERVICE_COL_MIN` — the list row's content
            // being 8 (2 lead-in + 2 icon + 1 space + the 3-cell `svc`) against the header's 6 — but
            // a longer name in grouped view puts the two out of phase, and it is this line, naming
            // the reason, that fails then, not an opaque slice mismatch further down.
            assert_eq!(
                service_col_width(service_cell_content_width(&list_row), w),
                service_col_width(service_cell_content_width(&header_row), w),
                "the `svc` fixture floors both surfaces' Service column at SERVICE_COL_MIN \
             ({SERVICE_COL_MIN}): a longer name spends {lead:?} on the list row alone, putting \
             the two out of phase",
            );

            let list = render_list_buf_at(&m, now, w, h, Palette::Plain);
            let list_buf = list.backend().buffer();
            let run = render_header_buf(&header_row, w, Palette::Plain);
            let run_buf = run.backend().buffer();
            let y = (0..h)
                .find(|&y| row_text(list_buf, y, w).contains("svc"))
                .expect("the svc row renders");
            for (col, want) in [(Column::Liveness, "2m 5s"), (Column::Next, "45m 30s")] {
                let (x, width) = column_span(list_buf, w, col)
                    .unwrap_or_else(|| panic!("the full set renders at {w} cols"));
                let from_list = column_slice(list_buf, w, x, width, y);
                let from_run = column_slice(run_buf, w, x, width, 0);
                // Neither surface may pass on a blank: both carry the real token…
                assert_eq!(
                    from_list.trim(),
                    want,
                    "the list's {} cell at {w} cols: {from_list:?}",
                    col.label(),
                );
                // …and the run header paints it on exactly the same cells, padding included.
                assert_eq!(
                    from_run,
                    from_list,
                    "the run header's {} cell lands on the list's own column span (x {x}..{}) at \
                 {w} cols",
                    col.label(),
                    x + width,
                );
            }
        }
    }

    #[test]
    fn the_visible_set_and_the_service_column_always_fit_the_terminal() {
        // At every width the ladder covers, the columns the table actually lays out fit
        // the terminal — ratatui is never over-constrained, so it never has to shrink a
        // `Length` below its named `*_COL_WIDTH`. This is the invariant that makes
        // `service_col_width`'s "reproduces ratatui's own column layout exactly" claim and
        // `state_cell_fits_its_column` true again: before the shed, a 40-col terminal laid
        // `Service` out at 6 while the arithmetic returned 8, and the `State` badge clipped.
        // Read over `column_render_width`, so the `Trigger` column's stretch is charged too —
        // summing the bare `column_reserve` would let a runaway share hide here.
        for w in 30..=200u16 {
            let reserve = column_reserve(visible_columns(w));
            // Empty frame, floor, the assumed want, a long name, an absurd one.
            for content in [0u16, SERVICE_COL_MIN, SERVICE_COL_WANT, 40, 200] {
                let laid: u16 = visible_columns(w)
                    .map(|c| column_render_width(c, content, w))
                    .sum::<u16>()
                    + COLUMN_SPACING * (column_count(w) - 1);
                assert!(
                    laid <= w,
                    "at {w} cols with {content} cells of content: the laid-out {laid} \
                     over-constrains the table",
                );
            }
            // …and that reserve charges every visible column its full named width, so the fit
            // above is a fit at the named widths, not at squeezed ones.
            assert_eq!(
                reserve,
                visible_columns(w).filter_map(column_width).sum::<u16>()
                    + COLUMN_SPACING * (column_count(w) - 1),
                "the reserve at {w} is the named widths plus one gap per adjacent pair",
            );
        }
    }

    #[test]
    fn a_forty_column_terminal_keeps_the_badge_whole_and_widens_the_name() {
        // At 40 cols the ladder has bottomed out at `Service` + `State`, so the badge keeps
        // its full `{label} {elapsed}` composite and the name gets the whole `term_w −
        // reserve` budget. Before the shed this row read `  🔷  h   ▶ Bus`: a 6-cell name stub
        // and a badge cut mid-word, because all five `Length`s were crushed together.
        use crate::model::{Badge, CardModel, DashboardModel};
        const NAME: &str = "lunchbox::digest"; // a real 16-cell `ns::leaf`
        let (w, h) = (40u16, 24u16);
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(NAME, "interval·30m", false)],
        );
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since = Some(m.started);
        let now = m.started + Duration::from_secs(95); // a 1m 35s run

        let body = body_rows(&m, now, w, h).join("\n");
        assert!(
            body.contains("▶ Busy 1m 35s"),
            "the badge composite renders whole at {w} cols: {body:?}",
        );

        // The `Service` column is exactly the budget the two-column rung leaves — `State`
        // begins one gap past it — so the name is capped by `avail`, not by a crushed layout.
        let avail = w - column_reserve(visible_columns(w));
        assert_eq!(
            avail, 18,
            "the two-column rung leaves {avail} cells for the name"
        );
        let terminal = render_list_buf_at(&m, now, w, h, Palette::Plain);
        assert_eq!(
            header_x(terminal.backend().buffer(), w, "State"),
            Some(avail as usize + COLUMN_SPACING as usize),
            "State begins one gap past the whole name budget: {:?}",
            header_line(terminal.backend().buffer(), w),
        );
        // …and the name *fills* that budget: `avail` minus the row's own icon prefix
        // (`name_range` says where the name starts in the cell — on the flat board that is the
        // icon and its space, no lead-in), derived rather than counted by hand and then pinned
        // as a literal so a regression to a stub is unmistakable — the old five-column layout
        // gave this row 6 cells and showed `h`.
        let view = crate::layout::list_view(&m, now, stock());
        let row = &view.rows[0];
        let prefix_w = row.service[..row.name_range.start].width();
        let shown = &NAME[..avail as usize - prefix_w];
        assert_eq!(
            shown,
            "lunchbox::diges",
            "{avail} cells − the {prefix_w}-cell `🔷 ` prefix = {} name chars",
            shown.len(),
        );
        assert!(
            body.contains(shown),
            "the name fills the whole {avail}-cell budget at {w} cols: {body:?}",
        );
        assert!(
            !body.contains(&NAME[..shown.len() + 1]),
            "…and not one char past it — the cell is exactly the budget: {body:?}",
        );
    }

    #[test]
    fn narrow_render_truncates_no_cell() {
        use crate::model::{CardModel, DashboardModel};

        // A `Constraint::Length` cell clips with **no** ellipsis, so a too-narrow column fails
        // silently.
        //
        //   1. every *visible* column's header label renders in full at every width ≥ 30, and
        //      no shed label lingers — the shed keeps the survivors at their named width
        //      instead of letting ratatui crush all five `Length`s together (which used to cut
        //      `Last Activity` to `Last Activi` at 60 and to `Last` at 40);
        //   2. the widest cell contents render whole once the terminal is wide enough — the
        //      `365d 23h` countdown that exactly saturates `NEXT_COL_WIDTH`, and a 24-char name.
        //
        // Both are scoped to the header row / the body rows — a whole-screen scan reads the
        // surfaces outside them (the column-header row, the peek rails) and so can report a
        // name as un-clipped when its own cell clipped.
        const LONG: &str = "a_very_long_service_name";
        let now = Instant::now();
        let mut m = DashboardModel::seed(
            "afkd.conf",
            now,
            vec![CardModel::seed(LONG, "manual", false)],
        );
        m.cards[0].badge = Badge::Idle;
        // Arm the row at the widest two-unit countdown the formatter can emit (`365d 23h`, 8
        // cells — the value that exactly saturates NEXT_COL_WIDTH), so the layout is proven
        // against the worst `Next` cell and not just a short one.
        m.cards[0].next_run_at = Some(now + Duration::from_secs(365 * 86_400 + 23 * 3600));

        let h = 24u16;
        for w in 30..=200u16 {
            let terminal = render_list_buf_at(&m, now, w, h, Palette::Plain);
            let header = header_line(terminal.backend().buffer(), w);
            for col in visible_columns(w) {
                assert!(
                    header.contains(col.label()),
                    "the {:?} header renders in full at {w} cols: {header:?}",
                    col.label(),
                );
            }
            for col in COLUMN_ORDER
                .into_iter()
                .filter(|c| !visible_columns(w).any(|v| v == *c))
            {
                assert!(
                    !header.contains(col.label()),
                    "the shed {:?} header is gone at {w} cols: {header:?}",
                    col.label(),
                );
            }
        }

        // The widest `Next` countdown renders whole wherever the column shows at all — its
        // cell is saturated, so a single cell of squeeze would clip it.
        let full = column_reserve(COLUMN_ORDER.into_iter()) + SERVICE_COL_WANT;
        let body = body_rows(&m, now, full, h).join("\n");
        assert!(
            body.contains("365d 23h"),
            "the widest Next countdown is not clipped at {full} cols: {body:?}",
        );

        // The name renders whole exactly where its own measurement says it fits — derived from
        // the view's folded content width against the width family itself, not from a hard-coded
        // column count — and clips one cell below it, which is what the retired whole-screen
        // assertion could not see. Above the stretch floor the `Service` column is the remainder
        // `Trigger`'s capped quarter of the slack leaves, so the width at which a given name
        // first fits is one cell later per four the share takes; asking `service_col_width`
        // itself keeps that derived rather than restated.
        let content = crate::layout::list_view(&m, now, stock()).service_content_width;
        let fits = (stretch_floor()..=400)
            .find(|&w| service_col_width(content, w) >= content)
            .expect("a wide enough terminal holds the whole name");
        assert!(
            fits > stretch_floor(),
            "the {content}-cell name is wider than the floor's own budget, so `fits - 1` below \
             is still a stretched width and the clip it asserts is the stretch's",
        );
        assert!(
            body_rows(&m, now, fits, h).join("\n").contains(LONG),
            "the {content}-cell name row renders in full at {fits} cols",
        );
        assert!(
            !body_rows(&m, now, fits - 1, h).join("\n").contains(LONG),
            "…and clips one cell below it — the assertion is scoped to the body, not the footer",
        );
    }

    #[test]
    fn the_run_headers_columns_track_the_lists_at_every_ladder_step() {
        // The run view's pinned header row is documented as the *same* `Column`s
        // and width `Constraint`s the list uses, so it must shed at the same widths. ONE
        // fixture carrying a distinctive value in each shedding column, ONE expectation
        // predicate, asserted on both rendered surfaces — not two hand-written strings.
        use crate::model::{Badge, CardModel, DashboardModel};
        const NAME: &str = "lunchbox::deploy";
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(NAME, "interval·1h", false)],
        );
        m.cards[0].badge = Badge::Idle;
        m.cards[0].last_activity_at = Some(m.started - Duration::from_secs(125)); // `2m 5s`
        m.cards[0].next_run_at = Some(m.started + Duration::from_secs(45 * 60)); // `45m …`
        let now = m.started;
        // The header the run view pins is the same row through the shared `service_row` seam
        // (empty connector — a header sits at column 0, not under a group).
        let header_row = crate::layout::service_row(
            &m,
            &m.cards[0],
            "",
            crate::layout::NameStyle::Qualified,
            now,
        );

        // Every ladder rung and both sides of each threshold, plus three **stretched** widths
        //: above the floor the header must track the list's widened columns too, not just
        // its shed set.
        let ladder = [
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
        for w in ladder {
            let list = body_rows(&m, now, w, 24).join("\n");
            let run = row_text(
                render_header_buf(&header_row, w, Palette::Plain)
                    .backend()
                    .buffer(),
                0,
                w,
            );
            // (needle, the ladder rung that keeps its column) — the trigger goes first, then
            // the countdown, then the age; the name and the badge never go.
            let want: [(&str, bool); 5] = [
                ("interval·1h", w >= shed_rung(0)),
                ("45m", w >= shed_rung(1)),
                ("2m 5s", w >= shed_rung(2)),
                ("lunchbox::", true),
                ("● Idle", true),
            ];
            for (needle, expected) in want {
                assert_eq!(
                    list.contains(needle),
                    expected,
                    "the list row {} {needle:?} at {w} cols: {list:?}",
                    if expected { "keeps" } else { "sheds" },
                );
                assert_eq!(
                    run.contains(needle),
                    expected,
                    "the run header {} {needle:?} at {w} cols: {run:?}",
                    if expected { "keeps" } else { "sheds" },
                );
            }
        }
    }

    #[test]
    fn last_activity_and_next_stop_touching() {
        // The widened gutter separates the tightest header pair. `Last
        // Activity` (13 cells) fills its `LIVENESS_COL_WIDTH` cell exactly, so the blank run
        // between the end of that label and where `Next` begins *is* the raw column gutter —
        // no intra-cell padding hides in it. Assert that gap equals `COLUMN_SPACING`, and pin
        // the const at 3 so the "stop touching" fix can't silently regress to 1.
        assert_eq!(COLUMN_SPACING, 3, "the gutter is widened to 3 cells");
        let m = one_service_model();
        let (w, h) = (120u16, 24u16);
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();

        let la_x = header_x(buf, w, "Last Activity").expect("Last Activity header");
        let next_x = header_x(buf, w, "Next Run").expect("Next Run header");
        let gap = next_x - (la_x + "Last Activity".width());
        assert_eq!(
            gap, COLUMN_SPACING as usize,
            "the header gutter between `Last Activity` and `Next Run` is COLUMN_SPACING cells",
        );
    }

    #[test]
    fn fixed_columns_hug_names_and_park_slack_below_the_stretch_floor() {
        // **Below the stretch floor** `Service` is content-fit, not a sink (ADR-0070). The
        // fixed columns hug the names, so the first fixed column (`State`, which follows
        // `Service`) sits at a width-independent x once `Service` has floored to its short-name
        // width — it no longer chases the right edge as the old `Min` sink did. The freed width
        // parks as dead space on the right edge. All three widths sit under `stretch_floor`
        // (63 in the ladder's 3-column band, 75 and 89 in its 4-column one — band *interiors*,
        // not rungs), which is where that behaviour now lives: at and above the floor the
        // remainder is *consumed* instead (`the_stretched_table_fills_the_terminal_exactly`),
        // and this test would then be asserting the very thing the amendment retired.
        let m = one_service_model(); // name `svc`, so `Service` floors at `SERVICE_COL_MIN`.
        let (h, narrow, default, wide) = (24u16, 63u16, 75u16, stretch_floor() - 1);

        let service_x = |w: u16| {
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            header_x(terminal.backend().buffer(), w, "Service").expect("Service header")
        };
        let state_x = |w: u16| {
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            header_x(terminal.backend().buffer(), w, "State").expect("State header")
        };

        // `Service` sits at the same left gutter regardless of width, and now so does `State`:
        // the fixed columns hug the (floored) name column instead of being shoved right.
        assert_eq!(service_x(narrow), service_x(default));
        assert_eq!(service_x(default), service_x(wide));
        assert_eq!(
            state_x(narrow),
            state_x(default),
            "State no longer chases the right edge as the terminal widens",
        );
        assert_eq!(state_x(default), state_x(wide));

        // On the widest of the three the header row stops where the *table* stops — the reserve
        // its rung charges plus the floored `Service` column — and the rest of the terminal is
        // dead space on the right. `Next Run` is the rightmost column at this rung and its
        // label saturates its cell, so the row's last non-blank column *is* the table's edge.
        let table_w = column_reserve(visible_columns(wide)) + service_col_width(0, wide);
        let header = header_row(&m, wide);
        assert_eq!(
            header.trim_end().chars().count(),
            table_w as usize,
            "the header ends where the table does at {wide} cols: {header:?}",
        );
        assert!(
            table_w < wide,
            "…and {} cells park on the right rather than being spent",
            wide - table_w,
        );
    }

    #[test]
    fn collapsing_a_group_does_not_reflow_the_service_column() {
        use crate::model::{CardModel, DashboardModel, UiIntent};

        // Render-level proof of the fix: the content-fit `Service` column is sized to the
        // FULLY-EXPANDED tree, so a collapse can't drop a folded group's (long-named) members
        // from the measured width and narrow the column. Build one group whose members carry
        // an adversarial mix — a very long ASCII name and a wide-unicode (CJK) name — then
        // render it expanded vs. collapsed and assert the first fixed column (`State`, which
        // follows `Service`) lands at the SAME x. On the old visible-only measurement the
        // collapsed frame would narrow `Service` and pull `State` leftward.
        let mut m = DashboardModel::seed(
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
        for card in &mut m.cards {
            card.group = "root.conf".to_string();
        }
        let h = 24u16;

        // Both regimes, since they hold the x for different reasons. At 89 — one below the
        // stretch floor — the column is genuinely content-fit and the fully-expanded fold is
        // what stops it narrowing; the old visible-only measurement fails here. At 200 the
        // column is width-derived, so the equality is the stretch side's own guard.
        for w in [stretch_floor() - 1, 200] {
            let state_x = |m: &DashboardModel| {
                let terminal = render_list_buf(m, w, h, Palette::Plain);
                header_x(terminal.backend().buffer(), w, "State").expect("State header")
            };

            // Default seed → collapsed: only the header renders, the long members are folded away.
            let mut m = m.clone();
            let collapsed_x = state_x(&m);

            // Expand the group so all three members render.
            m.select_initial();
            m.apply_intent(UiIntent::ToggleCollapse);
            let expanded_x = state_x(&m);

            assert_eq!(
                collapsed_x, expanded_x,
                "the Service column (and thus State) holds its x across collapse/expand at {w} cols",
            );
        }
    }

    #[test]
    fn a_long_service_name_is_not_truncated_on_a_wide_terminal() {
        use crate::model::{CardModel, DashboardModel};

        // With `Service` content-fit, a name well past the old 24-cell clamp renders
        // in full on a wide terminal — the truncation the fixed-width `Service` column used
        // to impose is gone (ADR-0070). The content-fit `Length` grows the column to hold the
        // whole name because a 200-col terminal leaves ample `avail`.
        const LONG: &str = "a_service_name_far_longer_than_twenty_four_cells";
        assert!(LONG.chars().count() > 24);
        let m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(LONG, "manual", false)],
        );
        let terminal = render_list_buf(&m, 200, 24, Palette::Plain);
        let buf = terminal.backend().buffer();
        let whole: String = (0..24).map(|y| row_text(buf, y, 200)).collect();
        assert!(
            whole.contains(LONG),
            "the >24-char name renders in full on a wide terminal"
        );
    }

    /// The rightmost non-blank column of row `y` scanning `[0, limit)` — a name ends where the
    /// blanks before the next (fixed) column begin, so this pins where the Service content stops.
    fn last_nonblank_before(buf: &ratatui::buffer::Buffer, y: u16, limit: usize) -> usize {
        (0..limit)
            .rev()
            .find(|&x| buf.cell((x as u16, y)).map(|c| c.symbol()) != Some(" "))
            .expect("a non-blank cell before the limit")
    }

    #[test]
    fn service_width_hugs_the_widest_name() {
        // A mixed model with one
        // long realistic name, rendered wide. The `State` column begins exactly `COLUMN_SPACING`
        // cells past the widest rendered name — no dead gap between the names and the fixed
        // columns — proving the computed column width equals the rendered content width (no over-
        // or under-shoot), and the long name renders in full.
        use crate::model::{CardModel, DashboardModel};
        const LONG: &str = "lunchbox_nightly_report";
        // One below the stretch floor — the widest terminal on which `Service` is still
        // content-fit, and so the widest on which "hugs" is a claim at all. Above the floor the
        // column is the width-derived sink (`the_stretched_table_fills_the_terminal_exactly`)
        // and there is no gap to be absent.
        let (w, h) = (stretch_floor() - 1, 24u16);
        let m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("db", "manual", false),
                CardModel::seed(LONG, "interval·1h", false),
                CardModel::seed("web", "daily·09:00", false),
            ],
        );
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();

        let state_x = header_x(buf, w, "State").expect("State header");
        let long_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains(LONG))
            .expect("the long-name body row renders");
        let name_end = last_nonblank_before(buf, long_y, state_x);

        // The long name renders in full (no clip) and its last cell is exactly one gap before
        // where `State` begins — so the computed column width equals the rendered content width
        // (the icon-prefixed name), with no dead gap between the names and the fixed columns.
        assert!(
            row_text(buf, long_y, w).contains(LONG),
            "the widest name renders in full with no clip",
        );
        assert_eq!(
            state_x,
            name_end + 1 + COLUMN_SPACING as usize,
            "State begins exactly one gap past the widest name — no dead gap",
        );
    }

    #[test]
    fn grouped_member_indent_sets_the_service_width() {
        // The column width counts the deepest visible *indented* row, not the
        // bare leaf label. A group member sits behind a `├─ 🔹 ` connector+icon prefix, so its
        // rendered Service content is wider than its name alone. Assert the member name renders
        // in full (it would clip if the column were sized to the leaf label) and `State` hugs the
        // widest indented row.
        use crate::model::{CardModel, DashboardModel};
        const MEMBER: &str = "lunchbox_report_gen";
        // One below the stretch floor: the content-fit regime, where "hugs" is a claim. The
        // name is short enough that the indented cell still fits this rung's `avail` — pinned
        // below, so a future widening turns the hug into a clamp loudly rather than silently.
        let (w, h) = (stretch_floor() - 1, 16u16);
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed(MEMBER, "manual", false),
                CardModel::seed("sib", "manual", false),
            ],
        );
        for c in &mut m.cards {
            c.group = "lunchbox.conf".to_string();
            c.badge = crate::model::Badge::Idle;
        }
        // Groups default to collapsed (ADR-0066); expand so the indented members render.
        m.select_initial();
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();

        let member_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains(MEMBER))
            .expect("the indented member row renders in full");
        // Fixture health: the indented cell is genuinely *fitted*, not clamped to `avail` — a
        // clamped column would hug nothing and the equality below would pass for the wrong
        // reason.
        let view = crate::layout::list_view(&m, m.started, stock());
        let indented = view
            .rows
            .iter()
            .filter(|r| r.service.contains(MEMBER))
            .map(service_cell_content_width)
            .max()
            .expect("the member row is in the view");
        let avail = w - column_reserve(visible_columns(w));
        assert!(
            indented < avail,
            "the {indented}-cell indented member fits this rung's {avail}-cell budget",
        );
        let state_x = header_x(buf, w, "State").expect("State header");
        let member_end = last_nonblank_before(buf, member_y, state_x);
        // `State` begins one gap past the widest *indented* row — the connector/icon prefix is
        // counted, so the fixed columns hug the indented member, not the shorter group header.
        assert_eq!(
            state_x,
            member_end + 1 + COLUMN_SPACING as usize,
            "State hugs the widest indented member row",
        );
    }

    #[test]
    fn the_busy_lens_leaves_every_column_at_the_same_x() {
        // The rendered half of the layout twin `service_content_width_stable_across_the_busy_
        // lens`: the measurement scalar is the input, the column positions are what the
        // operator sees. A short-named `Busy` service beside a long, wide-unicode (CJK +
        // emoji + diacritics) `Idle` group-mate, so the lens hides the widest name — the shape
        // that reflowed the whole fixed cluster on one keypress. Both board shapes.
        use crate::model::{Badge, CardModel, DashboardModel, UiIntent};
        const BUSY: &str = "lunchbox::vakt";
        // Two leaves, same adversarial mix (emoji + Latin diacritics + wide CJK), sized for the
        // two regimes: the short one fits the 4-column band's 40-cell budget one below the
        // stretch floor, so the column there is genuinely content-fit; the long one is the
        // stretch side's real name.
        const QUIET_LEAVES: [(u16, &str); 2] = [
            (89, "lunchbox::kväll_📈_宽字"),
            (160, "lunchbox::reports_📈_début_för_långa_宽字符"),
        ];
        let h = 16u16;

        for ((w, quiet), grouped) in QUIET_LEAVES
            .into_iter()
            .flat_map(|q| [false, true].into_iter().map(move |g| (q, g)))
        {
            // The leaf the grouped board spells, and a substring of the flat board's qualified
            // name — one needle that reads both views.
            let quiet_leaf = quiet.strip_prefix("lunchbox::").expect("a qualified name");
            let mut m = DashboardModel::seed(
                "root.conf",
                Instant::now(),
                vec![
                    CardModel::seed(BUSY, "Manual", false),
                    CardModel::seed(quiet, "Every 1h", false),
                ],
            );
            for c in &mut m.cards {
                c.group = "lunchbox".to_string();
                c.badge = Badge::Idle;
            }
            m.cards[0].badge = Badge::Busy;
            if grouped {
                m.apply_intent(UiIntent::ViewToggle);
                m.apply_intent(UiIntent::GroupExpandAll);
            }
            let now = m.started;
            // The columns the width actually shows — 89 is one below the stretch floor, where
            // `Trigger` is shed, so the set is read off `visible_columns` rather than listed.
            let columns: Vec<Column> = visible_columns(w).collect();
            let xs = |m: &DashboardModel| -> Vec<usize> {
                let terminal = render_list_buf_at(m, now, w, h, Palette::Plain);
                let buf = terminal.backend().buffer();
                columns
                    .iter()
                    .map(|col| {
                        header_x(buf, w, col.label()).unwrap_or_else(|| {
                            panic!("{} header at {w} cols (grouped={grouped})", col.label())
                        })
                    })
                    .collect()
            };
            // The rendered `Service` cell reads back with a blank after every wide glyph.
            let painted_leaf = painted_form(quiet_leaf);
            let quiet_row = |m: &DashboardModel| {
                body_rows(m, now, w, h)
                    .into_iter()
                    .find(|row| row.contains(&painted_leaf))
            };

            let unlensed = xs(&m);
            let long_row = quiet_row(&m).unwrap_or_else(|| {
                panic!("the long name renders un-clipped at {w} cols (grouped={grouped})")
            });
            // Below the stretch floor the un-lensed column is genuinely **content-fit**, not
            // clamped to `avail` — a clamped column would sit at the same x whatever the
            // content, and the equality below would pass on the pre-fix tree too. Above the
            // floor the column *is* width-derived by design, so this guard is dropped
            // there and the equality stands on `above_the_floor_the_columns_ignore_their_content`.
            if w < stretch_floor() {
                let col_w = (unlensed[1] - unlensed[0]) as u16 - COLUMN_SPACING;
                assert!(
                    col_w < service_col_width(u16::MAX, w),
                    "the long name sizes the column ({col_w}) below the `avail` clamp \
                     ({}, grouped={grouped}): {long_row:?}",
                    service_col_width(u16::MAX, w),
                );
            }

            m.apply_intent(UiIntent::FilterBusyToggle);
            assert!(
                quiet_row(&m).is_none(),
                "the lens genuinely hides it, so the equality is not vacuous at {w} cols \
                 (grouped={grouped})"
            );
            assert_eq!(
                xs(&m),
                unlensed,
                "`b` moves no column at {w} cols: {columns:?} (grouped={grouped})"
            );
        }
    }

    #[test]
    fn service_col_width_clamps_content_between_floor_and_avail() {
        // `service_col_width` sizes to the widest visible *Service-cell* content,
        // clamped to `[SERVICE_COL_MIN, avail]`. Realistic/adversarial rows: an orphan-marker
        // service (wide icon prefix + the 🪦 marker baked into the composed string), a group
        // header, an empty peek, and a **real** peek carrying a long trace string that must NOT
        // inflate the column (its cell is emptied and overpainted).
        use crate::tracetree::NodeStatus;
        let row = |service: &str, name: &str, kind: RowKind| Row {
            name_range: 0..service.len(),
            service: service.to_string(),
            name: name.to_string(),
            trigger: String::new(),
            liveness: String::new(),
            liveness_stale: false,
            next: String::new(),
            next_far: false,
            kind,
        };
        let orphan = row(
            "🔹 🪦lunchbox_report",
            "lunchbox_report",
            RowKind::Service {
                badge: crate::model::Badge::Idle,
                orphan: true,
                stale: false,
                elapsed: None,
            },
        );
        let group = row(
            "📜 lunchbox.conf",
            "",
            RowKind::Group {
                collapsed: false,
                crashed: false,
            },
        );
        let real_peek = row(
            "     a very long captured trace line that would blow the column wide open",
            "",
            RowKind::Peek {
                status: Some(NodeStatus::Ok),
            },
        );
        // The real peek's long trace is excluded (its Service cell is emptied): the widest
        // counted content is the orphan row — its composed string `🔹 🪦lunchbox_report`, marker
        // already baked in, so no `+1` sigil addend (the width helper just measures the string).
        let widest = orphan.service.width() as u16;
        assert_eq!(service_cell_content_width(&real_peek), 0);
        assert_eq!(service_cell_content_width(&orphan), widest);
        assert!(widest > group.service.width() as u16);

        // `service_col_width` takes the precomputed content width (folded by `list_view` over
        // the fully-expanded set). Below the stretch floor the clamp/avail math is unchanged;
        // at and above it the column is the width-derived sink instead.
        //
        // One below the floor: the content width, unclamped (`avail` in the 4-column band is
        // 40, and the composed orphan cell is narrower).
        let below = stretch_floor() - 1;
        assert!(widest < below - column_reserve(visible_columns(below)));
        assert_eq!(service_col_width(widest, below), widest);
        // A wide terminal: the whole remainder once `Trigger` has taken its capped quarter of
        // the slack — the content is not consulted at all.
        assert_eq!(
            service_col_width(widest, 200),
            200 - column_reserve(visible_columns(200))
                - (trigger_col_width(200) - TRIGGER_COL_WIDTH),
        );
        // A 40-col terminal is the ladder's two-column rung, so `avail` is the whole width
        // past that rung's reserve — 18 cells, derived here rather than written down — and the
        // long name is capped by it, not by the floor.
        assert_eq!(
            service_col_width(widest, 40),
            40 - column_reserve(visible_columns(40)),
        );
        // Below 30 the ladder is exhausted: reserve (22) + the floor (8) saturates the
        // terminal, so `avail < SERVICE_COL_MIN` and the floor still wins (the table is then
        // over-constrained and clips — "identity last").
        assert!(column_reserve(visible_columns(24)) + SERVICE_COL_MIN > 24);
        assert_eq!(service_col_width(widest, 24), SERVICE_COL_MIN);
        // Zero content (an empty frame): the floor — below the stretch floor, where the content
        // is what sizes the column. Above it an empty frame still fills the terminal.
        assert_eq!(service_col_width(0, below), SERVICE_COL_MIN);
        assert_eq!(service_col_width(0, 200), service_col_width(widest, 200));
    }

    #[test]
    fn the_stretched_table_fills_the_terminal_exactly() {
        // At and above the stretch floor the table's right edge **is** the terminal's. The
        // pure half sweeps every width the ladder's top rung covers, against five very
        // different boards, and asserts the visible columns plus their gutters sum to the width
        // exactly — not "at most", which is the weaker claim
        // `the_visible_set_and_the_service_column_always_fit_the_terminal` makes below the
        // floor. The sweep is a range rather than a handful of widths precisely to catch an
        // off-by-one in the `slack / TRIGGER_SLACK_SHARE` rounding.
        for w in stretch_floor()..=400u16 {
            // Empty frame, the floor, the assumed want, a long name, an absurd one.
            for content in [0u16, SERVICE_COL_MIN, SERVICE_COL_WANT, 46, 200] {
                let laid: u16 = visible_columns(w)
                    .map(|c| column_render_width(c, content, w))
                    .sum::<u16>()
                    + COLUMN_SPACING * (column_count(w) - 1);
                assert_eq!(
                    laid, w,
                    "at {w} cols with {content} cells of content the table lays out {laid}",
                );
            }
        }

        // …and the rendered half, on a real board: `"Next Run"` saturates its own reserve
        // (8 = `NEXT_COL_WIDTH`), so a table that fills the terminal paints its header's last
        // glyph on the last screen column. The literal inverse of
        // `fixed_columns_hug_names_and_park_slack_below_the_stretch_floor`'s parked remainder.
        let (m, now) = duration_band_model();
        for w in [stretch_floor(), 120, 200] {
            let terminal = render_list_buf_at(&m, now, w, 24, Palette::Plain);
            let header = header_line(terminal.backend().buffer(), w);
            assert_eq!(
                header.trim_end().chars().count(),
                w as usize,
                "the header row reaches the right edge at {w} cols: {header:?}",
            );
        }
    }

    #[test]
    fn the_stretch_lands_only_on_service_and_trigger() {
        // The slack is spent on the two columns whose content outgrows them — `Service`
        // and `Trigger` — and on nothing else. `State`, `Last Activity` and `Next Run` are
        // format-saturated (their widest value equals their header), so a cell added to them is
        // dead; they keep their named reserve at **every** width, narrow rungs included. And the
        // two shares account for the whole slack, so none of it leaks into the gutter either —
        // `COLUMN_SPACING` is shared with the `Queues` section (ADR-0025), which is exactly why
        // it may not be where the stretch goes.
        assert_eq!(COLUMN_SPACING, 3, "the gutter is unchanged by the stretch");
        for w in 30..=400u16 {
            for col in [Column::State, Column::Liveness, Column::Next] {
                assert_eq!(
                    column_render_width(col, 200, w),
                    column_width(col).expect("a reserved column"),
                    "the {} column keeps its named reserve at {w} cols",
                    col.label(),
                );
            }
            if w < stretch_floor() {
                continue;
            }
            let trigger_share = trigger_col_width(w) - TRIGGER_COL_WIDTH;
            let service_share = service_col_width(0, w) - SERVICE_COL_WANT;
            assert_eq!(
                trigger_share + service_share,
                list_slack(w),
                "at {w} cols the two shares ({trigger_share} + {service_share}) spend the whole \
                 slack",
            );
            assert!(
                trigger_share <= TRIGGER_STRETCH_MAX,
                "the Trigger share stays capped at {w} cols: {trigger_share}",
            );
        }
    }

    #[test]
    fn above_the_floor_the_columns_ignore_their_content() {
        // Above the floor every column's width is a function of the terminal width
        // **alone**. Swept over the same five boards the fill test uses — an empty frame, a
        // floored name, the assumed want, a long one and an absurd one — so a residual content
        // term anywhere in the family shows up as a width that moves with the board.
        for w in stretch_floor()..=400u16 {
            for col in COLUMN_ORDER {
                let widths: Vec<u16> = [0u16, 8, 22, 46, 200]
                    .into_iter()
                    .map(|content| column_render_width(col, content, w))
                    .collect();
                assert!(
                    widths.iter().all(|got| *got == widths[0]),
                    "the {} column moves with its content at {w} cols: {widths:?}",
                    col.label(),
                );
            }
        }
    }

    #[test]
    fn a_wide_board_holds_every_column_x_through_add_rename_filter_collapse_and_view() {
        // The operator's half of the claim above. One adversarial grouped board
        // — a short `Busy` name, a 76-cell ASCII name past this terminal's `Service` budget,
        // and a CJK + emoji + diacritic name — rendered at a stretched width, then put through
        // every mutation that used to reflow a content-fit column: a service **added**, one
        // **renamed** to something far longer, the busy lens (`b`), a group collapse, and the
        // `v` view toggle. Every header x is captured after each and must be unmoved.
        use crate::model::{Badge, CardModel, DashboardModel, UiIntent};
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
            c.group = "lunchbox".to_string();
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
        let view = crate::layout::list_view(&m, now, stock());
        assert!(
            view.service_content_width > service_col_width(0, w),
            "the {}-cell board outgrows the {}-cell Service column at {w} cols",
            view.service_content_width,
            service_col_width(0, w),
        );

        /// One mutation of the board: two that change what the rows *say* — the axis a
        /// content-fit column follows — and three keypresses that change which rows show.
        enum Step {
            Add,
            Rename,
            Key(UiIntent),
        }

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
                    extra.group = "lunchbox".to_string();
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
    fn below_the_floor_no_column_stretches() {
        // Below the stretch floor every layout input is bit-for-bit what it was before the
        // amendment — the slack is zero, `Trigger` is its bare reserve, and `Service` is the
        // old clamp expression, spelled out here rather than delegated so a future edit to
        // `service_col_width`'s narrow branch fails this test instead of quietly agreeing with
        // itself. The rendered frames those inputs produce are therefore unchanged too, which is
        // what the shed ladder's own render tests keep pinning.
        for w in 20..stretch_floor() {
            assert_eq!(list_slack(w), 0, "no slack at {w} cols");
            assert_eq!(
                trigger_col_width(w),
                TRIGGER_COL_WIDTH,
                "the Trigger column is its bare reserve at {w} cols",
            );
            for col in COLUMN_ORDER {
                assert_eq!(
                    reserved_col_width(col, w),
                    column_width(col),
                    "the {} column is its named reserve at {w} cols",
                    col.label(),
                );
            }
            let avail =
                (list_content_width(w) as u16).saturating_sub(column_reserve(visible_columns(w)));
            for content in [0u16, SERVICE_COL_MIN, SERVICE_COL_WANT, 46, 200] {
                assert_eq!(
                    service_col_width(content, w),
                    content.clamp(SERVICE_COL_MIN, avail.max(SERVICE_COL_MIN)),
                    "the Service column is content-fit at {w} cols with {content} of content",
                );
            }
        }
    }

    #[test]
    fn the_trigger_cell_elides_against_its_stretched_width() {
        // The cell's eliding budget is the column's **stretched** width, not the bare
        // `TRIGGER_COL_WIDTH` reserve. A config-sourced jittered range is the only label in the
        // vocabulary the app can emit past that reserve, so it is the one that proves it: at the
        // stretch floor its cell ends in `…`, and at the first width whose `Trigger` share has
        // caught up it renders whole. Both halves read the column's own span off a real buffer,
        // so the `Constraint` and the elide budget are proven to agree rather than merely both
        // being called.
        use crate::model::{CardModel, DashboardModel};
        const CADENCE: &str = "Every 100ms..500ms";
        let now = Instant::now();
        let m = DashboardModel::seed(
            "jitter.conf",
            now,
            vec![CardModel::seed("weather::keep_alive", CADENCE, false)],
        );
        let want = CADENCE.width() as u16;
        assert!(
            want > TRIGGER_COL_WIDTH,
            "the fixture's cadence outgrows the bare reserve, so the floor half is not vacuous",
        );
        let grown = (stretch_floor()..=400)
            .find(|&w| trigger_col_width(w) >= want)
            .expect("the share catches an 18-cell cadence");

        let cell = |w: u16| -> String {
            let terminal = render_list_buf_at(&m, now, w, 12, Palette::Plain);
            let buf = terminal.backend().buffer();
            let (x, width) = column_span(buf, w, Column::Trigger).expect("the Trigger column");
            let y = (0..12u16)
                .find(|&y| row_text(buf, y, w).contains("keep_alive"))
                .expect("the keep_alive row renders");
            column_slice(buf, w, x, width, y)
        };

        let at_floor = cell(stretch_floor());
        assert_eq!(
            at_floor.chars().count(),
            TRIGGER_COL_WIDTH as usize,
            "at the floor the column is its bare reserve: {at_floor:?}",
        );
        assert!(
            at_floor.ends_with('…'),
            "at the floor the cadence elides in its own column: {at_floor:?}",
        );

        let stretched = cell(grown);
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
    fn a_poisoned_crash_paints_its_recovery_in_the_footer_and_info_view() {
        // Drive a real force-abandon poison through the actual paint (not just the pure
        // layout): a poisoned `Crashed` service must paint the recovery sentence on both the
        // list footer (an inert `✕` note where `[s]` would be) and the info-view `Recovery`
        // row — so the operator learns why `[s]` is gone and that it returns once the
        // abandoned thread finishes. Exercises the ratatui wrap/style path the layout unit
        // test skips.
        use crate::event::ServiceEvent;
        use crate::infoview::info_view;
        use crate::model::{CardModel, DashboardModel, UiIntent, POISON_RECOVERY};
        use ratatui::backend::TestBackend;

        // A monthly scheduler with a long realistic name (the operator's `lunchbox_report`
        // class) force-abandoned into the poisoned terminal.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox_report",
                "monthly · 1st · 09:00",
                false,
            )],
        );
        m.apply(
            ServiceEvent::Crashed {
                service: "lunchbox_report".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
            m.started,
        );
        m.select_initial(); // land the selection on the sole service row

        // The list footer paints the `✕` recovery note, and `[s] start` beside it — **dim**,
        // because a poisoned card refuses a re-arm. The key holds its slot (so the block does
        // not reflow when the thread finally finishes) and the note says why it cannot be
        // pressed; the gate now reads off the *weight*, which is a stronger claim than the
        // key's absence was. Rendered with colour on, so the recede is observable.
        let (w, h) = (120u16, 24u16);
        let list = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = list.backend().buffer();
        let whole = whole_buf(buf, w, h);
        assert!(
            whole.contains(POISON_RECOVERY),
            "the poisoned footer paints the recovery note: {whole:?}"
        );
        let (sx, sy) =
            find_painted(buf, w, h, "s start").expect("the poisoned footer paints `s start`");
        // Key **and** label recede together — a half-receded cell fails here.
        for dx in 0.."s start".len() as u16 {
            assert_eq!(
                cell_fg(buf, sx + dx, sy),
                Some(Color::DarkGray),
                "the poisoned card's `s start` is painted dim at +{dx}: {whole:?}"
            );
        }
        // …against a key the same card *can* press, in the same frame: `? help` stays white.
        let (hx, hy) = find_painted(buf, w, h, "? help").expect("the footer paints `? help`");
        assert_eq!(
            cell_fg(buf, hx, hy),
            Some(Color::White),
            "a live key in the same frame keeps the white: {whole:?}"
        );

        // The info view paints the `Recovery` row with the same wording.
        let (iw, ih) = (160u16, 24u16);
        let mut mi = m.clone();
        mi.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&mi, mi.started, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(iw, ih)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let info_whole = whole_buf(terminal.backend().buffer(), iw, ih);
        assert!(
            info_whole.contains("Recovery"),
            "the info view paints a Recovery row: {info_whole:?}"
        );
        assert!(
            info_whole.contains(POISON_RECOVERY),
            "the Recovery row carries the recovery wording: {info_whole:?}"
        );
    }

    #[test]
    fn info_view_keeps_runs_and_failures_when_narrow() {
        use crate::infoview::info_view;
        use crate::model::UiIntent;
        use ratatui::backend::TestBackend;

        // `Runs`/`Failures` leave the list (replaced by `Activity`, ADR-0030) but remain
        // first-class on the info view — that non-lossiness is what licenses the swap. The
        // detail page is unaffected by the list's column change. `info_view` takes no width at
        // all, so one narrow (86-col) render is proof for every terminal width.
        const NARROW: u16 = 86;
        let mut m = one_service_model();
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(NARROW, 24)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        let whole: String = (0..24).map(|y| row_text(buf, y, NARROW)).collect();
        assert!(whole.contains("Runs"), "Runs stays on the info view at 86");
        assert!(
            whole.contains("Failures"),
            "Failures stays on the info view at 86"
        );
    }

    #[test]
    fn info_section_headers_are_bold_and_no_color_safe() {
        // NO_COLOR degrades cleanly. The section header rides its panel's top border and is
        // bold + color-**independent** (cyan stays reserved for `Busy`): the `Overview` header
        // text carries `BOLD` and no fg whether or not color is on, and a border glyph on the
        // same line is a plain border (no fg) — the panel needs no color to read as a group.
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 30u16);
        let mut m = one_service_model();
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started, stock()).expect("the info view is open");

        // The (x, y) of the `O` of `Overview` inside its top-border line, and the x of a border
        // glyph (`─`) on the same line (there is always dash fill after the title).
        let header_at = |buf: &ratatui::buffer::Buffer| -> (u16, u16, u16) {
            (0..h)
                .find_map(|y| {
                    let line = row_text(buf, y, w);
                    let ox = line.find("Overview")? as u16;
                    let dash = (0..w).find(|&x| glyph(buf, x, y) == "─")?;
                    Some((ox, dash, y))
                })
                .expect("the Overview header renders in a top-border line")
        };

        for palette in [Palette::Plain, Palette::Ansi] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_info(frame, &view, palette))
                .unwrap();
            let buf = terminal.backend().buffer();
            let (ox, dash, y) = header_at(buf);
            let cell = buf.cell((ox, y)).unwrap();
            assert!(
                cell.modifier.contains(Modifier::BOLD),
                "the section header is bold (palette={palette:?})"
            );
            assert_eq!(
                cell.fg,
                Color::Reset,
                "the section header carries no fg — the accent is palette-independent (palette={palette:?})"
            );
            assert_eq!(
                cell_fg(buf, dash, y),
                Some(Color::Reset),
                "the panel border is plain — no palette needed to read the group (palette={palette:?})"
            );
        }
    }

    #[test]
    fn info_state_row_carries_badge_accent() {
        use crate::event::ServiceEvent;
        use ratatui::backend::TestBackend;

        // AC: a status accent on the State line consistent with the badge colors. Drive a
        // service busy → its `State` value reads `Busy … (running)`; under color the value is
        // cyan (== `badge_style(Busy)`, the one accent), under NO_COLOR it is bold with no fg
        // (the busy baseline). Locate the `B` of `Busy` by scan (ASCII → byte offset == column).
        let (w, h) = (100u16, 30u16);
        let mut m = one_service_model();
        let svc = m.cards[0].name.clone();
        m.apply(ServiceEvent::RunStarted { service: svc }, m.started);
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started + std::time::Duration::from_secs(8), stock())
            .expect("the info view is open");

        let busy_cell = |buf: &ratatui::buffer::Buffer| -> (u16, u16) {
            (0..h)
                .find_map(|y| {
                    let line = row_text(buf, y, w);
                    line.find("Busy 8s (running)").map(|x| (x as u16, y))
                })
                .expect("the State row renders the busy running phrase")
        };

        // Under color: the `Busy` value cell is cyan.
        let mut colored = Terminal::new(TestBackend::new(w, h)).unwrap();
        colored
            .draw(|frame| render_info(frame, &view, Palette::Ansi))
            .unwrap();
        let buf = colored.backend().buffer();
        let (bx, by) = busy_cell(buf);
        assert_eq!(
            cell_fg(buf, bx, by),
            Some(Color::Cyan),
            "the State value carries the Busy badge accent (cyan)"
        );
        assert!(
            buf.cell((bx, by))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD),
            "the Busy State value stays bold under palette"
        );

        // Under NO_COLOR: bold, no fg (the busy baseline — the accent degrades to the modifier).
        let mut plain = Terminal::new(TestBackend::new(w, h)).unwrap();
        plain
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = plain.backend().buffer();
        let (bx, by) = busy_cell(buf);
        assert_eq!(
            cell_fg(buf, bx, by),
            Some(Color::Reset),
            "NO_COLOR carries no fg on the State value"
        );
        assert!(
            buf.cell((bx, by))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD),
            "the Busy State value stays bold under NO_COLOR"
        );
    }

    /// Drive the real `info_view` for a service carrying a **structured** kanban trigger,
    /// render it, and return the body lines — the fixture the spacer/grid/two-up render tests
    /// share, so all three read one realistic (URL + spaced list value) render, not a canned
    /// fixture per assertion.
    fn structured_trigger_info_lines(w: u16, h: u16) -> Vec<String> {
        structured_trigger_info_lines_for(w, h, &[(true, 4)])
    }

    /// [`structured_trigger_info_lines`] over an explicit run sample: `(ok, secs)` per completed
    /// run, driven through the real `RunOk`/`RunFailed` fold, so a caller can paint the page
    /// with the run history it needs (a multi-minute mixed sample for the `Avg run time` row)
    /// rather than the one short ok run the shared fixture drives.
    fn structured_trigger_info_lines_for(w: u16, h: u16, runs: &[(bool, u64)]) -> Vec<String> {
        use crate::event::ServiceEvent;
        use crate::model::UiIntent;
        use ratatui::backend::TestBackend;
        let mut m = one_service_model();
        // A realistic kanban trigger block: a URL board and a space-containing pick list, plus
        // a couple of runs so the Usage two-up carries real counters.
        m.cards[0].trigger_detail = "kanban · board https://kanban.test/b/abc · \
             pick_from Up for Grabs · poll_interval 30s"
            .to_string();
        m.cards[0].trigger_fields = vec![
            ("board".into(), "https://kanban.test/b/abc".into()),
            ("pick_from".into(), "Up for Grabs".into()),
            ("poll_interval".into(), "30s".into()),
        ];
        let svc = m.cards[0].name.clone();
        let mut at = m.started;
        for &(ok, secs) in runs {
            m.apply(
                ServiceEvent::RunStarted {
                    service: svc.clone(),
                },
                at,
            );
            let elapsed = std::time::Duration::from_secs(secs);
            m.apply(
                if ok {
                    ServiceEvent::RunOk {
                        service: svc.clone(),
                        elapsed,
                    }
                } else {
                    ServiceEvent::RunFailed {
                        service: svc.clone(),
                        reason: "boom".into(),
                        elapsed,
                    }
                },
                at + elapsed,
            );
            at += elapsed;
        }
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, at, stock()).expect("the info view is open");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..h).map(|y| row_text(buf, y, w)).collect()
    }

    /// The (label_start, value_start) char columns of the info-view line whose label is `label`:
    /// find the label as a char run (the lines carry wide box glyphs, so byte offsets lie), then
    /// the first non-space after it is the value column. Shared by the panel-alignment tests.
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
    fn info_sections_render_as_boxed_panels() {
        // Each section renders as a bordered panel with its header riding the top border
        // (`┌ Overview ─┐`, the k9s/lazygit look), not a bare underlined word. Assert the
        // box-drawing glyphs render and every one of the five headers sits on a line that also
        // carries a `┌` top-left corner.
        let (w, h) = (160u16, 40u16);
        let lines = structured_trigger_info_lines(w, h);
        let whole = lines.concat();
        for g in ["┌", "┐", "└", "┘", "─", "│"] {
            assert!(
                whole.contains(g),
                "the info panels draw the {g} box glyph: {lines:?}"
            );
        }
        for header in INFO_SECTION_HEADERS {
            assert!(
                lines.iter().any(|l| l.contains(header) && l.contains('┌')),
                "the {header} header rides a panel top border: {lines:?}"
            );
        }
    }

    #[test]
    fn info_view_values_align_per_panel_independently() {
        // Each panel pads its label column to its OWN widest label — a wide Trigger label
        // (`Poll interval`, 13) does NOT push Overview's narrower values (widest `Next run`, 8)
        // right. Within Overview the value column is shared (State/Group/Next run); across panels
        // Overview's value *offset* from its label (8+3) is narrower than Trigger's (13+3) — proof
        // the alignment is per-panel, not the one page-wide column the old view used (which would
        // make the two offsets equal).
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

    /// The info page for `one_service_model()`'s service, described with `sentence`, laid
    /// out at `w`×`h` and read back as screen rows. Driven through the **real**
    /// `info_view` + `render_info`, not a hand-built fixture, so the band is observed on
    /// the same path the app takes.
    /// `s` as the test backend paints it: a 2-cell glyph occupies two buffer cells, whose
    /// continuation reads back as a space, so `row_text` renders `每日` as `"每 日 "`.
    /// Modelling that here keeps the band assertions exact instead of ASCII-only — and it is
    /// what lets a **queue lane** line be compared to the string the layout composed, now that
    /// its lead is the two-cell 🧵.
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

    fn described_info_lines(sentence: &str, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut m = one_service_model();
        m.cards[0].description = sentence.to_string();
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
        // forces the whole page to a single column (the old content-gate behaviour). Drive an
        // absurdly long glob list and render wide (160×30): the grid stays 2-col (a right-column
        // header past mid-width) and the value's line carries a `…` ellipsis that sits *before*
        // the panel's right border (the value is clipped, never overwriting the frame).
        use ratatui::backend::TestBackend;
        let (w, h) = (160u16, 30u16);
        let mut m = one_service_model();
        let long = "**/*.{md,rs,toml,txt,json,yaml,yml,lock,cfg,ini,sh,py,js,ts,go}/".repeat(4);
        m.cards[0].trigger_detail = format!("fswatch · glob {long}");
        m.cards[0].trigger_fields = vec![("glob".into(), long.clone())];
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
        // The Glob value's line is ellipsized, and the `…` sits before the panel's right border —
        // the value clips inside the panel, never overwriting the frame.
        let glob_line = lines
            .iter()
            .find(|l| l.contains("Glob"))
            .expect("the Glob row renders");
        let chars: Vec<char> = glob_line.chars().collect();
        let ell = chars
            .iter()
            .position(|&c| c == '…')
            .unwrap_or_else(|| panic!("the over-long value is ellipsized: {glob_line:?}"));
        let last_border = chars
            .iter()
            .rposition(|&c| c == '│')
            .expect("the Glob row keeps its panel right border");
        assert!(
            ell < last_border,
            "the ellipsis sits inside the panel, before the right border: {glob_line:?}"
        );
        // The full untruncated value never renders — it was clipped, not wrapped or shown whole.
        assert!(
            !lines.iter().any(|l| l.contains(&long)),
            "the long value is clipped, not shown whole: {lines:?}"
        );
    }

    #[test]
    fn info_state_dot_is_accented_and_no_color_safe() {
        // The State row carries an accented badge glyph immediately before its value. Drive
        // a service Busy → the `▶` glyph precedes `Busy 8s (running)`; under color the glyph cell
        // is the badge hue (cyan == `badge_style(Busy)`), under NO_COLOR it is bold with no fg —
        // the same degradation the value accent uses.
        use crate::event::ServiceEvent;
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 30u16);
        let mut m = one_service_model();
        let svc = m.cards[0].name.clone();
        m.apply(ServiceEvent::RunStarted { service: svc }, m.started);
        m.apply_intent(UiIntent::InfoToggle);
        let view = info_view(&m, m.started + std::time::Duration::from_secs(8), stock())
            .expect("the info view is open");

        // The (x, y) of the `▶` badge glyph on the State line — the cell right before `Busy`.
        let dot_at = |buf: &ratatui::buffer::Buffer| -> (u16, u16) {
            (0..h)
                .find_map(|y| {
                    let line = row_text(buf, y, w);
                    if !line.contains("Busy 8s (running)") {
                        return None;
                    }
                    (0..w).find(|&x| glyph(buf, x, y) == "▶").map(|x| (x, y))
                })
                .expect("the State row renders the busy glyph before its phrase")
        };

        for (palette, want_fg) in [(Palette::Ansi, Color::Cyan), (Palette::Plain, Color::Reset)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_info(frame, &view, palette))
                .unwrap();
            let buf = terminal.backend().buffer();
            let (gx, gy) = dot_at(buf);
            // The glyph sits immediately before the value (`▶ Busy`): a space then `B` follow.
            assert_eq!(glyph(buf, gx + 2, gy), "B", "the glyph precedes the value");
            assert_eq!(
                cell_fg(buf, gx, gy),
                Some(want_fg),
                "the State dot carries the badge accent (palette={palette:?})"
            );
            assert!(
                buf.cell((gx, gy))
                    .unwrap()
                    .modifier
                    .contains(Modifier::BOLD),
                "the State dot stays bold (palette={palette:?})"
            );
        }
    }

    #[test]
    fn info_view_usage_counters_pair_two_up() {
        // The four short Usage scalars lay two per line — `Runs`/`Tokens` on one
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

    #[test]
    fn info_view_paints_avg_run_time_above_total_run_time() {
        // The new Activity row, painted: `Avg run time` renders inside the Activity panel,
        // directly above `Total run time`, with its value intact and the panel un-clipped — at
        // both layouts, the two-column grid a normal terminal gets (120 wide) and the
        // single-column stack a narrow one falls back to (80 wide). Driven over a realistic mixed
        // sample — three ok runs of 90/30/60s and a failed one of 120s — so the painted average
        // is the discriminating `1m` (180s over 3 ok runs) beside a `5m` total, not a placeholder.
        //
        // The heights are the smallest each layout fits in: the whole page needs ~26 body lines,
        // which two columns hold at h=24 but a single column does not (a pre-existing overflow —
        // at 80x24 today's page already clips the tail of Activity and Health, with or without
        // this row).
        for (w, h) in [(120u16, 24u16), (80, 30)] {
            let lines = structured_trigger_info_lines_for(
                w,
                h,
                &[(true, 90), (true, 30), (false, 120), (true, 60)],
            );
            let row_of = |needle: &str| {
                lines
                    .iter()
                    .position(|l| l.contains(needle))
                    .unwrap_or_else(|| panic!("a {needle} line renders at {w}x{h}: {lines:?}"))
            };
            let (activity, avg, total) = (
                row_of("Activity"),
                row_of("Avg run time"),
                row_of("Total run time"),
            );
            assert!(
                activity < avg && avg + 1 == total,
                "at {w}x{h} Avg run time sits inside the Activity panel, directly above \
                 Total run time: {lines:?}",
            );
            assert!(
                lines[avg].contains("1m") && lines[total].contains("5m"),
                "at {w}x{h} both values paint intact: {lines:?}",
            );
            assert!(
                lines[total + 1].contains('└'),
                "at {w}x{h} the Activity panel closes below Total run time: {lines:?}",
            );
        }
    }

    /// The five section headers, in display order — the drift-checked set the grid tests scan
    /// for (`Trigger` is its own section now, between `Overview` and `Activity`).
    const INFO_SECTION_HEADERS: [&str; 5] = ["Overview", "Trigger", "Activity", "Usage", "Health"];

    #[test]
    fn info_grid_uses_two_columns_when_wide() {
        // On a wide terminal the sections lay out in two columns with the FIXED assignment
        // (right: Trigger/Usage). Render the realistic structured-kanban fixture at 160 wide and
        // prove (a) all five headers render (nothing dropped) and (b) the `Trigger` header — a
        // right-column section — renders past mid-width (x > 80), impossible in a single column,
        // so it is structural proof of the second column *and* the fixed right assignment.
        let (w, h) = (160u16, 30u16);
        let rows = structured_trigger_info_lines(w, h);
        let whole = rows.concat();
        for header in INFO_SECTION_HEADERS {
            assert!(
                whole.contains(header),
                "the {header} header renders at 160 wide: {rows:?}"
            );
        }
        let trigger_right = rows
            .iter()
            .any(|line| line.match_indices("Trigger").any(|(x, _)| x > 80));
        assert!(
            trigger_right,
            "the Trigger header renders in the right column (x > 80): {rows:?}"
        );
        // The board value is trimmed to its tail and renders intact in its column — no clip.
        assert!(
            whole.contains("…/b/abc"),
            "the trimmed board tail renders intact in a grid column: {rows:?}"
        );
    }

    #[test]
    fn info_grid_single_column_when_narrow() {
        // A narrow terminal stacks every section in one column without clipping. At 80 wide
        // each header renders with its text in the left strip (x < 40) and none lands in a second
        // column (x > 80), and the realistic values (the trimmed board tail, the spaced
        // `Up for Grabs` pick list) render intact — nothing forced into a half-width column.
        let (w, h) = (80u16, 30u16);
        let rows = structured_trigger_info_lines(w, h);
        for header in INFO_SECTION_HEADERS {
            let xs: Vec<usize> = rows
                .iter()
                .flat_map(|l| l.match_indices(header).map(|(x, _)| x))
                .collect();
            assert!(
                xs.iter().any(|&x| x < 40),
                "the {header} header renders in the left strip (x < 40): {rows:?}"
            );
            assert!(
                !xs.iter().any(|&x| x > 80),
                "the {header} header never lands in a second column at 80 wide: {rows:?}"
            );
        }
        let whole = rows.concat();
        assert!(
            whole.contains("…/b/abc") && whole.contains("Up for Grabs"),
            "the trimmed/spaced trigger values render intact in the single column: {rows:?}"
        );
    }

    #[test]
    fn crashed_row_is_neutral_while_stopped_still_tints_the_whole_row() {
        use crate::model::{CardModel, DashboardModel};

        // Locate the cell where `service`'s name begins (a NON-state cell — the `state`
        // badge column sits to its right), so reading its fg proves whether the row tint
        // reaches cells beyond `state`. The names are ASCII, so byte offset == column.
        fn name_cell(buf: &ratatui::buffer::Buffer, w: u16, h: u16, service: &str) -> (u16, u16) {
            (0..h)
                .find_map(|y| {
                    let line: String = (0..w)
                        .map(|x| glyph(buf, x, y))
                        .collect::<Vec<_>>()
                        .join("");
                    line.find(service).map(|x| (x as u16, y))
                })
                .expect("the service name renders somewhere in the table")
        }

        // Three top-level services, selection on row 0 (`calm`) so the crashed row is
        // **unselected** — a selected crashed row would take `row_style`'s White fg and mask
        // the "neutral" assertion. `crashy` is driven crashed, `parked` stopped; badges set
        // directly, as the group-crash render test does.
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

        let (w, h) = (100u16, 24u16);

        // Under color: the crashed row's NON-state name cell is neutral (Reset) — the red
        // alarm is confined to the badge cell, not flooded across the line — while the
        // stopped row's name cell still carries the dark-gray whole-row de-emphasis, proving
        // the whole-row-tint mechanism is intact (only `crashed` was neutralized).
        let colored = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = colored.backend().buffer();
        let (cx, cy) = name_cell(buf, w, h, "crashy");
        assert_eq!(
            cell_fg(buf, cx, cy),
            Some(Color::Reset),
            "the crashed row's name cell is neutral — no whole-row red"
        );
        // The `✕` crash badge glyph still renders red: the alarm moved to the badge cell.
        let (gx, gy) = (0..h)
            .find_map(|y| (0..w).find(|&x| glyph(buf, x, y) == "✕").map(|x| (x, y)))
            .expect("the crash glyph renders somewhere");
        assert_eq!(
            cell_fg(buf, gx, gy),
            Some(Color::Red),
            "the crash alarm stays in the red `✕` badge cell",
        );
        let (px, py) = name_cell(buf, w, h, "parked");
        assert_eq!(
            cell_fg(buf, px, py),
            Some(Color::DarkGray),
            "the stopped row's name cell keeps the whole-row dark-gray tint"
        );

        // Under NO_COLOR: the crashed row's name cell carries no row hue (unchanged; the
        // state signal stays in the badge cell's bold/dim + glyph).
        let plain = render_list_buf(&m, w, h, Palette::Plain);
        let buf = plain.backend().buffer();
        let (cx, cy) = name_cell(buf, w, h, "crashy");
        assert_eq!(
            cell_fg(buf, cx, cy),
            Some(Color::Reset),
            "NO_COLOR carries no whole-row tint"
        );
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
        // and is not dimmed (the board is back at full brightness).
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

        // Move the cursor onto the **stopped** `parked` row: the recede **lifts**. DarkGray
        // sinks into the bar, so the row the operator is on trades its de-emphasis for
        // legibility — plain fg, no dim, bar + bold, exactly like a selected idle row.
        let mut m = model();
        m.apply_intent(UiIntent::SelectDown);
        m.apply_intent(UiIntent::SelectDown); // row 2 — `parked`
        let colored = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = colored.backend().buffer();
        let (px, py) = name_cell(buf, w, h, "parked");
        assert_eq!(
            cell_bg(buf, px, py),
            Some(SELECTION_BG),
            "the selected stopped row carries the bar"
        );
        assert_eq!(
            cell_fg(buf, px, py),
            Some(Color::Reset),
            "no gray on the bar: the stopped tint lifts under the cursor"
        );
        assert!(
            !cell_mod(buf, px, py).contains(Modifier::DIM),
            "and the recede's dim lifts with it"
        );
        assert!(
            cell_mod(buf, px, py).contains(Modifier::BOLD),
            "the selected stopped row reads bar+bold, at full weight"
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
        buf.cell((x, y))
            .map(|c| c.symbol().to_string())
            .unwrap_or_default()
    }

    /// The foreground colour at `(x, y)` in a render buffer (`None` off the grid).
    fn cell_fg(buf: &ratatui::buffer::Buffer, x: u16, y: u16) -> Option<Color> {
        buf.cell((x, y)).map(|c| c.fg)
    }

    /// The `(x, y)` of the first painted cell where `needle` begins, scanned top-down in
    /// **screen columns** — a wide glyph left of it (the list's 🔷 icons) shifts a byte index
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

    #[test]
    fn force_confirm_modal_states_the_blast_radius_and_the_leak_warning() {
        // Blocking #1 ("do not oversell it"): the force-stop confirm modal must state BOTH
        // the blast-radius count AND, before `y`, what force does and does not do — it kills
        // the running work (the agent + its children die, so no orphaned side effect) but
        // abandons the wedged *thread*, which the service only reclaims once that thread
        // finishes on its own. A `y force`
        // key that over- or under-sells either half is exactly the failure this change and the
        // rip-out warn against. Asserted on the real render, so a future edit that drops
        // either honesty half fails.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 24u16);
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("noodles_dev", "kanban", false)],
        );
        m.request_confirm(ConfirmVerb::Force, vec!["noodles_dev".into()]);
        assert!(m.is_confirming());
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen = whole_buf(buf, w, h);
        // (1) the blast-radius count and the named target. A single target reads singular.
        assert!(
            screen.contains("Force-stop 1 stuck service?"),
            "the modal names the blast radius, singular for one: {screen}"
        );
        assert!(
            !screen.contains("service(s)"),
            "the count noun agrees with the number, no literal `(s)`: {screen}"
        );
        assert!(
            screen.contains("noodles_dev"),
            "the modal names the stuck service: {screen}"
        );
        // (2) the target line carries its status diamond, from the same `card_icon` resolver
        // the tree/list use — so the modal reads identically to the tree (🔷 for a running
        // clean service). Asserted same-row (the 2-cell emoji leaves a continuation cell).
        let icon = card_icon(&m.cards[0]);
        let target_row = (0..h)
            .map(|y| row_text(buf, y, w))
            .find(|line| line.contains("noodles_dev"))
            .expect("the target name renders on some row");
        assert!(
            target_row.contains(icon),
            "the target line carries its status diamond {icon}: {target_row:?}"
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
        // The confirm legend — bracket-free, keys whitened structurally.
        assert!(
            screen.contains("y force") && screen.contains("n cancel"),
            "the modal carries the y/n legend: {screen}"
        );
    }

    #[test]
    fn a_rebound_confirm_key_shows_in_the_modal() {
        // The confirm modal's accept/cancel glyphs come from the same
        // `confirm` scope `translate_confirm_key` dispatches on (slice 2 already proves the
        // dispatch half), so a rebind is advertised, not just obeyed. Driven through the real
        // render, and asserted for both verbs — force (`y force`) and run (`y run`).
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let keymap = keymap_of("keys { confirm { accept [ \"a\" ]; cancel [ \"v\" ] } }");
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
        // Under a total rebind neither hint set keeps a default glyph.
        let total = total_rebind();
        let keys = Keys::from(&total);
        assert_no_literal_key_survives(&confirm_hints(keys, "force"));
        assert_no_literal_key_survives(&confirm_hints(keys, "run"));
    }

    #[test]
    fn confirm_modal_whitens_keys_structurally_without_brackets() {
        // The last `[y]`-bracket holdout: the confirm modal now renders its accept/cancel
        // keys the same way the footers do — the `y`/`n` glyph whitens *structurally* (no
        // `[ ]` around it), and under NO_COLOR it degrades to the footers' BOLD marker so the
        // key stays legible with colour off. Target `noodles_dev` deliberately carries no `y`,
        // and neither does any of the force copy, so the sole `y` cell is the accept key.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 24u16);
        let seed = || {
            let mut m = DashboardModel::seed(
                "afkd.conf",
                Instant::now(),
                vec![CardModel::seed("noodles_dev", "kanban", false)],
            );
            m.request_confirm(ConfirmVerb::Force, vec!["noodles_dev".into()]);
            m
        };

        // Colour on: no cell holds a bracket, and the lone `y` key cell is bright white.
        let m = seed();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Ansi, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut y_cell: Option<(u16, u16)> = None;
        for y in 0..h {
            for x in 0..w {
                let g = glyph(buf, x, y);
                assert!(
                    g != "[" && g != "]",
                    "no bracket renders in the confirm modal at ({x},{y})"
                );
                if g == "y" {
                    assert!(y_cell.is_none(), "the `y` key is the only `y` on screen");
                    y_cell = Some((x, y));
                }
            }
        }
        let (yx, yy) = y_cell.expect("the accept key `y` renders");
        assert_eq!(
            cell_fg(buf, yx, yy),
            Some(Color::White),
            "the accept key whitens structurally under colour"
        );

        // Colour off: the `y` key stays distinguishable via the footers' BOLD marker.
        let m = seed();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let (yx, yy) = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .find(|&(x, y)| glyph(buf, x, y) == "y")
            .expect("the accept key `y` renders with colour off");
        assert!(
            buf.cell((yx, yy))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD),
            "the accept key stays legible via BOLD under NO_COLOR"
        );
    }

    #[test]
    fn run_confirm_modal_states_the_count_lists_names_and_skipped() {
        // The group-`t` run gate: the count in the title is authoritative, every eligible
        // name is listed, a bare `N skipped` line explains the shorter list, and the legend
        // reads `y run   n cancel` (bracket-free). Asserted on the real render.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 24u16);
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("groom_backlog", "kanban", false)],
        );
        m.request_confirm(
            ConfirmVerb::Run { skipped: 2 },
            vec!["groom_backlog".into(), "reindex".into()],
        );
        assert!(m.is_confirming());
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen = whole_buf(buf, w, h);
        assert!(
            screen.contains("Run 2 services?"),
            "the title states the authoritative count, plural for two: {screen}"
        );
        assert!(
            screen.contains("groom_backlog") && screen.contains("reindex"),
            "the modal lists every named target: {screen}"
        );
        assert!(
            screen.contains("2 skipped"),
            "the modal shows the bare skipped line: {screen}"
        );
        // A target present in `model.cards` carries its diamond (same `card_icon` resolver as
        // the tree); a target absent from `model.cards` (`reindex`) falls back to the bare
        // name with no glyph — the defensive no-prefix path from the card's Note.
        let icon = card_icon(&m.cards[0]);
        let rows: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
        let groom_row = rows
            .iter()
            .find(|line| line.contains("groom_backlog"))
            .expect("the seeded target renders on some row");
        assert!(
            groom_row.contains(icon),
            "the seeded target carries its status diamond {icon}: {groom_row:?}"
        );
        let reindex_row = rows
            .iter()
            .find(|line| line.contains("reindex"))
            .expect("the unseeded target renders on some row");
        assert!(
            !["🔹", "🔸", "🔷", "🔶", "▪️"]
                .iter()
                .any(|d| reindex_row.contains(d)),
            "a target absent from model.cards renders bare, no status glyph: {reindex_row:?}"
        );
        assert!(
            screen.contains("y run") && screen.contains("n cancel"),
            "the modal carries the run y/n legend: {screen}"
        );
    }

    /// How `s` reads back out of a rendered buffer: a double-width glyph claims two cells and
    /// the second stays the blank the buffer was cleared to, so the dump carries a placeholder
    /// space after it. Lets a test match a wide (CJK) name against the painted row.
    fn painted_form(s: &str) -> String {
        use unicode_width::UnicodeWidthChar;
        s.chars()
            .flat_map(|c| {
                let pad = (UnicodeWidthChar::width(c) == Some(2)).then_some(' ');
                std::iter::once(c).chain(pad)
            })
            .collect()
    }

    #[test]
    fn fanout_confirm_modals_state_verb_count_and_skipped() {
        // The four operator fan-out gates (`t`/`s`/`x`/`r` over >1 member) render through one
        // shared body, so they are asserted at parity over a *single* adversarial fixture —
        // a long snake_case name, a wide-CJK one, a name carrying combining marks, and one
        // absent from `model.cards` (the bare-name fallback) — rather than four hand-written
        // expected strings. Each verb must state its own word + the authoritative count, list
        // every target, carry the `N skipped` line, and legend `y <verb> all   n cancel`.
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
        for (verb, title, accept) in [
            (ConfirmVerb::Run { skipped: 2 }, "Run 4 services?", "y run"),
            (
                ConfirmVerb::Start { skipped: 2 },
                "Start 4 services?",
                "y start",
            ),
            (
                ConfirmVerb::Stop { skipped: 2 },
                "Stop 4 services?",
                "y stop",
            ),
            (
                ConfirmVerb::Restart { skipped: 2 },
                "Restart 4 services?",
                "y restart",
            ),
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
                let painted = painted_form(name);
                assert!(
                    rows.iter().any(|line| line.contains(&painted)),
                    "{verb:?}: the modal lists {name}: {screen}"
                );
            }
            assert!(
                screen.contains("2 skipped"),
                "{verb:?}: the modal shows the bare skipped line: {screen}"
            );
            assert!(
                screen.contains(accept) && screen.contains("n cancel"),
                "{verb:?}: the modal carries the {accept:?} legend: {screen}"
            );
            // A seeded target carries its status diamond (the same `card_icon` resolver as the
            // tree); the unseeded `reindex` falls back to the bare name.
            let cjk_row = rows
                .iter()
                .find(|line| line.contains(&painted_form("監視サービス")))
                .expect("the wide-CJK target renders on some row");
            assert!(
                cjk_row.contains(card_icon(&m.cards[1])),
                "{verb:?}: a seeded target carries its diamond: {cjk_row:?}"
            );
            let reindex_row = rows
                .iter()
                .find(|line| line.contains("reindex"))
                .expect("the unseeded target renders on some row");
            assert!(
                !["🔹", "🔸", "🔷", "🔶", "▪️"]
                    .iter()
                    .any(|d| reindex_row.contains(d)),
                "{verb:?}: a target absent from model.cards renders bare, no status glyph: {reindex_row:?}"
            );
        }
    }

    #[test]
    fn run_confirm_modal_caps_the_list_at_ten_names() {
        // A long group cannot list every name in a centered popup: the list caps at 10 names
        // plus a `… and N more` tail (the cap is in the content, not left to `Paragraph`
        // clipping), while the title's count stays authoritative over the whole eligible set.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 30u16);
        let names: Vec<String> = (0..12).map(|i| format!("svc_{i:02}")).collect();
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc_00", "kanban", false)],
        );
        m.request_confirm(ConfirmVerb::Run { skipped: 0 }, names);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let screen = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            screen.contains("Run 12 services?"),
            "the title counts the whole eligible set: {screen}"
        );
        // The first ten render; the eleventh/twelfth are folded into the tail.
        assert!(
            screen.contains("svc_09"),
            "the tenth name still renders: {screen}"
        );
        assert!(
            !screen.contains("svc_10") && !screen.contains("svc_11"),
            "names past the cap are not listed: {screen}"
        );
        assert!(
            screen.contains("… and 2 more"),
            "the capped tail names the overflow count: {screen}"
        );
        // skipped == 0 ⇒ no skipped line.
        assert!(
            !screen.contains("skipped"),
            "no skipped line when nothing was skipped: {screen}"
        );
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
            self.body
                .first()
                .map(String::as_str)
                .unwrap_or("")
                .trim_end()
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

    /// Locate the single popup in `buf` and read its frame back. `render_overlays` is a strict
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
                .to_string(),
            top_gutter,
            bottom_gutter,
            body: inner[top_gutter..inner.len() - bottom_gutter].to_vec(),
        }
    }

    /// The adversarial fan-out fixture the dialog sweep renders against: a long snake_case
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
                "disconnected" => DISCONNECTED_LINE.to_string(),
                // The force modal opens on its blast-radius heading, the fan-outs on their
                // first target (painted: a wide glyph claims two cells).
                "force" => "Force-stop 4 stuck services?".to_string(),
                _ => painted_form(&dialog_targets()[0]),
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
    fn fanout_confirm_lists_its_first_target_directly_under_the_gutter() {
        // The row two below the border is now the first target.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 24u16);
        let names: Vec<String> = (0..5).map(|i| format!("lunchbox::worker_{i}")).collect();
        let cards: Vec<CardModel> = names
            .iter()
            .map(|n| CardModel::seed(n, "kanban", false))
            .collect();
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), cards);
        m.request_confirm(ConfirmVerb::Start { skipped: 0 }, names.clone());
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..h).map(|y| row_text(buf, y, w)).collect();
        let top = rows
            .iter()
            .position(|r| r.contains('┌'))
            .expect("the popup's top border renders");
        // The gutter row holds nothing but the two side borders.
        assert!(
            rows[top + 1].replace('│', "").trim().is_empty(),
            "one blank gutter row under the top border: {:?}",
            rows[top + 1]
        );
        assert!(
            rows[top + 2].contains(&names[0]),
            "the first target sits directly under the single gutter row, not two rows down: \
             {:?}",
            rows[top + 2]
        );
    }

    #[test]
    fn dialog_list_items_share_one_indent() {
        // A listed item's indent comes from `DIALOG_ITEM_INDENT` alone. Over a fan-out
        // past `NAME_CAP`, every target row and the `… and N more` tail start at the *same*
        // column — the tail no longer hand-matches a literal — and both sit one indent right
        // of the flush `N skipped` note and the hint legend.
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
        // Title-case label guard — and the force modal's title agrees with its body on the
        // hyphen (`Force-stop`, the compound verb spelled as one word).
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 44u16);
        let probes = dialog_probes(w, h);
        let titles: Vec<&str> = probes.iter().map(|(_, p)| p.title.as_str()).collect();
        crate::legend::assert_sentence_case_titles(&titles);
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
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("groom_backlog", "kanban", false)],
        );
        m.request_confirm(ConfirmVerb::Force, vec!["groom_backlog".into()]);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let screen = whole_buf(terminal.backend().buffer(), w, h);
        assert!(
            screen.contains("Force-stop 1 stuck service?"),
            "the body keeps its hyphenated heading: {screen}"
        );
        assert!(
            !screen.contains("Force stop"),
            "title and body never disagree on the hyphen: {screen}"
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

    #[test]
    fn confirm_modal_pluralizes_the_service_noun_by_count() {
        // Every confirm arm agrees the count noun with the number: `service` for one,
        // `services` for many, and never the literal `(s)` template leak. Proves both
        // branches on the real render, for force and each of the four fan-out verbs.
        use crate::model::{CardModel, DashboardModel};
        use ratatui::backend::TestBackend;
        let (w, h) = (78u16, 24u16);
        let render = |verb: ConfirmVerb, targets: Vec<String>| {
            let mut m = DashboardModel::seed(
                "afkd.conf",
                Instant::now(),
                vec![CardModel::seed("alpha", "kanban", false)],
            );
            m.request_confirm(verb, targets);
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
                .unwrap();
            whole_buf(terminal.backend().buffer(), w, h)
        };

        let one = render(ConfirmVerb::Force, vec!["alpha".into()]);
        assert!(
            one.contains("Force-stop 1 stuck service?") && !one.contains("service(s)"),
            "force singular: {one}"
        );
        let two = render(ConfirmVerb::Force, vec!["alpha".into(), "beta".into()]);
        assert!(
            two.contains("Force-stop 2 stuck services?"),
            "force plural: {two}"
        );

        for (verb, word) in [
            (ConfirmVerb::Run { skipped: 0 }, "Run"),
            (ConfirmVerb::Start { skipped: 0 }, "Start"),
            (ConfirmVerb::Stop { skipped: 0 }, "Stop"),
            (ConfirmVerb::Restart { skipped: 0 }, "Restart"),
        ] {
            let one = render(verb.clone(), vec!["alpha".into()]);
            assert!(
                one.contains(&format!("{word} 1 service?"))
                    && !one.contains(&format!("{word} 1 services"))
                    && !one.contains("service(s)"),
                "{word} singular: {one}"
            );
            let two = render(verb, vec!["alpha".into(), "beta".into()]);
            assert!(
                two.contains(&format!("{word} 2 services?")),
                "{word} plural: {two}"
            );
        }
    }

    // ---- the backdrop recedes while a popup is up ---------------------------------

    /// The adversarial board the backdrop-recede tests dim: an **expanded** group carrying
    /// the wide-CJK `監視サービス`, the long `groom_backlog_and_reconcile_kanban` and the
    /// combining-mark `café_wörker`, plus a plain top-level `reindex` — over a **mix** of
    /// badges, so the backdrop holds real status hues, cells that are **already** `DIM` (the
    /// `::` separators of every namespaced member — its own stopped member is the *selected*
    /// row, whose recede lifts, [`stopped_recede`]) and a [`SELECTION_BG`] selection bar.
    /// The already-dim cells are what make the `|= DIM` union assertion non-trivial, and the
    /// bar is the one cell class where flattening the fg to `DarkGray` would have been wrong.
    fn recede_fixture() -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, group: &str, badge: Badge| {
            let mut c = CardModel::seed(name, "kanban", false);
            c.group = group.to_string();
            c.badge = badge;
            c
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("watch::監視サービス", "watch", Badge::Busy),
                card(
                    "watch::groom_backlog_and_reconcile_kanban",
                    "watch",
                    Badge::Stopped,
                ),
                card("watch::café_wörker", "watch", Badge::Crashed),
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
                vec!["watch::監視サービス".into(), "watch::café_wörker".into()],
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
                            // No popup body span sets
                            // `DIM` today. A future popup that legitimately wants a dim span
                            // relaxes *this* line; the parity assertion above is the durable
                            // half.
                            assert!(
                                !bc.modifier.contains(Modifier::DIM),
                                "{at} is inside the popup and must not carry the recede",
                            );
                        } else {
                            // The recede is `DIM` unioned in, and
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

    // ---- the two coloured arms differ only in hue ----------------------------------

    /// The adversarial board the depth differential paints: an **expanded** group carrying
    /// the wide-CJK `監視サービス` (`▶ Busy` — the accent), the long
    /// `groom_backlog_and_reconcile_kanban` (`□ Stopped` — the mute, plus the `::`
    /// separators' own dim), the combining-mark `café_wörker` (`✕ Crashed` — the alarm), a
    /// mid-transition `◌ Starting` sibling (the caution) and a `▷ Queued` one (the pre-run
    /// step, which is the accent's own hue at `ansi` and its own triple at 24-bit — so the
    /// differential covers the one role the two arms spell a different *number* of ways),
    /// over a plain top-level `● Idle` service. Between them every hue role but `Inherit`
    /// reaches a cell: the header's running dot is the `Ok` green, the footer's live keys
    /// are the bright, and the cursor puts the selection bar on a member row.
    ///
    /// Deliberately **not** [`recede_fixture`]: the popup tests' `popup_rect` geometry and
    /// row arithmetic are keyed to that board, and this one adds a row.
    fn depth_fixture() -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, group: &str, badge: Badge| {
            let mut c = CardModel::seed(name, "kanban", false);
            c.group = group.to_string();
            c.badge = badge;
            c
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("watch::監視サービス", "watch", Badge::Busy),
                card(
                    "watch::groom_backlog_and_reconcile_kanban",
                    "watch",
                    Badge::Stopped,
                ),
                card("watch::café_wörker", "watch", Badge::Crashed),
                card("watch::arming_probe", "watch", Badge::Starting),
                card("watch::待機_worker", "watch", Badge::Queued),
                card("reindex", "", Badge::Idle),
            ],
        );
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

    /// Every distinct `Color::Rgb` a buffer paints, on either axis. The vacuity guard reads
    /// the union of these across the surfaces: a differential over cells that carry no 24-bit
    /// colour at all would pass trivially.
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

    /// Assert one surface rendered at two depths is the **same render** bar its hues: same
    /// dimensions, and cell-for-cell the same symbol, the same cell width and the same
    /// modifiers. Only `fg`/`bg` may move — which is exactly the contract a depth switch
    /// signs, and what makes "`ansi` is byte-identical to yesterday" checkable rather than
    /// merely claimed. Also asserts the two really *did* differ somewhere, so a colourless
    /// surface cannot pass this as a no-op.
    fn assert_only_the_hue_moved(
        case: &str,
        ansi: &ratatui::buffer::Buffer,
        rgb: &ratatui::buffer::Buffer,
    ) {
        assert_eq!(
            ansi.area, rgb.area,
            "{case}: the two depths size the same grid"
        );
        let mut moved = 0usize;
        for (i, (a, r)) in ansi.content().iter().zip(rgb.content().iter()).enumerate() {
            let at = format!("{case}: cell #{i}");
            assert_eq!(r.symbol(), a.symbol(), "{at}: the symbol moved");
            assert_eq!(r.cell_width(), a.cell_width(), "{at}: the cell width moved");
            assert_eq!(r.modifier, a.modifier, "{at}: the modifiers moved");
            moved += usize::from((r.fg, r.bg) != (a.fg, a.bg));
        }
        assert!(
            moved > 0,
            "{case}: the RGB arm repainted nothing — the differential would be vacuous"
        );
    }

    #[test]
    fn the_two_coloured_arms_differ_only_in_hue() {
        use ratatui::backend::TestBackend;
        // Wide and tall enough for the long name to render unclipped and for the tallest
        // overlay (the help legend) to centre.
        let (w, h) = (110u16, 32u16);
        let mut seen: std::collections::BTreeSet<(u8, u8, u8)> = std::collections::BTreeSet::new();

        // --- list + footer, help overlay, confirm modal --------------------------------
        // Each model's `list_view` is computed **once** and drawn at both depths, so nothing
        // clock-derived (an elapsed, a countdown) can drift between the two renders and be
        // mistaken for a hue difference.
        let list_cases: Vec<(&str, DashboardModel)> = {
            let plain = depth_fixture();
            let mut help = depth_fixture();
            help.apply_intent(UiIntent::HelpToggle);
            let mut confirm = depth_fixture();
            confirm.request_confirm(
                ConfirmVerb::Force,
                vec!["watch::監視サービス".into(), "watch::café_wörker".into()],
            );
            vec![
                ("list+footer", plain),
                ("help overlay", help),
                ("confirm modal", confirm),
                // The `Queues` section, which `depth_fixture` sets no lane on at all: its
                // capacity bar's three hues are coloured cells the other three cases never paint.
                ("queues section", stamped_queue_board(w)),
            ]
        };
        for (what, m) in &list_cases {
            let view = list_view(m, m.started, stock());
            let draw = |palette: Palette| {
                let mut state = TableState::default();
                state.select(view.selected);
                Terminal::new(TestBackend::new(w, h))
                    .unwrap()
                    .draw(|frame| {
                        render_list(frame, &view, &mut state, m.run_state, palette);
                        finish_frame(frame, m, palette, stock());
                    })
                    .unwrap()
                    .buffer
                    .clone()
            };
            let (ansi, rgb) = (draw(Palette::Ansi), draw(Palette::Rgb));
            assert_only_the_hue_moved(what, &ansi, &rgb);
            seen.extend(rgb_hues(&rgb));
        }

        // --- info page ------------------------------------------------------------------
        {
            let mut m = depth_fixture();
            m.select_index(row_index_of(&m, "監視サービス"));
            m.apply_intent(UiIntent::InfoToggle);
            let view = info_view(&m, m.started + Duration::from_secs(8), stock())
                .expect("the info view is open");
            let draw = |palette: Palette| {
                Terminal::new(TestBackend::new(w, h))
                    .unwrap()
                    .draw(|frame| {
                        render_info(frame, &view, palette);
                        finish_frame(frame, &m, palette, stock());
                    })
                    .unwrap()
                    .buffer
                    .clone()
            };
            let (ansi, rgb) = (draw(Palette::Ansi), draw(Palette::Rgb));
            assert_only_the_hue_moved("info", &ansi, &rgb);
            seen.extend(rgb_hues(&rgb));
        }

        // --- the run view: the tree pane and the log pane, each under its own header ------
        for focus in [Pane::Tree, Pane::Log] {
            let mut m = split_fixture(focus);
            let footer = run_footer_of(&m);
            let geom = split_geom(&m, w, h);
            m.set_tree_viewport(geom.tree_body_h);
            m.set_log_viewport(geom.log_body_h);
            m.set_log_content_width(geom.log_content_w);
            let now = Instant::now();
            let tree = treeview::tree_view(&m, geom.tree_body_h, tree_stamp(), geom.tree_content_w)
                .expect("a tree view");
            let log = log_view(&m, now, geom.log_body_h, geom.log_content_w).expect("a log view");
            let card = m.tree_card().expect("the run service");
            let header = layout::service_row(&m, card, "", layout::NameStyle::Qualified, now);
            let cols: Vec<Column> = visible_columns(w).collect();
            let draw = |palette: Palette| {
                Terminal::new(TestBackend::new(w, h))
                    .unwrap()
                    .draw(|frame| {
                        render_split(frame, &header, &cols, &tree, &log, &footer, focus, palette);
                        finish_frame(frame, &m, palette, stock());
                    })
                    .unwrap()
                    .buffer
                    .clone()
            };
            let (ansi, rgb) = (draw(Palette::Ansi), draw(Palette::Rgb));
            let what = format!("run view ({focus:?} pane)");
            assert_only_the_hue_moved(&what, &ansi, &rgb);
            seen.extend(rgb_hues(&rgb));
        }

        // --- the vacuity guard -----------------------------------------------------------
        // Every hue role but `Inherit` (which is the terminal's own fg in both arms, by
        // design) reached a cell somewhere across the six renders above. Without this, "the
        // buffers are equal except for colour" is trivially true of two colourless grids.
        for role in [
            Hue::Accent,
            Hue::AccentDim,
            Hue::Caution,
            Hue::Alarm,
            Hue::Ok,
            Hue::Idle,
            Hue::Muted,
            Hue::Bright,
            Hue::Selection,
        ] {
            let Some(Color::Rgb(r, g, b)) = Palette::Rgb.hue(role) else {
                panic!("{role:?} has a 24-bit spelling");
            };
            assert!(
                seen.contains(&(r, g, b)),
                "{role:?} (#{r:02x}{g:02x}{b:02x}) is painted by no surface — the differential \
                 would not cover it; painted: {seen:?}"
            );
        }
        // And `Inherit` really is the untinted `Reset` in the RGB arm, not a triple.
        assert_eq!(Palette::Rgb.hue(Hue::Inherit), Some(Color::Reset));
    }

    #[test]
    fn no_color_flattens_every_requested_palette() {
        use ratatui::backend::TestBackend;
        let (w, h) = (110u16, 32u16);

        // The pure leg: `NO_COLOR` outranks the config, whatever the config asked for. This
        // is the precedence `NO_COLOR` → `top { color }` → `ansi`, asserted at the one place
        // that enforces it.
        let no_color = no_color_disables(Some(OsStr::new("1")));
        assert!(no_color, "a present, non-empty NO_COLOR suppresses colour");
        for requested in [Palette::Plain, Palette::Ansi, Palette::Rgb] {
            assert_eq!(
                resolve_depth(requested, no_color),
                Palette::Plain,
                "NO_COLOR flattens a requested {requested:?}"
            );
            assert_eq!(
                resolve_depth(requested, false),
                requested,
                "without NO_COLOR the requested {requested:?} is what paints"
            );
        }

        // The buffer leg, over the adversarial board: a session that asked for `truecolor`
        // and a session that asked for `ansi` paint the **same** grid once `NO_COLOR` has
        // flattened both — cell for cell, hues included. So the operator's config cannot
        // reintroduce a colour the environment refused.
        let m = depth_fixture();
        let view = list_view(&m, m.started, stock());
        let draw = |requested: Palette| {
            let palette = resolve_depth(requested, no_color);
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
        let (from_ansi, from_rgb) = (draw(Palette::Ansi), draw(Palette::Rgb));
        assert_eq!(from_ansi.area, from_rgb.area);
        for (i, (a, r)) in from_ansi
            .content()
            .iter()
            .zip(from_rgb.content().iter())
            .enumerate()
        {
            assert_eq!(
                (r.symbol(), r.fg, r.bg, r.modifier),
                (a.symbol(), a.fg, a.bg, a.modifier),
                "cell #{i}: `color truecolor` changed the NO_COLOR render"
            );
        }
        // And that shared render is today's: no background anywhere, and the only foreground
        // any cell carries is the receded-cell mute — the one hue afkd paints under
        // `NO_COLOR` too, by the decision [`recede_style`] records. Nothing 24-bit reaches
        // the grid, whatever was requested.
        let mute = Palette::Plain.always_hue(Hue::Muted);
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
        // dropped, since the prose still names the old colours where it explains them.
        const SRC: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/shell.rs"));
        const MARKER: &str = "#[cfg(test)]\nmod tests {";
        let (production, _) = SRC
            .split_once(MARKER)
            .expect("the test module marker still starts the colocated tests");
        // Anti-vacuity: a moved or reworded marker must not silently empty the scan.
        let lines: Vec<&str> = production.lines().collect();
        assert!(
            lines.len() > 3_000,
            "the scanned slice is the whole production half, not a stub: {} lines",
            lines.len()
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

        // The same model painted on a terminal that never had a popup up. Compared over the
        // **backend** buffer, which is the one carrying state across frames — the frame
        // buffer is reset before every draw, so residue can only show itself here.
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

    #[test]
    fn backdrop_recede_is_the_dim_half_of_the_house_recede() {
        // Pure. The backdrop takes the shared `DIM` of `recede_style` and *none* of its fg, so
        // the board's status hues and its selection bar survive a modal — and so a future edit
        // that gives the backdrop its own weight vocabulary fails here rather than silently
        // forking the codebase's one "this recedes" notion in two.
        assert_eq!(BACKDROP_RECEDE.add_modifier, Modifier::DIM);
        assert_eq!(BACKDROP_RECEDE.sub_modifier, Modifier::empty());
        assert_eq!(
            (BACKDROP_RECEDE.fg, BACKDROP_RECEDE.bg),
            (None, None),
            "a whole-frame recede sets no colour of its own"
        );
        assert_eq!(
            BACKDROP_RECEDE.add_modifier,
            recede_style(true, false, Palette::Plain).add_modifier,
            "it is literally the house recede's DIM, at frame granularity"
        );
    }

    /// A realistic 32-second host-load window for the strip tests (ADR-0080), oldest → newest:
    /// a box that pulled a large clone and settled, ending on a busy-but-not-pegged reading —
    /// 9.7G of 16G resident, the receive rate decayed from 4 MiB/s to 1.2M/s and the transmit
    /// rate flat at the ack rate. Real magnitudes rather than round placeholders, and a real
    /// *history*: the strip's lanes are drawn from the model's own ring, so a fixture of one
    /// sample would paint one cell and a row of blanks.
    ///
    /// Note that a model handed to `render_list_buf*` also needs
    /// `set_list_content_width(list_content_width(w))`: those helpers deliberately do not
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

    /// Push that window onto `m` one second apart, ending at the instant the render helpers
    /// use for `now` (`m.started`) — the app's own one-write-site fold, replayed.
    fn seed_load_history(m: &mut crate::model::DashboardModel) -> Vec<crate::model::HostLoad> {
        let (window, started) = (load_window_fixture(), m.started);
        for (i, load) in window.iter().enumerate() {
            let age = std::time::Duration::from_secs((window.len() - 1 - i) as u64);
            m.set_host_load(*load, started - age);
        }
        window
    }

    /// Render the list view of `m` to a `TestBackend` of `w`×`h`, with a fresh
    /// [`TableState`] (the common case).
    fn render_list_buf(
        m: &crate::model::DashboardModel,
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
        m: &crate::model::DashboardModel,
        w: u16,
        h: u16,
        palette: Palette,
        state: &mut TableState,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use crate::layout::list_view;
        use ratatui::backend::TestBackend;
        let now = m.started;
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
            .draw(|frame| render_list(frame, &view, state, m.run_state, palette))
            .unwrap();
        terminal
    }

    #[test]
    fn list_content_width_is_the_full_terminal_width() {
        // With the selection marker gone, no highlight gutter is carved off the left: the peek's
        // full-width budget (and the overpaint rect width) is the whole terminal width, whose
        // right edge is exactly where the run tree flushes its rail.
        assert_eq!(list_content_width(120), 120);
        assert_eq!(list_content_width(80), 80);
        assert_eq!(list_content_width(1), 1);
    }

    #[test]
    fn a_peeked_service_renders_a_dim_indented_activity_line() {
        // The service-tree third expand level, observed end-to-end through the real list
        // render: an expanded service's activity peek paints a dim, body-bar-indented line
        // carrying its trace label (`⚙ tools/bcx`), beneath the service and skipped by the
        // cursor (it is never the `> `-marked selected row).
        use crate::model::{CardModel, DashboardModel};
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)], // top-level (un-namespaced)
        );
        m.apply_trace(
            "svc",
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
        m.select_initial(); // row 0 — the service
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek it
        let (w, h) = (120u16, 12u16);
        // Stamp the full list content width exactly as `draw_list` does, so the peek renders its
        // real (untruncated-at-this-width) line rather than a bare `…`.
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let py = (0..h)
            .find(|&y| row_text(buf, y, w).contains("tools/bcx"))
            .expect("the peek's activity line renders");
        // A cell within the peek line is dim (the ambient-glance style) — the peek is not the
        // selected row (the cursor rests on the service above), so it carries no selection bar.
        let sx = first_glyph_col(buf, py, w, "/").expect("the `/` of tools/bcx renders");
        assert!(
            !cell_mod(buf, sx, py).contains(Modifier::REVERSED),
            "the peek row carries no selection bar: {:?}",
            row_text(buf, py, w)
        );
        // A cell within the peek line is dim (the ambient-glance style).
        assert!(
            cell_mod(buf, sx, py).contains(Modifier::DIM),
            "the peek line renders dim: {:?}",
            row_text(buf, py, w)
        );
    }

    #[test]
    fn a_peeked_grouped_members_bar_aligns_under_its_icon() {
        // A whole-buffer column scan proves the alignment the gutter math promises, end to end
        // (model → row → gutter → paint).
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
            card.group = "web.conf".to_string();
            card.badge = Badge::Idle; // hold the small 🔹 diamond (2-cell default icon)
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
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        while m.selected_card().map(|c| c.name.as_str()) != Some("nightly") {
            m.apply_intent(crate::model::UiIntent::SelectDown);
        }
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        // The member row paints the 2-cell 🔹 diamond, a space, then the name; the peek's body
        // bar (`▏ `) hangs off the icon's last cell. Scan for the diamond and the bar in the real
        // buffer.
        let name_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly"))
            .expect("the member row renders");
        let peek_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("tools/bcx"))
            .expect("the peek row renders");
        let name_x = text_col(buf, name_y, w, "nightly").expect("the member name renders");
        let icon_x =
            first_glyph_col(buf, name_y, w, crate::layout::DEFAULT_ICON).expect("the 🔹 renders");
        // The body bar sits under the icon's **last** cell (`icon_x + 1` for a 2-cell diamond),
        // which is `name_x − 2` — only the icon's second cell and the separator space sit to the
        // bar's right, so the content just past the 2-cell `▏ ` bar lands exactly on the name.
        let bar_x = first_glyph_col(buf, peek_y, w, "▏").expect("the body bar renders");
        assert_eq!(
            bar_x,
            icon_x + 1,
            "the body bar descends from the icon's last cell (icon col {icon_x}, bar col {bar_x}): {:?} / {:?}",
            row_text(buf, name_y, w),
            row_text(buf, peek_y, w)
        );
        assert_eq!(
            bar_x + crate::layout::TREE_BODY_BAR.width() as u16,
            name_x,
            "the peek content starts under the name (name col {name_x}, bar col {bar_x}): {:?} / {:?}",
            row_text(buf, name_y, w),
            row_text(buf, peek_y, w)
        );
    }

    #[test]
    fn a_peeked_service_renders_the_metadata_rail_end_to_end() {
        // The metadata rail (ADR-0068/ADR-0070), observed through the real list render: a
        // peeked **closed** Cmd's activity line carries its OUT (`14 ln`), TOOK (`1.2s`), and
        // ST (`✓`) beside the label — the same rail the `o` tree paints, not just the label.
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
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek it
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(list_content_width(w));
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
    }

    /// Seed the three-service [`multi_service_model`] and give the **last** service (`charlie`)
    /// a finished run — a `Workflow` container with three closed `Cmd` children (the newest
    /// labelled `LASTLEAF`) — so its expanded peek is a multi-row branch (the workflow ancestor
    /// plus three leaves) whose tail is `LASTLEAF`. Returned selected-on-`charlie` and expanded,
    /// so the caller renders the exact repro: the last service's peek tail sits below the last
    /// selectable row. `set_list_content_width` is left to the render helper's caller.
    fn last_service_peeked_model() -> crate::model::DashboardModel {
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
    fn last_service_peek_tail_scrolls_into_view() {
        // Expand the **last** service's peek under a viewport shorter than
        // `service_row + peek`, and the trailing peek row (`LASTLEAF`) is dragged into the drawn
        // body — the list has no scroll of its own, so nothing but this offset bias reveals it.
        // The selected service stays visible (never scrolled off the top).
        // Observed through the real list render on the realistic rich fixture (a workflow branch
        // with three leaves), not a one-line placeholder.
        let mut m = last_service_peeked_model();
        // A short viewport: charlie (1) + its peek (workflow ancestor + 3 leaves = 4) is 5 rows,
        // but the whole list (alpha, bravo, charlie, + 4 peek = 7 body rows) does not fit, so the
        // offset must advance to reveal the tail.
        // Tall enough that the categorised footer leaves the 6 body rows this test is about —
        // at 150 columns that footer is the ladder's one-row rung, so `h` is sized against
        // *that* shape rather than the footer being trimmed to fit. One taller than it used to
        // be, because the list's title band grew a row for the host-load strip
        // (`LIST_TITLE_ROWS`, ADR-0080): the fixture keeps its 6 body rows, so the offset bias
        // this test measures is the same one it always measured.
        let (w, h) = (150u16, 11u16);
        m.set_list_content_width(list_content_width(w));
        // Read through the body band, never the whole buffer: the column-header row and the
        // peek rails outside it would satisfy a needle on their own strength.
        let body = body_rows(&m, m.started, w, h).join("\n");
        assert!(
            body.contains("LASTLEAF"),
            "the last peek row is dragged into the drawn body: {body:?}"
        );
        assert!(
            body.contains("charlie"),
            "the selected service stays visible — not scrolled off the top: {body:?}"
        );
        // Prove the offset actually advanced (the test isn't vacuous): the first service scrolled
        // off the top of the body.
        assert!(
            !body.contains("alpha"),
            "the body scrolled past the top service: {body:?}"
        );
    }

    #[test]
    fn an_unexpanded_last_service_keeps_the_top_of_the_list() {
        // Selection-follows for a **normal** (unexpanded) row is unchanged — with no peek
        // run beneath the selected last service, the offset is never biased, so the natural
        // top-of-list frame renders (alpha still visible, no spurious down-scroll). This is the
        // `peek_floor_offset` → `None` path, observed through the real render.
        use crate::model::UiIntent;
        let mut m = multi_service_model();
        m.select_initial();
        m.apply_intent(UiIntent::SelectLast); // onto `charlie`, but do NOT expand
                                              // Tall enough to leave the same 6 body rows under the categorised footer's grid —
                                              // one taller than before, matching its sibling above, since the list band took a
                                              // row for the host-load strip (`LIST_TITLE_ROWS`).
        let (w, h) = (120u16, 13u16);
        m.set_list_content_width(list_content_width(w));
        // The body band, not the whole buffer — the surfaces outside it carry names too.
        let body = body_rows(&m, m.started, w, h).join("\n");
        // All three services fit and render from the top — no bias moved the offset.
        for name in ["alpha", "bravo", "charlie"] {
            assert!(
                body.contains(name),
                "the unexpanded frame shows {name} from the top of the list: {body:?}"
            );
        }
    }

    #[test]
    fn peek_floor_offset_biases_only_a_peek_run_below_the_floor() {
        // The offset math, proven independently of ratatui: a selected service with a trailing
        // peek run below the floor returns a `Some(want)` bounded by both the service index and
        // `tail + 1 - body_rows`; no peek run returns `None`; a peek run that already fits returns
        // a floor the caller (`want > offset`) leaves alone.
        let svc = |kind: RowKind| Row {
            name_range: 0..0,
            service: String::new(),
            name: String::new(),
            trigger: String::new(),
            liveness: String::new(),
            liveness_stale: false,
            next: String::new(),
            next_far: false,
            kind,
        };
        let service = || {
            svc(RowKind::Service {
                badge: crate::model::Badge::Idle,
                orphan: false,
                stale: false,
                elapsed: None,
            })
        };
        let peek = || {
            svc(RowKind::Peek {
                status: Some(crate::tracetree::NodeStatus::Ok),
            })
        };
        // alpha, bravo, charlie(sel=2) + a 4-row peek run (indices 3..=6). tail = 6.
        let rows: Vec<Row> = vec![
            service(),
            service(),
            service(),
            peek(),
            peek(),
            peek(),
            peek(),
        ];
        // (a) body_rows = 5: the whole charlie block (service + 4 peek) fits, so `want` is the
        // service index (the cap), not the deeper `tail + 1 - body_rows = 2` — here they coincide
        // at 2, and the cap guarantees the service stays visible.
        assert_eq!(peek_floor_offset(&rows, 2, 5), Some(2));
        // A taller body needs less scroll: body_rows = 6 → want = tail + 1 - 6 = 1 (< the cap 2).
        assert_eq!(peek_floor_offset(&rows, 2, 6), Some(1));
        // A body tall enough to already show the tail from offset 0 → want saturates to 0, so the
        // caller (`want > offset`) never bumps.
        assert_eq!(peek_floor_offset(&rows, 2, 7), Some(0));
        // (b) no peek run beneath the selected row → `None` (nothing to bias).
        assert_eq!(peek_floor_offset(&rows, 0, 5), None);
        assert_eq!(peek_floor_offset(&rows, 1, 5), None);
        // (c) the `want` is never past the service, even for a peek far taller than the body — the
        // service must stay visible (the pathological peek > body case overflows the tail, not the
        // service).
        assert_eq!(peek_floor_offset(&rows, 2, 1), Some(2));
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
                // single dim run: exactly 2 spans (dim prefix + ST), byte-identical to before.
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

    #[test]
    fn peek_row_spans_keeps_the_group_guide_undimmed() {
        // A **grouped** member's peek splits into three spans — the leading
        // group-continuation guide at the *same* full weight a service row's `├─`/`└─` reads, the
        // peek body dim, the ST glyph its status hue — so the `│` list-tree column reads unbroken
        // across the peeked service. The
        // fixture mirrors a real grouped gutter: `TREE_GUIDE_BAR` + a 1-cell icon reserve
        // (guide run), then `▏ ` body bar + connector + label + right-flushed rail, ending with
        // the status glyph. The connector run itself embeds an earlier `▏ `-free label, but the
        // guide is peeled at the **first** body bar regardless.
        use crate::layout::TREE_GUIDE_BAR;
        let guide = format!("{TREE_GUIDE_BAR} "); // `│  ` + a 1-cell (icon_width 2) reserve
        for status in [NodeStatus::Ok, NodeStatus::Failed, NodeStatus::Running] {
            let g = status_glyph(status, false);
            let body = format!("{TREE_BODY_BAR}└─ 🤖 selfdev_builder …   0 ln  1.9s  ");
            let service = format!("{guide}{body}{g}");
            for palette in [Palette::Plain, Palette::Ansi] {
                let line = peek_row_spans(&service, status, palette);
                assert_eq!(
                    line.spans.len(),
                    3,
                    "a grouped peek splits into guide + dim body + ST (palette={palette:?})"
                );
                // Span 0 — the group guide, at the shared connector style, so it reads the same
                // weight as the sibling service rows' connectors above and below. Asserted
                // against the *other* surface's output, not a hand-written expectation: the peek
                // guide and a service row's `├─` are provably one style.
                let guide_span = &line.spans[0];
                assert_eq!(
                    guide_span.content.as_ref(),
                    guide.as_str(),
                    "the guide run is peeled off ahead of the first `▏ ` body bar"
                );
                assert!(
                    !guide_span.style.add_modifier.contains(Modifier::DIM),
                    "the group guide is NOT dimmed (palette={palette:?})"
                );
                let sibling_cell = format!("{TREE_CONNECTOR_MID}🤖   selfdev_builder");
                let sibling = service_prefix_spans(
                    &sibling_cell,
                    sibling_cell.len() - "selfdev_builder".len()..sibling_cell.len(),
                    false,
                    palette,
                );
                assert_eq!(
                    guide_span.style, sibling[0].style,
                    "the peek guide and a service row's connector are one style (palette={palette:?})"
                );
                // Span 1 — the peek body (from `▏ ` on), dim.
                let body_span = &line.spans[1];
                assert!(
                    body_span.content.starts_with(TREE_BODY_BAR),
                    "the body span begins at the `▏ ` body bar: {:?}",
                    body_span.content
                );
                assert_eq!(
                    body_span.style,
                    peek_line_style(false, palette),
                    "the peek body rides the dim peek style (palette={palette:?})"
                );
                if palette.on() {
                    // The split now separates two *live* legs, not just a modifier: the body
                    // carries the recede's `DarkGray` while the guide keeps the connector's
                    // full-weight `Reset`, so the fgs must differ.
                    assert_ne!(
                        guide_span.style.fg, body_span.style.fg,
                        "the body's recede fg does not bleed onto the group guide"
                    );
                }
                // Span 2 — the ST glyph, the shared status cell (unchanged hue).
                assert_eq!(
                    line.spans.last().unwrap(),
                    &status_cell(status, false, false, palette),
                    "the ST span is the shared status_cell for {status:?} (palette={palette:?})"
                );
            }
        }
    }

    #[test]
    fn a_peeked_non_last_grouped_member_keeps_the_guide_bright() {
        // Peek a **non-last** grouped member (drawn with a `├─`
        // connector, so a `│` group guide continues down its peek rows) and scan the buffer —
        // the `│` continuation column reads at the *same* (non-dim) weight on the peek rows as on
        // the sibling service rows immediately above and below. The column is unbroken; only the
        // peek body recedes. Rendered with `color = false`, so this is also the `NO_COLOR` leg:
        // there the connector carries no cue at all, it is simply the plain terminal weight.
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
            card.group = "web.conf".to_string();
            card.badge = Badge::Idle;
        }
        // Give the **first** member (`deploy`, drawn with `├─` so a `│` guide continues below it)
        // an activity node to peek.
        m.apply_trace(
            "deploy",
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
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the `web.conf` header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand the group
        while m.selected_card().map(|c| c.name.as_str()) != Some("deploy") {
            m.apply_intent(crate::model::UiIntent::SelectDown);
        }
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek `deploy`
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        // The continuation column runs straight down through the group's members: the connector's
        // first cell reads `├` on the peeked `deploy` service row, `│` on its peek rows below, and
        // `└` on the last sibling `nightly` — all the same column, all the same weight when the
        // column reads unbroken. Anchor the column on `deploy`'s `├─` connector.
        let deploy_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("deploy"))
            .expect("the peeked member row renders");
        let sibling_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("nightly"))
            .expect("the last sibling member row renders");
        let guide_x = first_glyph_col(buf, deploy_y, w, "├").expect("the `├` connector renders");
        // The peek rows sit between the peeked service and the sibling below: rows carrying the
        // body bar `▏` under `deploy`.
        let peek_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("tools/bcx"))
            .expect("the peek row renders");
        // The guide column carries a `│` continuation on the peek row (the group tree runs through
        // it while `nightly` still follows below).
        assert!(
            glyph(buf, guide_x, peek_y).contains('│'),
            "the peek row carries the `│` continuation at the guide column: {:?}",
            row_text(buf, peek_y, w)
        );
        // No cell of the column is dim — the unbroken column runs one full weight top to bottom.
        for (y, what) in [
            (deploy_y, "the peeked service row's `├` connector"),
            (sibling_y, "the sibling service row's `└` connector"),
            (peek_y, "the peek row's `│` guide"),
        ] {
            assert!(
                !cell_mod(buf, guide_x, y).contains(Modifier::DIM),
                "{what} is NOT dimmed: {:?}",
                row_text(buf, y, w)
            );
        }
        // The two genuinely unselected cells read *identically* across the service→peek boundary.
        assert_eq!(
            (
                cell_fg(buf, guide_x, sibling_y),
                cell_mod(buf, guide_x, sibling_y)
            ),
            (
                cell_fg(buf, guide_x, peek_y),
                cell_mod(buf, guide_x, peek_y)
            ),
            "the sibling connector and the peek guide read one weight: {:?}",
            row_text(buf, peek_y, w)
        );
        // `deploy` is the *selected* row, so under `NO_COLOR` its whole line is REVERSED — that
        // union is its **only** difference from its siblings' connectors, not a weight change.
        assert_eq!(
            cell_mod(buf, guide_x, deploy_y),
            cell_mod(buf, guide_x, sibling_y) | Modifier::REVERSED,
            "the selected row's connector differs only by the row's own selection cue"
        );
        // The peek body still recedes: the `/` of `tools/bcx` is dim.
        let bx = first_glyph_col(buf, peek_y, w, "/").expect("the `/` of tools/bcx renders");
        assert!(
            cell_mod(buf, bx, peek_y).contains(Modifier::DIM),
            "the peek body still reads dim: {:?}",
            row_text(buf, peek_y, w)
        );
    }

    #[test]
    fn a_colored_peek_body_recedes_on_dark_gray_while_the_guide_stays_full_weight() {
        // Observed end-to-end under **color**: the peek body's recede rides both rungs — the
        // `DIM` *and* `recede_style`'s `DarkGray` fg — while the group's `│` guide keeps the
        // connector's full-weight `Reset`, so the two legs land on the body alone. The peeked
        // label is deliberately awkward — wide CJK + an emoji + an em dash, under an accented
        // service name — so the recede is scanned on a double-width glyph's cell too, not only
        // on a tidy ASCII placeholder.
        use crate::model::{Badge, CardModel, DashboardModel};
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("déploy", "manual", false),
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "web.conf".to_string();
            card.badge = Badge::Idle;
        }
        m.apply_trace(
            "déploy",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: "🤖 生成 report — tools/bcx --locked".into(),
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
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial(); // row 0 — the `web.conf` header
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand the group
        while m.selected_card().map(|c| c.name.as_str()) != Some("déploy") {
            m.apply_intent(crate::model::UiIntent::SelectDown);
        }
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek `déploy`
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Ansi);
        let buf = terminal.backend().buffer();
        let deploy_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("déploy"))
            .expect("the peeked member row renders");
        let peek_y = (0..h)
            .find(|&y| row_text(buf, y, w).contains("report"))
            .expect("the peek row renders");
        let guide_x = first_glyph_col(buf, deploy_y, w, "├").expect("the `├` connector renders");
        assert!(
            glyph(buf, guide_x, peek_y).contains('│'),
            "the peek row carries the `│` continuation at the guide column: {:?}",
            row_text(buf, peek_y, w)
        );
        // The guide keeps the connector's own full weight — no recede fg, no dim.
        assert_eq!(
            (
                cell_fg(buf, guide_x, peek_y),
                cell_mod(buf, guide_x, peek_y)
            ),
            (Some(Color::Reset), Modifier::empty()),
            "the group guide stays at full weight under color: {:?}",
            row_text(buf, peek_y, w)
        );
        // The body — scanned at the body bar, on a double-width CJK cell, at the em dash, and on
        // the ASCII tail past the wide glyphs — carries both rungs, from the one shade knob.
        let expected = recede_style(true, false, Palette::Ansi);
        for g in ["▏", "生", "—", "b"] {
            let x = first_glyph_col(buf, peek_y, w, g)
                .unwrap_or_else(|| panic!("the peek body's {g:?} renders"));
            assert_eq!(
                (cell_fg(buf, x, peek_y), cell_mod(buf, x, peek_y)),
                (expected.fg, expected.add_modifier),
                "the peek body recedes on DIM + the shared DarkGray at {g:?}: {:?}",
                row_text(buf, peek_y, w)
            );
        }
    }

    #[test]
    fn a_grouped_empty_peek_keeps_the_guide_bright() {
        // A grouped **non-last** member with no captured activity shows the `empty`
        // placeholder under a `│` group guide. The guide reads plain (neither DIM nor ITALIC) like
        // every other cell of that column, while the placeholder body still reads its
        // deliberate-absence dim+italic — both fall on the body alone.
        use crate::model::{Badge, CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy", "manual", false), // no trace → empty peek
                CardModel::seed("nightly", "manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "web.conf".to_string();
            card.badge = Badge::Idle;
        }
        // The board boots flat (ADR-0066 amendment) and this test renders the grouped tree, so
        // flip it; the group stamps land after `seed`, so the collapse set is empty.
        m.apply_intent(crate::model::UiIntent::ViewToggle);
        m.select_initial();
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // expand the group
        while m.selected_card().map(|c| c.name.as_str()) != Some("deploy") {
            m.apply_intent(crate::model::UiIntent::SelectDown);
        }
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek `deploy` → empty placeholder
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let py = (0..h)
            .find(|&y| row_text(buf, y, w).contains("empty"))
            .expect("the empty placeholder renders");
        let text = row_text(buf, py, w);
        // The `│` guide on the placeholder row is plain: neither dim nor italic.
        let guide_x = first_glyph_col(buf, py, w, "│").expect("the `│` guide renders");
        assert!(
            !cell_mod(buf, guide_x, py).contains(Modifier::DIM),
            "the empty peek's `│` guide is NOT dimmed: {text:?}"
        );
        assert!(
            !cell_mod(buf, guide_x, py).contains(Modifier::ITALIC),
            "the empty peek's `│` guide is NOT italicised: {text:?}"
        );
        // The placeholder body keeps its deliberate-absence dim+italic (the `e` of `empty`).
        let ex = first_glyph_col(buf, py, w, "e").expect("the `e` of empty renders");
        assert!(
            cell_mod(buf, ex, py).contains(Modifier::DIM),
            "the `empty` placeholder body stays dim: {text:?}"
        );
        assert!(
            cell_mod(buf, ex, py).contains(Modifier::ITALIC),
            "the `empty` placeholder body stays italic: {text:?}"
        );
    }

    #[test]
    fn peek_st_hue_matches_the_tree_for_the_same_node() {
        // The *same* closed Cmd node rendered two ways — expanded as an inline peek (list) and as
        // a run tree — must carry the identical status hue on its ST glyph, the value the tree has
        // always shown. This drives `render_peek_rails` end-to-end (it must read the shared
        // `status_cell`), not just the pure helper.
        use afkd_engine::trace::NodeStatus as EngineNodeStatus;
        for (engine, status) in [
            (EngineNodeStatus::Ok, NodeStatus::Ok),
            (EngineNodeStatus::Failed, NodeStatus::Failed),
        ] {
            let base = one_closed_cmd_model(engine, "cargo test");
            let (w, h) = (120u16, 12u16);

            // List: expand the service so its peek line renders.
            let mut list = base.clone();
            list.select_initial();
            list.apply_intent(crate::model::UiIntent::ToggleCollapse);
            list.set_list_content_width(list_content_width(w));
            let lterm = render_list_buf(&list, w, h, Palette::Ansi);
            let lbuf = lterm.backend().buffer();
            let ly = (0..h)
                .find(|&y| row_text(lbuf, y, w).contains("cargo test"))
                .expect("the peek's activity line renders");

            // Tree: the same node in the run-tree view.
            let mut tree = base.clone();
            tree.apply_intent(crate::model::UiIntent::TreeOpen);
            let tterm = render_tree_buf(&tree, w, h, Palette::Ansi);
            let tbuf = tterm.backend().buffer();
            let ty = (0..h)
                .find(|&y| row_text(tbuf, y, w).contains("cargo test"))
                .expect("the tree's node row renders");

            let g = status_glyph(status, false);
            let lc = glyph_col(lbuf, ly, w, g).expect("the peek's ST glyph");
            let tc = glyph_col(tbuf, ty, w, g).expect("the tree's ST glyph");
            let want_fg = status_style(status, false, false, Palette::Ansi).fg;
            assert_eq!(
                cell_fg(lbuf, lc, ly),
                want_fg,
                "the peek ST carries the status_style hue for {status:?}"
            );
            assert_eq!(
                cell_fg(lbuf, lc, ly),
                cell_fg(tbuf, tc, ty),
                "the peek and tree ST hues match for {status:?}"
            );
            // Weight follows the peek's own `status_style` (never selected): BOLD for a failure,
            // DIM otherwise. (The tree's lone node here is boot-selected, so its ST bolds — a
            // selection weight change, not a hue one, which is exactly why the fg still matches.)
            let want_mod = if matches!(status, NodeStatus::Failed) {
                Modifier::BOLD
            } else {
                Modifier::DIM
            };
            assert!(
                cell_mod(lbuf, lc, ly).contains(want_mod),
                "the peek ST weight follows status_style for {status:?}"
            );
        }
    }

    #[test]
    fn an_empty_peek_placeholder_is_not_right_flushed() {
        // An expanded service with **no** captured activity shows only the left dim-italic
        // `empty` placeholder within the Service column — no right-flushed rail (it is not
        // overpainted). The content edge stays blank, so nothing lands on the right column.
        use crate::model::{CardModel, DashboardModel};
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)], // seeded, no trace → empty peek
        );
        m.select_initial();
        m.apply_intent(crate::model::UiIntent::ToggleCollapse); // peek it
        let (w, h) = (120u16, 12u16);
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let py = (0..h)
            .find(|&y| row_text(buf, y, w).contains("empty"))
            .expect("the empty placeholder renders");
        let text = row_text(buf, py, w);
        // The `empty` word sits near the left; the rest of the row is blank — no rail, no
        // overpaint, so nothing reaches the right content edge.
        let rightmost = (0..w)
            .filter(|&x| !glyph(buf, x, py).trim().is_empty())
            .max()
            .expect("the empty peek row has content");
        assert!(
            rightmost < 20,
            "an empty peek carries no right-flushed rail: {text:?}"
        );
        // The placeholder is italic (the deliberate-absence style) — not overpainted plain.
        let ex = first_glyph_col(buf, py, w, "e").expect("the `e` of empty renders");
        assert!(
            cell_mod(buf, ex, py).contains(Modifier::ITALIC),
            "the empty placeholder stays italic: {text:?}"
        );
    }

    #[test]
    fn render_tree_paints_connectors_chevrons_and_the_failure_glyph() {
        // A real run-tree renders the shared `⊟` chevron (the same
        // const `list_view` uses), a `└─` connector under the root, the workflow kind icon, and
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
            screen.contains(crate::treeview::kind_glyph(NodeKind::Workflow)),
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
            .draw(|frame| render_tree_pane(frame, &view, frame.area(), Palette::Ansi))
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane

        let render = |m: &DashboardModel| {
            // Stamp the viewport as `draw_tree` does, so the follow resolver reads the same
            // height the window slices to (else a `Following` tree resolves against a `1`-row
            // viewport and jumps to the frontier, scrolling the workflow row off screen).
            let mut m = m.clone();
            m.set_tree_viewport(20);
            let view = treeview::tree_view(&m, 20, stamp, 60).expect("a tree view");
            let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
            terminal
                .draw(|frame| render_tree_pane(frame, &view, frame.area(), Palette::Ansi))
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
        // row scrolled off the top) and the split footer shows `f follow ●` (read from the
        // focused tree pane's follow state). Pressing `g` disengages and jumps to the top:
        // `root` is back on screen and the footer flips to `f follow ○`.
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        let (w, h) = (60u16, 24u16);
        // Stamp the viewport like `draw_tree` would, so a later manual move re-clamps against
        // the same height (one-frame-lag, as in production).
        m.set_tree_viewport(h as usize);
        let screen = whole_buf(
            render_tree_buf(&m, w, h, Palette::Ansi).backend().buffer(),
            w,
            h,
        );
        // The follow indicator lives in the split footer now (the pane draws no footer); read
        // it from the focused tree pane's live follow state.
        let footer = |m: &DashboardModel| {
            crate::legend::render_text(&treeview::split_footer(
                Pane::Tree,
                m.ui.tree_scroll().is_following(),
                None,
                stock(),
            ))
        };
        assert!(
            footer(&m).contains("follow ●"),
            "the footer shows follow engaged: {}",
            footer(&m)
        );
        assert!(
            !screen.contains("root"),
            "following auto-scrolled the root off the top toward the frontier: {screen}"
        );
        // `g` disengages follow and jumps to the top — the root is back, the footer flips.
        m.apply_intent(UiIntent::TreeFirst);
        let screen = whole_buf(
            render_tree_buf(&m, w, h, Palette::Ansi).backend().buffer(),
            w,
            h,
        );
        assert!(
            footer(&m).contains("follow ○"),
            "g disengaged follow — the footer shows it: {}",
            footer(&m)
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
    /// then a `Closed` (`Ok`, `elapsed_ms`, `Lines`/cost per kind), open the run view and
    /// `Tab` to the **tree** pane (the run view lands on the log, ADR-0076) — the shared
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

    /// Seed a one-service model with a single **closed** top-level `Cmd` node (`label`) at
    /// `status` — the shared fixture for the peek↔tree ST-hue parity test. Returned before any
    /// view is opened so the caller renders it both as a list peek and as a run tree.
    fn one_closed_cmd_model(
        status: afkd_engine::trace::NodeStatus,
        label: &str,
    ) -> crate::model::DashboardModel {
        use crate::model::{CardModel, DashboardModel};
        use afkd_engine::trace::{NodeKind, OutSize, TraceEvent, TraceNode};
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        m.apply_trace(
            "svc",
            TraceEvent::Opened {
                node: TraceNode {
                    id: 1,
                    parent: None,
                    kind: NodeKind::Cmd,
                    label: label.into(),
                    detail: String::new(),
                },
                at: tree_stamp(),
            },
        );
        m.apply_trace(
            "svc",
            TraceEvent::Closed {
                id: 1,
                status,
                elapsed_ms: 1_200,
                out: Some(OutSize::Lines(14)),
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        m
    }

    /// Render the run-tree view of `m` to a `TestBackend` of `w`×`h` at the fixed
    /// [`tree_stamp`] `now`, mirroring [`Shell::draw_tree`]'s hand-off into `tree_view`.
    fn render_tree_buf(
        m: &crate::model::DashboardModel,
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
        let view = treeview::tree_view(&m, h as usize, tree_stamp(), tree_content_width(w))
            .expect("a tree view");
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        // Render the tree **pane** full-frame, focused — the pane title band is `TITLE_ROWS`
        // tall (label + spacer), so the body still starts at y=2 like the old full-screen tree.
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
        let term = render_tree_buf(&m, w, h, Palette::Ansi);
        let buf = term.backend().buffer();
        // Body rows start at y=2 (after the pinned title and its blank spacer). Pre-order:
        // 1,2,3,4,5,6,7 → node 2 (depth 1) at y=3, node 6 (depth 5) at y=7.
        let ok = status_glyph(NodeStatus::Ok, false);
        let d1 = glyph_col(buf, 3, w, ok).expect("a status glyph on the depth-1 row");
        let d5 = glyph_col(buf, 7, w, ok).expect("a status glyph on the depth-5 row");
        assert_eq!(d1, d5, "ST lands on the same column at depth 1 and depth 5");
        // The rail right-flushes to the last **content** column — one in from `w - 1`, the
        // reserved 1-col scrollbar gutter.
        assert_eq!(d1, w - 2, "the rail is right-flushed to the content edge");
    }

    #[test]
    fn a_truncated_tree_label_keeps_a_gap_before_the_rail() {
        // At the real paint boundary a node whose label is long enough to truncate
        // renders its `…` with >= RAIL_GAP whitespace before the rail's first cell — never the
        // butting `…1393 ln` the card reported. A realistic long `Read` path is the fixture.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        use treeview::RAIL_GAP;
        let m = tree_model(&[
            (Workflow, 1, None, "greet"),
            (
                Cmd,
                2,
                Some(1),
                "Read /home/marisa/Projects/afkd/crates/tui/src/treeview.rs 260719-072752-card",
            ),
        ]);
        let mut m = m;
        m.apply_trace(
            "svc",
            afkd_engine::trace::TraceEvent::Closed {
                id: 2,
                status: afkd_engine::trace::NodeStatus::Ok,
                elapsed_ms: 500,
                out: Some(afkd_engine::trace::OutSize::Lines(1393)),
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        // Wide enough that OUT + TOOK + ST all show (content width >= TREE_RAIL_SHOW_OUT), but
        // the long path still overruns the label budget and truncates.
        let (w, h) = (70u16, 24u16);
        let term = render_tree_buf(&m, w, h, Palette::Ansi);
        let buf = term.backend().buffer();
        // The child Cmd row: title (y0) + blank spacer (y1) + root (y2) + child (y3).
        let row = row_text(buf, 3, w);
        assert!(
            row.contains("1393 ln"),
            "the OUT cell renders on the row: {row:?}"
        );
        let ell = row.find('…').expect("the long label truncated to an `…`");
        let after = &row[ell + '…'.len_utf8()..];
        let spaces = after.chars().take_while(|c| *c == ' ').count();
        assert!(
            spaces >= RAIL_GAP,
            "≥{RAIL_GAP} spaces between the `…` and the rail: {row:?}"
        );
        assert!(
            !row.contains("…1393 ln"),
            "the `…` never butts the OUT cell: {row:?}"
        );
    }

    #[test]
    fn the_rail_st_lands_on_one_column_across_kinds() {
        // A root with one child of each kind whose icon width differs — the width-2
        // `🤖`/`🔒` (Agent/Sandbox) and the VS15-forced width-1 `⚙`/`✎` (Cmd/Fs). The `ST`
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
        let term = render_tree_buf(&m, w, h, Palette::Ansi);
        let buf = term.backend().buffer();
        // Pre-order 1,2,3,4,5 → the four children on consecutive rows y=3..7.
        let ok = status_glyph(NodeStatus::Ok, false);
        let cols: Vec<u16> = (3..7)
            .map(|y| glyph_col(buf, y, w, ok).expect("a status glyph on each kind's row"))
            .collect();
        assert!(
            cols.iter().all(|&c| c == w - 2),
            "ST is right-flushed on every kind's row (content edge, gutter reserved): {cols:?}"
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
        let term = render_tree_buf(&m, w, h, Palette::Ansi);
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
            Some(w - 2),
            "the ST glyph is right-flushed to the content edge, unmoved by the long label"
        );
    }

    /// A run-tree fixture of `n` sibling `Cmd` leaves under one `Workflow` root — a tall,
    /// flat tree of `n + 1` node rows (no body rows: every node closes `Ok`, so nothing
    /// auto-expands). The scroll-geometry fixture for the tree scrollbar tests.
    fn tall_tree_model(n: u64) -> DashboardModel {
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let mut nodes: Vec<(afkd_engine::trace::NodeKind, u64, Option<u64>, String)> =
            vec![(Workflow, 1, None, "root".to_string())];
        for id in 2..=n + 1 {
            nodes.push((Cmd, id, Some(1), format!("leaf-{id}")));
        }
        let refs: Vec<_> = nodes
            .iter()
            .map(|(k, i, p, l)| (*k, *i, *p, l.as_str()))
            .collect();
        tree_model(&refs)
    }

    #[test]
    fn a_tree_taller_than_the_pane_shows_a_proportional_thumb() {
        // 40 sibling leaves + root = 41 node rows in a 20-row viewport → the scrollbar
        // shows a proportional thumb (mirrors logview's `scrolling_up…shows_a_scrollbar`,
        // via the same shared `scrollbar` helper).
        let mut m = tall_tree_model(40);
        m.set_tree_viewport(20);
        let v = treeview::tree_view(&m, 20, tree_stamp(), 80).expect("a tree view");
        let bar = v
            .scrollbar
            .expect("a scrollbar shows when the tree overflows the pane");
        assert_eq!(bar.track_len, 20);
        assert!(bar.thumb_len >= 1 && bar.thumb_len < bar.track_len);
    }

    #[test]
    fn a_tree_that_fits_shows_no_thumb() {
        // 41 node rows in a 60-row viewport → everything fits → no scrollbar (mirrors
        // logview's `everything_fitting_draws_no_scrollbar`).
        let mut m = tall_tree_model(40);
        m.set_tree_viewport(60);
        let v = treeview::tree_view(&m, 60, tree_stamp(), 80).expect("a tree view");
        assert!(v.scrollbar.is_none());
    }

    #[test]
    fn the_thumb_pins_to_the_bottom_under_follow() {
        // Mirrors logview's `scrollbar_thumb_is_proportional_and_pins_at_the_bottom`.
        let mut m = tall_tree_model(40);
        assert!(
            m.ui.tree_scroll().is_following(),
            "a freshly opened tree follows the frontier"
        );
        m.set_tree_viewport(20);
        let v = treeview::tree_view(&m, 20, tree_stamp(), 80).expect("a tree view");
        let bar = v.scrollbar.expect("the tall tree overflows the pane");
        assert_eq!(
            bar.thumb_start + bar.thumb_len,
            bar.track_len,
            "the thumb pins to the bottom under follow"
        );
    }

    #[test]
    fn the_gutter_reserves_a_column_and_leaves_st_fixed() {
        // A mixed-depth chain (down to depth 4) with a 200-char label
        // plus depth-1 siblings — 15 node rows, truncation exercised. Rendered where it
        // overflows the pane (h=10) it paints the `░`/`█` gutter in the last column;
        // rendered where it fits (h=24) it does not — yet the `✓` ST glyph lands on the
        // *same* content column (`w-2`) in both, proving the always-reserved gutter keeps
        // ST fixed whether or not the thumb shows and the label budgets against the reduced
        // width.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let long = "x".repeat(200);
        let mut nodes: Vec<(afkd_engine::trace::NodeKind, u64, Option<u64>, String)> = vec![
            (Workflow, 1, None, "root".to_string()),
            (Cmd, 2, Some(1), long),
            (Cmd, 3, Some(2), "d2".to_string()),
            (Cmd, 4, Some(3), "d3".to_string()),
            (Cmd, 5, Some(4), "d4".to_string()),
        ];
        for id in 6..=15u64 {
            nodes.push((Cmd, id, Some(1), format!("sib-{id}")));
        }
        let refs: Vec<_> = nodes
            .iter()
            .map(|(k, i, p, l)| (*k, *i, *p, l.as_str()))
            .collect();
        let m = tree_model(&refs); // 15 nodes → 15 rows
        let w = 80u16;
        let ok = status_glyph(NodeStatus::Ok, false);

        // Overflow: 15 rows in a 10-row frame → the gutter shows in the last column.
        let over = render_tree_buf(&m, w, 10, Palette::Ansi);
        let ob = over.backend().buffer();
        assert!(
            (2..10).any(|y| matches!(glyph(ob, w - 1, y).as_str(), "█" | "░")),
            "the overflow render paints the scrollbar gutter in the last column"
        );

        // Fits: 15 rows in a 24-row frame → no gutter glyph anywhere in the last column.
        let fit = render_tree_buf(&m, w, 24, Palette::Ansi);
        let fb = fit.backend().buffer();
        assert!(
            (2..24).all(|y| !matches!(glyph(fb, w - 1, y).as_str(), "█" | "░")),
            "the fitting render paints no gutter"
        );

        // ST holds the same content column (`w-2`, one in from the reserved gutter) in both.
        let over_st = glyph_col(ob, 3, w, ok).expect("a status glyph on an overflow body row");
        let fit_st = glyph_col(fb, 3, w, ok).expect("a status glyph on a fitting body row");
        assert_eq!(
            over_st, fit_st,
            "ST holds its column with the gutter present or not"
        );
        assert_eq!(fit_st, w - 2, "ST right-flushes to the content edge");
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
            let term = render_tree_buf(&m, w, 24, Palette::Ansi);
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
        for palette in [Palette::Plain, Palette::Ansi] {
            assert_eq!(
                rail_cell_style(false, palette).fg,
                None,
                "OUT/TOOK never set a fg"
            );
            assert!(rail_cell_style(false, palette)
                .add_modifier
                .contains(Modifier::DIM));
        }
        // ST (unselected): a fg only under color; a failure still bolds under NO_COLOR.
        assert_eq!(
            status_style(NodeStatus::Ok, false, false, Palette::Plain).fg,
            None
        );
        assert_eq!(
            status_style(NodeStatus::Ok, false, false, Palette::Ansi).fg,
            Some(Color::Green),
            "ST is the one coloured cell"
        );
        assert!(
            status_style(NodeStatus::Failed, false, false, Palette::Plain)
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
        let term = render_tree_buf(&m, w, h, Palette::Ansi);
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
            status_style(NodeStatus::Ok, false, true, Palette::Ansi).fg,
            Some(Color::Green),
            "a selected Ok ST keeps its green hue"
        );
        assert!(
            status_style(NodeStatus::Ok, false, true, Palette::Ansi)
                .add_modifier
                .contains(Modifier::BOLD),
            "a selected ST bolds"
        );
        assert!(
            status_style(NodeStatus::Ok, false, false, Palette::Ansi)
                .add_modifier
                .contains(Modifier::DIM),
            "an unselected quiet ST dims"
        );
        // Render check: the selected row's `✓` is green + bold, a non-selected `✓` is dim.
        use afkd_engine::trace::NodeKind::{Cmd, Workflow};
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let (w, h) = (80u16, 24u16);
        let term = render_tree_buf(&m, w, h, Palette::Ansi);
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
        let term = render_tree_buf(&m, w, h, Palette::Plain);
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
            let term = render_tree_buf(&m, w, h, Palette::Ansi);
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
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        use crate::layout::list_view;
        use ratatui::backend::TestBackend;
        let view = list_view(m, now, stock());
        let mut state = TableState::default();
        state.select(view.selected);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_list(frame, &view, &mut state, m.run_state, palette))
            .unwrap();
        terminal
    }

    /// A sample [`LogView`] with `body` lines and no scrollbar, for the render tests.
    fn sample_log_view() -> LogView {
        LogView {
            title: "afkd › svc · idle · — · 1–2/2".to_string(),
            lines: vec!["alpha".to_string(), "beta".to_string()],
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
            title: "afkd › svc · idle".to_string(),
            // No `About` band by default — the band-specific tests clone this and set it,
            // so every existing render assertion keeps its unshifted row numbers.
            about: None,
            sections: vec![
                Section {
                    header: "Identity".to_string(),
                    rows: vec![InfoRow::Field(("state".to_string(), "idle".to_string()))],
                },
                Section {
                    header: "Usage".to_string(),
                    rows: vec![InfoRow::Field(("runs".to_string(), "3".to_string()))],
                },
            ],
            state_badge: Badge::Idle,
            footer: vec![Hint::key("i/Esc", "back"), Hint::key("q", "quit")],
        }
    }

    #[test]
    fn base_screens_draw_no_outer_frame() {
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);

        // List.
        let list = render_list_buf(&one_service_model(), w, h, Palette::Plain);
        assert!(
            !edges_have_box_glyph(list.backend().buffer(), w, h),
            "the list view draws no outer frame"
        );

        // Log.
        let view = sample_log_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log_pane(frame, &view, frame.area()))
            .unwrap();
        assert!(
            !edges_have_box_glyph(terminal.backend().buffer(), w, h),
            "the log view draws no outer frame"
        );

        // Info.
        let view = sample_info_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &view, Palette::Plain))
            .unwrap();
        assert!(
            !edges_have_box_glyph(terminal.backend().buffer(), w, h),
            "the info view draws no outer frame"
        );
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
    fn render_row_emits_reconcile_markers_beside_name_not_word_tags() {
        use crate::layout::{DEFAULT_ICON, ORPHAN_MARKER, STALE_MARKER};
        use crate::model::{Badge, CardModel, DashboardModel};
        // Wide enough that the (dense) selected-service footer stays on a single row — the
        // `g/G first/last` nav key pushes it past 100 cols.
        let (w, h) = (120u16, 24u16);

        // One rendered row as a string, for substring scans over a *service* row.
        let row_text = |t: &Terminal<ratatui::backend::TestBackend>, y: u16| -> String {
            let buf = t.backend().buffer();
            (0..w).map(|x| glyph(buf, x, y)).collect()
        };

        // A realistic mix: an orphan, a stale, and a normal service (default 🔹 icon each, all
        // parked idle) — proving the marker rides hard against the name, one separator right of
        // the diamond, and that only the marked rows pay its width in the name column.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd_selfdev", "kanban", false),
                CardModel::seed("lunchbox_dev", "fswatch", false),
                CardModel::seed("afkd_selfupdate", "interval", false),
            ],
        );
        m.cards[0].orphan = true;
        m.cards[1].stale = true;
        // Every card parked-idle on the resolved default diamond (seed arms them `Starting`,
        // which would grow the icon to 🔷); a live daemon sends the literal 🔹.
        for c in &mut m.cards {
            c.icon = DEFAULT_ICON.to_string();
            c.badge = Badge::Idle;
        }

        let term = render_list_buf(&m, w, h, Palette::Plain);
        // Each marker sits immediately left of the name — the icon at column `c` owns its
        // measured width, then the separating space, so the marker lands at `c + width(icon) + 1`
        // (3 for the width-2 diamond, derived rather than typed). The normal row carries nothing
        // there — its name starts at the column a marker would have occupied.
        let orphan_y = name_start(&term, w, h, "afkd_selfdev")
            .expect("orphan rendered")
            .1;
        let stale_y = name_start(&term, w, h, "lunchbox_dev")
            .expect("stale rendered")
            .1;
        let normal_y = name_start(&term, w, h, "afkd_selfupdate")
            .expect("normal rendered")
            .1;
        let icon = |y| col_in_row(&term, w, y, DEFAULT_ICON).expect("diamond rendered");
        let icon_offset =
            u16::try_from(unicode_width::UnicodeWidthStr::width(DEFAULT_ICON)).unwrap() + 1;
        assert_eq!(
            col_in_row(&term, w, orphan_y, ORPHAN_MARKER),
            Some(icon(orphan_y) + icon_offset),
            "orphan 🪦 sits one glyph-slot and a separator right of its 🔹"
        );
        assert_eq!(
            col_in_row(&term, w, stale_y, STALE_MARKER),
            Some(icon(stale_y) + icon_offset),
            "stale 🕸️ sits one glyph-slot and a separator right of its 🔹"
        );
        assert_eq!(
            col_in_row(&term, w, normal_y, ORPHAN_MARKER),
            None,
            "the normal row carries no marker"
        );
        assert_eq!(col_in_row(&term, w, normal_y, STALE_MARKER), None);

        // The retired bare sigils and the spelled-out words never appear in the service rows
        // themselves — the words survive only in the help legend and the info view.
        for (label, y) in [
            ("orphan", orphan_y),
            ("stale", stale_y),
            ("normal", normal_y),
        ] {
            let row = row_text(&term, y);
            assert!(
                !row.contains('!') && !row.contains('*'),
                "the {label} row has no `!`/`*` sigil: {row:?}"
            );
            assert!(
                !row.contains("orphan") && !row.contains("stale"),
                "the {label} row spells no word tag: {row:?}"
            );
        }

        // Nothing is reserved for an absent marker,
        // so the two *marked* names sit exactly the marker's width right of the normal one — and
        // agree with each other, which re-proves 🪦 and 🕸️ measure the same. Derived from the
        // glyphs, never a literal column.
        use unicode_width::UnicodeWidthStr;
        let orphan_x = name_start(&term, w, h, "afkd_selfdev").unwrap().0;
        let stale_x = name_start(&term, w, h, "lunchbox_dev").unwrap().0;
        let normal_x = name_start(&term, w, h, "afkd_selfupdate").unwrap().0;
        let shift = u16::try_from(UnicodeWidthStr::width(ORPHAN_MARKER)).unwrap();
        assert_eq!(
            (orphan_x, stale_x),
            (normal_x + shift, normal_x + shift),
            "the marked names sit one marker-width right of the unmarked one"
        );
    }

    #[test]
    fn render_row_marker_coexists_with_diamond_and_survives_no_color() {
        use crate::layout::{EXEC_ICON, ORPHAN_MARKER, STALE_MARKER, WARN_ICON};
        use crate::model::{Badge, CardModel, DashboardModel};
        let (w, h) = (120u16, 24u16);

        // An orphan that is *also* executing keeps its grown 🔷
        // diamond and shows 🪦 a separator right of it (`🔷 🪦`); a stale service that *crashed*
        // keeps its 🔸 and shows 🕸️ (`🔸 🕸️`). The marker rides against the name, never masking
        // the run-state.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd_grooming", "kanban", false),
                CardModel::seed("lunchbox_ship", "fswatch", false),
            ],
        );
        m.cards[0].orphan = true;
        m.cards[0].badge = Badge::Busy;
        m.cards[0].in_flight_since = Some(m.started); // → is_executing() → 🔷
        m.cards[1].stale = true;
        m.cards[1].badge = Badge::Crashed; // trouble, parked → 🔸

        // Each marker's column, derived from the icon it follows: that icon's measured width
        // plus the row's one separating space. Colour-independent, so hoisted out of the loop.
        let exec_offset =
            u16::try_from(unicode_width::UnicodeWidthStr::width(EXEC_ICON)).unwrap() + 1;
        let warn_offset =
            u16::try_from(unicode_width::UnicodeWidthStr::width(WARN_ICON)).unwrap() + 1;

        // The emoji marker carries its own presentation,
        // so it renders identically either way (the whole point of dropping the DIM sigil).
        for palette in [Palette::Ansi, Palette::Plain] {
            let term = render_list_buf(&m, w, h, palette);
            let exec_y = name_start(&term, w, h, "afkd_grooming")
                .expect("orphan rendered")
                .1;
            let crash_y = name_start(&term, w, h, "lunchbox_ship")
                .expect("stale rendered")
                .1;
            // The run-state diamond is intact (never masked) and the marker sits its width plus
            // the separating space right of it.
            assert_eq!(
                col_in_row(&term, w, exec_y, ORPHAN_MARKER),
                col_in_row(&term, w, exec_y, EXEC_ICON).map(|c| c + exec_offset),
                "orphan+executing shows 🔷 then a space then 🪦 (palette={palette:?})"
            );
            assert_eq!(
                col_in_row(&term, w, crash_y, STALE_MARKER),
                col_in_row(&term, w, crash_y, WARN_ICON).map(|c| c + warn_offset),
                "stale+crashed shows 🔸 then a space then 🕸️ (palette={palette:?})"
            );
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
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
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
        let dim = skew_style(Palette::Ansi);
        assert!(
            dim.add_modifier.contains(Modifier::DIM),
            "the skew segment is dim when palette is on"
        );
        assert_eq!(
            dim.fg, None,
            "the skew segment carries no status foreground"
        );
        assert_eq!(
            skew_style(Palette::Plain),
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
        let terminal = render_list_buf(&one_service_model(), w, h, Palette::Plain);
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
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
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
        let terminal = render_list_buf(&m, w, h, Palette::Ansi);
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

    /// A realistic run for the split-header render tests: three services with one crashed
    /// (`2 up · 1 down`), M-scale tokens and a nonzero cost, and a caller-chosen `target`
    /// (`None` = the hidden default socket, `Some(addr)` = a named remote endpoint). The
    /// seeded target is **overwritten** by the parameter on the next line, so `None` really
    /// is `None` at render time — no seed literal can put a target on the header.
    fn split_header_model(target: Option<String>) -> crate::model::DashboardModel {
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
                reason: "init faulted".into(),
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
    fn split_header_hides_the_default_socket_and_right_flushes_telemetry() {
        // The default local socket carries no information, so it never appears; the health
        // tally (`2 up · 1 down`) sits in the left cluster at col 0, and the telemetry cluster
        // (`tok`/`cost`) right-flushes so its last glyph lands on the pane's trailing column.
        // The `state/afkd`/`sock` needles below are shown to bite by the paired positive,
        // `split_header_needles_catch_a_default_socket_path`; the *behavioural* hide (the
        // `Uds` → `None` reset) is `app`'s
        // `seed_from_snapshot_names_a_remote_endpoint_but_hides_the_local_socket`, and its
        // end-to-end witness is `e2e_top`'s split-header test against a real client target.
        let (w, h) = (100u16, 24u16);
        let terminal = render_list_buf(&split_header_model(None), w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();

        assert!(
            !row0.contains("state/afkd") && !row0.contains("sock"),
            "the default socket never appears: {row0:?}",
        );
        assert!(
            row0.contains("2 up · 1 down"),
            "the up-down health is in the left cluster: {row0:?}",
        );
        // Right-flushed: `15.8M tok · $25.33` is the trailing run, and a pad of spaces sits
        // between it and the left cluster (the two clusters never abut on a wide pane).
        let trimmed = row0.trim_end();
        assert!(
            trimmed.ends_with("15.8M tok · $25.33"),
            "telemetry right-flushes to the pane edge: {row0:?}",
        );
        assert!(
            row0.contains("up   ") || row0.contains("down   "),
            "a measured pad separates the clusters: {row0:?}",
        );
    }

    #[test]
    fn split_header_names_a_remote_endpoint_at_the_right_edge() {
        // A remote `afkd top` target is worth naming — it labels which daemon the header
        // watches — so it renders as the last telemetry segment, landing on the pane edge.
        let (w, h) = (100u16, 24u16);
        let endpoint = "198.51.100.4:7777";
        let terminal = render_list_buf(
            &split_header_model(Some(endpoint.to_string())),
            w,
            h,
            Palette::Plain,
        );
        let buf = terminal.backend().buffer();
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        assert!(
            row0.trim_end().ends_with(endpoint),
            "the endpoint is the trailing right-cluster segment: {row0:?}",
        );
        assert!(
            row0.contains("$25.33 · 198.51.100.4:7777"),
            "the endpoint follows the cost: {row0:?}",
        );
    }

    #[test]
    fn split_header_needles_catch_a_default_socket_path() {
        // The falsifiability pair for `split_header_hides_the_default_socket_…`: that test
        // renders a `target: None` model, so its negative cannot be armed from the fixture.
        // Feed the *same* fixture the real default socket path (ADR-0060 §4, amended by
        // ADR-0075) and show both of its needles fire on it — so the negative is a claim
        // about the hide, not about needles that could never match.
        let (w, h) = (120u16, 24u16);
        let socket = "/home/u/.local/state/afkd/sock";
        let terminal = render_list_buf(
            &split_header_model(Some(socket.into())),
            w,
            h,
            Palette::Plain,
        );
        let buf = terminal.backend().buffer();
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        assert!(
            row0.contains("state/afkd") && row0.contains("sock"),
            "both hide-needles match a rendered default socket path: {row0:?}",
        );
        assert!(
            row0.trim_end().ends_with(socket),
            "the socket path renders as the trailing right-cluster segment: {row0:?}",
        );
    }

    #[test]
    fn content_fills_the_reclaimed_edges() {
        // Wide enough that the (dense) selected-service footer takes its column grid — the
        // arm's four categories measure 69 columns at the tallest rung — so the footer band
        // *is* the grid, nothing above it, pinned to the bottom below.
        let (w, h) = (130u16, 24u16);
        let m = one_service_model();
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        let footer_h = footer_rows(
            &crate::layout::list_view(&m, m.started, stock()).footer,
            w,
            h,
        )
        .len() as u16;

        // The title begins at row 0, column 0 — no top/left inset where the frame was.
        let row0: String = (0..w).map(|x| glyph(buf, x, 0)).collect();
        assert!(
            row0.starts_with(HEADER_PREFIX.trim_end()),
            "the header pins to row 0 at col 0: {row0:?}"
        );

        // The footer band is flush to column 0 — the first painted cell of its top row is the
        // **first live key's** leading glyph: the footer names nothing, and no cursor glyph
        // precedes it (the list has none). Read off that key's own `keys` string rather than
        // typed out, so a keymap change moves the assertion, and off `footer_rows` rather than
        // assuming a height.
        let last: String = (0..w).map(|x| glyph(buf, x, h - 1)).collect();
        let first_key = crate::layout::list_view(&m, m.started, stock())
            .footer
            .into_iter()
            .find_map(|h| match h {
                legend::Hint::Key { keys, .. } => Some(keys),
                _ => None,
            })
            .expect("the footer advertises at least one key");
        assert_eq!(
            glyph(buf, 0, h - footer_h),
            first_key.chars().next().expect("a key glyph").to_string(),
            "the footer pins to the bottom band at col 0, first key first"
        );
        // …and the band reaches the terminal's last row: it paints the grid's bottom row,
        // verbatim. Read off `footer_rows` rather than naming a cell, so a rung change moves
        // the assertion instead of quietly making it vacuous.
        let bottom = footer_rows(
            &crate::layout::list_view(&m, m.started, stock()).footer,
            w,
            h,
        )
        .pop()
        .map(|row| legend::render_text(&row))
        .expect("the footer paints at least one row");
        assert_eq!(
            last.trim_end(),
            bottom,
            "the footer's bottom row is the terminal's last: {last:?}"
        );

        // No `> ` cursor marker anywhere on the frame — selection is carried entirely by the
        // per-row background bar now, not a leading glyph.
        assert!(
            !(0..h).any(|y| (0..w).any(|x| glyph(buf, x, y) == ">")),
            "no selection marker `>` is drawn on the frame"
        );

        // The selected `svc` row reserves no gutter of its own: on the flat board its content
        // starts at column 0, the same column the `Service` header's `S` occupies, and that
        // column also carries the selection bar — `REVERSED` at this `color=false` render —
        // proving the bar reaches column 0 without displacing the content.
        let sy = (0..h)
            .find(|&y| row_text(buf, y, w).contains("svc"))
            .expect("the `svc` service row renders");
        assert_eq!(
            (0..w).find(|&x| glyph(buf, x, sy) != " "),
            Some(0),
            "the selected row's content starts at column 0, with nothing extra reserved for \
             the selection"
        );
        assert!(
            cell_mod(buf, 0, sy).contains(Modifier::REVERSED),
            "the selection bar reaches column 0 (REVERSED under NO_COLOR)"
        );
    }

    #[test]
    fn service_column_holds_x_position_across_filter_states() {
        // Regression lock for the left origin: filtering to a needle that matches nothing drops
        // the model's resolved selection to `None`. With no highlight gutter reserved (selection
        // is the per-row bar), the `Service` column must still start at the same column across
        // every filter state — the bar is a style, not a width, so nothing shifts as selection
        // appears or vanishes.
        use crate::model::UiIntent;
        let (w, h) = (100u16, 24u16);

        // The table header renders on row 3 — the list's three-row band is row 0 the title,
        // row 1 the host-load strip (ADR-0080), row 2 the blank spacer. Find the column of its
        // first non-blank glyph — the start of the leading `Service` header, which now sits
        // flush at column 0.
        let hdr_x = |m: &crate::model::DashboardModel| -> u16 {
            let terminal = render_list_buf(m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            (0..w)
                .find(|&x| glyph(buf, x, LIST_TITLE_ROWS) != " ")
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
        // Pin the absolute origin, not merely mutual equality: the `Service` column starts flush
        // at column 0 (no reserved gutter), even in state (c) where the model resolves no
        // selection.
        assert_eq!(
            ax, 0,
            "the `Service` column starts flush at column 0 with no reserved gutter"
        );
    }

    #[test]
    fn selected_and_unselected_rows_share_left_origin() {
        // The selection bar is a row *style*, not a width: a selected row and an unselected row
        // must start their Service content in the exact same column. `multi_service_model`
        // selects row 0 (`alpha`); `bravo`/`charlie` are unselected. Scan each row's first
        // non-blank column and assert they coincide — at column 0, where the flat board flushes
        // every row, with no *extra* per-row indent for the bar.
        let (w, h) = (100u16, 24u16);
        let terminal = render_list_buf(&multi_service_model(), w, h, Palette::Plain);
        let buf = terminal.backend().buffer();

        let origin = |name: &str| -> u16 {
            let y = (0..h)
                .find(|&y| row_text(buf, y, w).contains(name))
                .unwrap_or_else(|| panic!("the `{name}` row renders"));
            (0..w)
                .find(|&x| glyph(buf, x, y) != " ")
                .unwrap_or_else(|| panic!("the `{name}` row has content"))
        };

        let selected = origin("alpha");
        assert_eq!(
            selected, 0,
            "the selected row starts at column 0, not past a selection gutter"
        );
        assert_eq!(
            origin("bravo"),
            selected,
            "an unselected row shares the selected row's left origin"
        );
        assert_eq!(
            origin("charlie"),
            selected,
            "every unselected row shares the same left origin"
        );
    }

    #[test]
    fn flat_rows_flush_to_column_zero_while_grouped_keeps_the_lead_in() {
        // The flat overview draws no group header, so it reserves no column for one: every
        // service row opens on its own icon at column 0 — the column the `Service` header's `S`
        // occupies — while the *grouped* tree keeps the chevron lead-in that aligns an
        // un-namespaced service with the group icons (ADR-0066). Both halves in one test, over
        // one fixture, so a later "unify the two views" fails loudly whichever way it goes.
        //
        // `namespaced_fixture` is the adversarial board: two grouped services (one of them
        // nested two levels), plus a bare, **orphan-marked** service whose name is wide-CJK, so
        // the row that pays the most for a lead-in is the one measured.
        use crate::layout::{card_icon, RowKind, TREE_CHEVRON_EXPANDED, TREE_TOP_LEVEL_INDENT};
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
        let view = crate::layout::list_view(&m, m.started, stock());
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
                ("lunchbox::d", "lunchbox::digest"),
                ("lunchbox::p", "lunchbox::promo::develop"),
                ("harbour", "harbour::夜間_backup"),
            ] {
                let (x, painted) = origin(buf, w, needle);
                assert_eq!(x, 0, "the `{name}` row opens at column 0 at {w} cols");
                // …and what it opens *on* is that row's own icon, read off the model's row
                // rather than typed in — the buffer tied to what `list_view` composed.
                let row = view
                    .rows
                    .iter()
                    .find(|r| r.name == name)
                    .expect("the fixture's row");
                assert_eq!(
                    painted,
                    row.service.chars().next().unwrap().to_string(),
                    "the `{name}` row's column 0 carries its icon at {w} cols: {:?}",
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
        // icon shares the group-icon column.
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
            (Some(0), TREE_CHEVRON_EXPANDED.to_string()),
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
            card_icon(&m.cards[2]).to_string(),
            "…and carries its icon there, in the group-icon column",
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
        let first_buf = render_list_buf(&first, w, h, Palette::Plain);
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
        let reopened_buf = render_list_buf(&reopened, w, h, Palette::Plain);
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
        let first = render_list_buf_with_state(&m, w, h, Palette::Plain, &mut state);

        m.apply_intent(UiIntent::FilterClear);
        m.apply_intent(UiIntent::FilterBegin);
        let reopened = render_list_buf_with_state(&m, w, h, Palette::Plain, &mut state);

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
        let buf = render_list_buf(&m, w, h, Palette::Plain);
        let backend = buf.backend();
        assert!(
            !whole_buf(backend.buffer(), w, h).contains('>'),
            "an empty model's first `/` open draws no selected row"
        );
        // The body region (below the title row 0, the host-load strip row 1, the blank spacer
        // row 2, and the column-header row 3, above the footer row) is entirely blank — no
        // rows were fabricated.
        let body_blank = (LIST_TITLE_ROWS + 1..h - 1)
            .all(|y| (0..w).all(|x| glyph(backend.buffer(), x, y) == " "));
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
        let list = render_list_buf(&one_service_model(), w, h, Palette::Plain);
        assert!(
            whole(list.backend().buffer(), w, h).contains(HEADER_PREFIX.trim_end()),
            "the list header survives without the box"
        );

        // The log pane's fixed `Log` title and the info title bar survive too (the run-view
        // panes render a fixed focus-styled label, not the `afkd › svc` line — ADR-0071).
        let log = sample_log_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log_pane(frame, &log, frame.area()))
            .unwrap();
        assert!(
            whole(terminal.backend().buffer(), w, h).contains("Log"),
            "the log pane title survives without the box"
        );

        let info = sample_info_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &info, Palette::Plain))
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
        let list = render_list_buf(&one_service_model(), w, h, Palette::Ansi);
        assert_eq!(
            list.backend().buffer().cell((dot_col, 0)).unwrap().fg,
            Color::Green,
            "the running status dot keeps its accent in the pinned title"
        );
    }

    #[test]
    fn the_list_band_carries_the_load_strip_over_a_blank_spacer() {
        // The strip lands on row 1 of the list's band, the blank spacer keeps its place
        // directly above the body, and the column headers sit one row lower than they used
        // to. Rendered through the real `render_list` on a model carrying a fresh, realistic
        // window and the pane width the drive loop stamps — four trend lanes filling the pane
        // from its first cell, each one hard against the number it produced.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        seed_load_history(&mut m);
        m.set_list_content_width(list_content_width(w));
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
            "CPU ▃▄▃▃▄▃▄▄▃▄▃▃▄  38% · Mem ▅▅▅▅▅▅▅▅▅▅▅▅▅ 9.7G/16G · Net ↓▆▆▆▆▅▅▅▅▅▅▅▅ 1.2M/s ↑▁▁▁▁▁▁▁▁▁▁▁▁  88k/s",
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
    }

    #[test]
    fn a_daemon_that_never_sends_the_frame_renders_a_blank_strip_row() {
        // With no sample the band is still three rows — the strip row is
        // reserved whether or not a reading has landed, so the board never jumps a row when
        // the first one arrives. Exactly today's blank row, one row taller.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        m.set_list_content_width(list_content_width(w));
        let terminal = render_list_buf(&m, w, h, Palette::Plain);
        let buf = terminal.backend().buffer();
        for y in [1u16, 2] {
            assert_eq!(
                row_text(buf, y, w).trim(),
                "",
                "row {y} is blank with no sample: {:?}",
                row_text(buf, y, w),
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
        // Sweep the list from a roomy pane down to one too narrow
        // for even the bare percent. At every width the painted row 1 must be *exactly* the
        // line the ladder planned — nothing clipped at the pane edge — and the spacer below
        // it must stay blank, so nothing ever wrapped into it.
        let h = 24u16;
        for w in (1..=120u16).rev() {
            let mut m = one_service_model();
            let window = seed_load_history(&mut m);
            m.set_list_content_width(list_content_width(w));
            let terminal = render_list_buf(&m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            let want = crate::layout::plan_load_strip(&window, list_content_width(w))
                .map(|strip| {
                    strip
                        .spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<String>()
                })
                .unwrap_or_default();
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
        // The strip introduces no colour, so `NO_COLOR` loses nothing. The same model
        // rendered with colour on and off must paint row 1 byte-identically, set no
        // foreground on any of its cells, and light the *same* columns — each lane's newest
        // cell and the value it produced, the only runs that drop the DIM weight.
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        let window = seed_load_history(&mut m);
        m.set_list_content_width(list_content_width(w));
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
        let plan = crate::layout::plan_load_strip(&window, list_content_width(w))
            .expect("a hundred-cell pane draws the trend rung");
        let mut want = Vec::new();
        let mut column = 0u16;
        for span in &plan.spans {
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
            plan.spans.iter().filter(|s| s.lit).count(),
            8,
            "four newest cells and four values light, and nothing else"
        );
        let lit_glyphs: String = lit_colored
            .iter()
            .filter_map(|&x| colored.chars().nth(x as usize))
            .collect();
        assert_eq!(
            lit_glyphs, "▄  38%▅ 9.7G/16G▅ 1.2M/s▁  88k/s",
            "the lit cells are each lane's newest mark and the number beside it"
        );
    }

    #[test]
    fn a_blank_spacer_separates_the_title_band_from_the_body_in_every_view() {
        // AC: one blank row sits **directly above the body** in every title-pinned view, so
        // the dense chrome and the body's first row don't read as one flush block. In the log,
        // info and tree views that is row 1, with the first body row at 2. The **list** alone
        // carries one extra chrome row between its title line and that spacer — the host-load
        // strip (ADR-0080) — so it reads title · strip · spacer · column headers. Proven in
        // all four so the body offset stays consistent per view and the chrome never jumps.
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

        // List: row 0 the global header, row 1 the load strip, row 2 the spacer, row 3 the
        // column-header row. The model carries a fresh sample and the stamped pane width, so
        // row 1 really is drawn chrome — asserting its *presence* is what keeps this guard
        // load-bearing, since a bare re-index would pass on an all-blank band.
        let mut m = one_service_model();
        seed_load_history(&mut m);
        m.set_list_content_width(list_content_width(w));
        let list = render_list_buf(&m, w, h, Palette::Plain);
        let lbuf = list.backend().buffer();
        assert!(row_text(lbuf, 0, w).contains("afkd"), "row 0 is the title");
        let strip = row_text(lbuf, 1, w);
        assert!(
            // The row opens on the cpu label at column 0, whatever the pane width.
            strip.starts_with(crate::layout::LOAD_CPU_LABEL) && strip.contains('%'),
            "row 1 is the host-load strip, not a blank: {strip:?}",
        );
        assert_eq!(
            row_text(lbuf, 2, w).trim(),
            "",
            "row 2 is the list's blank spacer, directly above its body: {:?}",
            row_text(lbuf, 2, w),
        );
        let hdr = row_text(lbuf, 3, w);
        assert!(
            hdr.contains("Service") && hdr.contains("Trigger"),
            "row 3 is the column-header row: {hdr:?}",
        );

        // Log pane: row 0 the fixed `Log` title, row 2 the first log line (ADR-0071).
        let log = sample_log_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_log_pane(frame, &log, frame.area()))
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(
            row_text(buf, 0, w).contains("Log"),
            "row 0 is the pane title"
        );
        blank(buf);
        assert!(
            row_text(buf, 2, w).contains("alpha"),
            "row 2 is the first log line: {:?}",
            row_text(buf, 2, w),
        );

        // Info: row 0 the title bar, row 2 the first section header (the overhaul groups the
        // rows under bold headers, so the body now opens with `Identity`, not a bare row).
        let info = sample_info_view();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_info(frame, &info, Palette::Plain))
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(row_text(buf, 0, w).contains("afkd ›"), "row 0 is the title");
        blank(buf);
        assert!(
            row_text(buf, 2, w).contains("Identity"),
            "row 2 is the first section header: {:?}",
            row_text(buf, 2, w),
        );

        // Tree pane: row 0 the fixed `Tree` title, row 2 the root tree row (ADR-0071).
        let m = tree_model(&[(Workflow, 1, None, "root"), (Cmd, 2, Some(1), "step")]);
        let term = render_tree_buf(&m, w, h, Palette::Plain);
        let buf = term.backend().buffer();
        assert!(
            row_text(buf, 0, w).contains("Tree"),
            "row 0 is the pane title"
        );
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
        m.apply_intent(UiIntent::TreeOpen); // open the run view (its log pane holds the lines)
        let view =
            log_view(&m, m.started, log_body_height(h, 1), log_content_width(w)).expect("log view");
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

    #[test]
    fn overlays_still_center_over_the_unframed_base() {
        use crate::layout::list_view;
        use crate::model::CardModel;
        use ratatui::backend::TestBackend;

        // The list help legend is the tallest overlay (20 keys in flat view + a blank
        // separator + 4 sigil rows = 25 content rows, +4 chrome with the gutter padding), so
        // give it a terminal tall enough to center within — the point of the test is
        // centering, not the fit, and a terminal that only just holds it would leave the
        // border on the frame edge and fail (b) for a reason the test is not about.
        let (w, h) = (100u16, 34u16);
        let mut m = crate::model::DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        m.apply_intent(UiIntent::HelpToggle);
        assert!(m.is_help_open(), "the help overlay is open");

        let now = m.started;
        let view = list_view(&m, now, stock());
        let mut state = TableState::default();
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| {
                render_list(frame, &view, &mut state, RunState::Running, Palette::Plain);
                render_overlays(frame, &m, Palette::Plain, stock());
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
        // (c) The help popup shares the disconnected notice's chrome (one `render_popup`):
        // the row just inside the top border is a blank padding row, and the first body
        // glyph sits ≥ 2 columns inside the left border (the L gutter).
        let top = (0..h)
            .find(|&y| (0..w).any(|x| glyph(buf, x, y) == "┌"))
            .expect("a top border row");
        let left = (0..w)
            .find(|&x| glyph(buf, x, top) == "┌")
            .expect("a left border col");
        let right = (0..w)
            .rev()
            .find(|&x| glyph(buf, x, top) == "┐")
            .expect("a right border col");
        assert!(
            (left + 1..right).all(|x| glyph(buf, x, top + 1).trim().is_empty()),
            "the row inside the top border is a blank padding row"
        );
        let body_y = (top + 1..h)
            .find(|&y| (left + 1..right).any(|x| !glyph(buf, x, y).trim().is_empty()))
            .expect("a body row");
        let first_glyph_x = (left + 1..right)
            .find(|&x| !glyph(buf, x, body_y).trim().is_empty())
            .expect("a body glyph");
        assert!(
            first_glyph_x >= left + 3,
            "the help body is indented ≥ 2 columns inside the left border (left={left}, first={first_glyph_x})"
        );
    }

    #[test]
    fn pinned_clock_freezes_elapsed_cell() {
        // AC "stop the motion" (timer half): the board is frozen by pinning the render
        // clock, so a redraw at the same instant is byte-identical (the `now`-fed timer cells
        // hold), while a redraw at a later instant advances it. Scoped to what a `list_view`
        // render can prove: the `now`-dependent cell for a busy row is the `▶ Busy {elapsed}`
        // badge (ADR-0030 — the run elapsed moved there off the `Last Activity` age), so this
        // proves the timer freeze — the driver feeds one `frozen` instant to every draw.
        use crate::event::ServiceEvent;
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        // A busy (in-flight) card gives the `▶ Busy` badge a ticking elapsed to freeze.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            m.started,
        );
        let t = m.started + Duration::from_secs(3);
        let later = m.started + Duration::from_secs(8);

        let at_t = render_list_buf_at(&m, t, w, h, Palette::Plain);
        let at_t_again = render_list_buf_at(&m, t, w, h, Palette::Plain);
        assert_eq!(
            whole_buf(at_t.backend().buffer(), w, h),
            whole_buf(at_t_again.backend().buffer(), w, h),
            "two draws at the same frozen instant are byte-identical (elapsed held)"
        );

        let at_later = render_list_buf_at(&m, later, w, h, Palette::Plain);
        let frozen = whole_buf(at_t.backend().buffer(), w, h);
        let moved = whole_buf(at_later.backend().buffer(), w, h);
        assert_ne!(
            frozen, moved,
            "a draw at a later instant advances the elapsed cell (proving the freeze bites)"
        );
        // The delta is the `▶ Busy` badge elapsed: `Busy 3s` at `t`, `Busy 8s` at `later`.
        assert!(
            frozen.contains("Busy 3s"),
            "the badge reads Busy 3s at t: {frozen:?}"
        );
        assert!(
            moved.contains("Busy 8s"),
            "the badge reads Busy 8s at later: {moved:?}"
        );
    }

    #[test]
    fn quantized_render_clock_advances_only_on_a_bucket_crossing() {
        // The pure clock behind the live loop's held `render_now` (drives `Shell::render_clock`,
        // which is itself effect-excluded loop glue). Held at bucket B's instant, it returns the
        // held instant for every raw `now` still inside B, and only jumps to the raw `now` once a
        // later bucket rolls — the loop reuse pattern that keeps nav/event redraws on one clock.
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        let painted = 3; // the frame on screen is in bucket 3
        let held = anchor + Duration::from_secs(3); // its bucket-3 render instant

        // Two more raw instants inside bucket 3 → the held instant, unchanged both times.
        let in_b_early = anchor + Duration::from_millis(3100);
        let in_b_late = anchor + Duration::from_millis(3700);
        assert_eq!(
            quantized_render_clock(anchor, in_b_early, painted, held, cad),
            held,
            "a redraw inside the painted bucket holds the render clock"
        );
        assert_eq!(
            quantized_render_clock(anchor, in_b_late, painted, held, cad),
            held,
            "a later redraw still inside the bucket holds it too (no drift)"
        );

        // An instant in bucket 4 → the raw `now`, so the clock advances exactly at the boundary.
        let in_b_plus_one = anchor + Duration::from_millis(4100);
        assert_eq!(
            quantized_render_clock(anchor, in_b_plus_one, painted, held, cad),
            in_b_plus_one,
            "the first redraw past the bucket boundary advances to the raw now"
        );
    }

    #[test]
    fn nav_within_a_bucket_freezes_every_timer_then_ticks_1hz() {
        // The card's "drive it" case: compose the quantizer with the real list render and prove
        // rapid nav (redraws inside one heartbeat bucket) advances NO time cell, while crossing a
        // bucket boundary advances by exactly 1s. The fixture MISALIGNS the display-second
        // boundaries from the bucket anchor by 400 ms, so a display-second falls *inside* a
        // bucket — without that skew the whole-second formatters would floor identically for any
        // two raw instants in one wall-second and the test would pass against the buggy raw-clock
        // code too (the single most important detail, per the plan).
        use crate::event::ServiceEvent;
        use crate::model::{Badge, CardModel, DashboardModel};
        let (w, h) = (100u16, 24u16);
        // A busy service (ticking `▶ Busy {elapsed}` + a bare `{age}`) plus an idle card carrying a
        // `next_run_at` deadline (ticking `Next`), so the whole-frame assertions also cover the
        // Next countdown and the header uptime line — every time-derived surface at once.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("worker", "manual", false),
                CardModel::seed("poller", "interval·1h", false),
            ],
        );
        let skew = Duration::from_millis(400);
        // Start the run 400 ms into the session and anchor its silence age to the same instant,
        // so both the badge elapsed and the silence age cross their display-second mid-bucket.
        m.apply(
            ServiceEvent::RunStarted {
                service: "worker".into(),
            },
            m.started + skew,
        );
        m.cards[0].badge = Badge::Busy;
        m.cards[0].last_activity_at = Some(m.started + skew);
        m.cards[1].next_run_at = Some(m.started + Duration::from_secs(10));

        let anchor = m.started; // the render clock's session anchor
        let cad = Duration::from_secs(1);
        let painted = 3; // the frame on screen sits in bucket 3
        let held = m.started + Duration::from_secs(3); // its bucket-3 render instant

        // Two rapid nav redraws inside bucket 3, at distinct raw instants either side of the
        // busy service's display-second boundary (2.6 s of run at `held`).
        let now_a = m.started + Duration::from_millis(3100);
        let now_b = m.started + Duration::from_millis(3700);
        let clk_a = quantized_render_clock(anchor, now_a, painted, held, cad);
        let clk_b = quantized_render_clock(anchor, now_b, painted, held, cad);
        let frame_a = render_list_buf_at(&m, clk_a, w, h, Palette::Plain);
        let frame_b = render_list_buf_at(&m, clk_b, w, h, Palette::Plain);
        let a = whole_buf(frame_a.backend().buffer(), w, h);
        let b = whole_buf(frame_b.backend().buffer(), w, h);
        assert_eq!(
            a, b,
            "rapid nav within one bucket is byte-identical — no elapsed/age/Next/uptime cell moved"
        );
        assert!(
            a.contains("Busy 2s"),
            "the held frame reads the bucket-3 badge elapsed (2.6s floors to 2s): {a:?}"
        );
        // The age is read out of its own column: it is a bare token now, so `contains("2s")`
        // would be satisfied by the badge on the same row and prove nothing.
        assert_eq!(
            column_cell(frame_a.backend().buffer(), w, h, "Last Activity", "worker").as_deref(),
            Some("2s"),
            "the held frame reads the bucket-3 age too (2.6s floors to 2s): {a:?}"
        );

        // Contrast: feeding the RAW instant (the pre-fix behaviour) crosses the display-second
        // and reads `Busy 3s` — so it is the quantization, not the formatter, that holds the cell.
        let raw_b = render_list_buf_at(&m, now_b, w, h, Palette::Plain);
        let raw = whole_buf(raw_b.backend().buffer(), w, h);
        assert!(
            raw.contains("Busy 3s") && raw != a,
            "the raw clock advances the cell mid-bucket (the freeze bites): {raw:?}"
        );

        // Cross into bucket 4: the clock releases to the raw `now` and every timer advances 1s.
        let now_c = m.started + Duration::from_millis(4100);
        let clk_c = quantized_render_clock(anchor, now_c, painted, held, cad);
        assert_eq!(clk_c, now_c, "the bucket-4 redraw advances the held clock");
        let frame_c = render_list_buf_at(&m, clk_c, w, h, Palette::Plain);
        let c = whole_buf(frame_c.backend().buffer(), w, h);
        assert_ne!(
            a, c,
            "crossing the bucket boundary repaints the advanced timers"
        );
        assert!(
            c.contains("Busy 3s"),
            "one bucket later the badge elapsed ticked exactly 1s (2s → 3s): {c:?}"
        );
        assert_eq!(
            column_cell(frame_c.backend().buffer(), w, h, "Last Activity", "worker").as_deref(),
            Some("3s"),
            "…and so did the age in its own column: {c:?}"
        );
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
    fn quantized_civil_clock_advances_only_on_a_bucket_crossing() {
        // The civil twin of `quantized_render_clock_advances_only_on_a_bucket_crossing`: held at
        // bucket B's stamp, it returns the held stamp for every raw `now` still inside B (the
        // `fresh` `now_local()` read is discarded), and only releases to `fresh` once a later
        // bucket rolls. One `bucket_due` decision behind both clock domains.
        let anchor = Instant::now();
        let cad = Duration::from_secs(1);
        let painted = 3; // the frame on screen is in bucket 3
        let at = at_civil;
        let held = at(2, 0); // the bucket-3 frame's civil stamp

        // Two more raw instants inside bucket 3 → the held stamp, unchanged both times, even
        // though the wall clock has visibly moved on.
        let in_b_early = anchor + Duration::from_millis(3100);
        let in_b_late = anchor + Duration::from_millis(3700);
        assert_eq!(
            quantized_civil_clock(anchor, in_b_early, painted, held, at(2, 100), cad),
            held,
            "a redraw inside the painted bucket holds the civil stamp"
        );
        assert_eq!(
            quantized_civil_clock(anchor, in_b_late, painted, held, at(2, 700), cad),
            held,
            "a later redraw still inside the bucket holds it too (no sub-second creep)"
        );

        // The boundary and past it → the fresh stamp.
        let at_boundary = anchor + Duration::from_secs(4);
        let past = anchor + Duration::from_millis(4600);
        assert_eq!(
            quantized_civil_clock(anchor, at_boundary, painted, held, at(3, 0), cad),
            at(3, 0),
            "the first redraw of the next bucket releases to the fresh stamp"
        );
        assert_eq!(
            quantized_civil_clock(anchor, past, painted, held, at(3, 600), cad),
            at(3, 600),
            "so does one further into it"
        );
    }

    #[test]
    fn nav_within_a_bucket_freezes_the_peek_duration_then_ticks_1hz() {
        // The fixture puts BOTH clock domains on the same frame (a busy service with a peeked
        // open command), so the byte-identical whole-frame assertion proves they hold in
        // lockstep.
        use crate::event::ServiceEvent;
        use crate::model::{Badge, CardModel, DashboardModel, UiIntent};
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceNode};
        let (w, h) = (100u16, 24u16);
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("worker", "manual", false)], // empty group ⇒ top-level row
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
        m.apply_intent(UiIntent::ToggleCollapse); // open the peek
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
        m.set_list_content_width(list_content_width(w)); // what `draw_list` stamps

        let anchor = m.started;
        let cad = Duration::from_secs(1);
        let painted = 3; // the frame on screen sits in bucket 3
        let held_now = m.started + Duration::from_secs(3); // its bucket-3 render instant
        let held_civil = at_civil(2, 0); // …and its civil stamp: the node has run 2.0s

        // Two rapid nav redraws inside bucket 3, whose *fresh* wall-clock reads straddle a
        // tenth-of-a-second boundary the peek's TOOK would otherwise render.
        let frame = |now: Instant, fresh: StampTime, m: &mut DashboardModel| {
            let civil = quantized_civil_clock(anchor, now, painted, held_civil, fresh, cad);
            m.set_civil_now(civil);
            let clk = quantized_render_clock(anchor, now, painted, held_now, cad);
            let t = render_list_buf_at(m, clk, w, h, Palette::Plain);
            whole_buf(t.backend().buffer(), w, h)
        };
        let a = frame(
            m.started + Duration::from_millis(3100),
            at_civil(2, 100),
            &mut m,
        );
        let b = frame(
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

        // Contrast: stamping the RAW civil read (the pre-fix behaviour) moves the TOOK mid-bucket
        // — so it is the quantization, not the formatter's rounding, that holds the cell.
        m.set_civil_now(at_civil(2, 700));
        let raw_t = render_list_buf_at(&m, held_now, w, h, Palette::Plain);
        let raw = whole_buf(raw_t.backend().buffer(), w, h);
        assert!(
            raw.contains("2.7s") && raw != a,
            "the raw civil stamp advances the peek TOOK mid-bucket (the freeze bites): {raw:?}"
        );

        // Cross into bucket 4: both clocks release and both cells tick exactly 1s.
        let c = frame(m.started + Duration::from_secs(4), at_civil(3, 0), &mut m);
        assert_ne!(
            a, c,
            "crossing the bucket boundary repaints the advanced cells"
        );
        assert!(
            c.contains("3.0s") && c.contains("Busy 3s"),
            "one bucket later the peek TOOK and the list timer both ticked 1s: {c:?}"
        );
    }

    #[test]
    fn disconnected_overlay_shows_reconnecting() {
        // AC "an overlay, not a footer line": `mark_disconnected()` raises a bordered,
        // centered popup (same class as force/help) whose body carries the Title-cased
        // "Reconnecting" — impossible to mistake for a live footer line. Case-insensitive
        // so a future recasing can't silently break the scrape.
        use ratatui::backend::TestBackend;
        let (w, h) = (100u16, 24u16);
        let mut m = one_service_model();
        m.mark_disconnected();
        assert!(m.is_disconnected(), "the model is flagged disconnected");

        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let text = whole_buf(buf, w, h).to_lowercase();
        assert!(
            text.contains("reconnecting"),
            "the overlay says it is reconnecting: {text:?}"
        );
        assert!(
            text.contains("lost connection"),
            "the overlay says the connection was lost: {text:?}"
        );
        // The title is Title-cased too (ADR-0032 amendment: the popup title reads as a
        // dialog heading, not a lowercase footer word).
        assert!(
            text.contains("disconnected"),
            "the popup is titled Disconnected: {text:?}"
        );
        assert!(
            (0..h).any(|y| (0..w).any(|x| is_box_glyph(&glyph(buf, x, y)))),
            "the overlay is a bordered popup, not a bare footer line"
        );

        // Shared chrome (AC: gutters + vertical padding). Find the box, then prove the body
        // is laid out inside a gutter — the first body glyph starts ≥ 2 columns inside the
        // left border, and the row directly under the top border (and above the bottom) is
        // blank inside the box.
        let top = (0..h)
            .find(|&y| (0..w).any(|x| glyph(buf, x, y) == "┌"))
            .expect("a top border row");
        let bottom = (0..h)
            .rfind(|&y| (0..w).any(|x| glyph(buf, x, y) == "└"))
            .expect("a bottom border row");
        let left = (0..w)
            .find(|&x| glyph(buf, x, top) == "┌")
            .expect("a left border col");
        let right = (0..w)
            .rev()
            .find(|&x| glyph(buf, x, top) == "┐")
            .expect("a right border col");
        // The two rows just inside the top and bottom border are blank (the T/B padding).
        for y in [top + 1, bottom - 1] {
            assert!(
                (left + 1..right).all(|x| glyph(buf, x, y).trim().is_empty()),
                "the row inside the border is a blank padding row (y={y})"
            );
        }
        // "Lost" starts at least two columns inside the left border (the L gutter).
        let body_y = (top + 1..bottom)
            .find(|&y| (left + 1..right).any(|x| glyph(buf, x, y) == "L"))
            .expect("the 'Lost' body row");
        let first_glyph_x = (left + 1..right)
            .find(|&x| !glyph(buf, x, body_y).trim().is_empty())
            .expect("a body glyph");
        assert!(
            first_glyph_x >= left + 3,
            "the body is indented ≥ 2 columns inside the left border (left={left}, first={first_glyph_x})"
        );
        // The two body lines are adjacent — no blank row between "Lost…" and "Reconnecting…".
        assert!(
            !glyph(buf, first_glyph_x, body_y + 1).trim().is_empty(),
            "the two body lines sit together (no middle blank)"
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
            .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
            .unwrap();
        let text = whole_buf(terminal.backend().buffer(), w, h).to_lowercase();
        assert!(
            text.contains("reconnecting"),
            "the disconnected overlay wins over help: {text:?}"
        );
    }

    /// The drain paint fixture: three **top-level** (bare, un-namespaced) services with adversarial
    /// names — a wide-unicode one, a long ASCII one, a short one — each folded to a real
    /// `Stopping` (from `ServiceEvent::Draining`, as the engine does when it drains every
    /// running service). `quitting` picks whether the model also took the drain edge; the two
    /// frames are otherwise byte-identical, which is what makes the parity comparison below a
    /// statement about quitting alone.
    fn drain_paint_model(quitting: bool) -> crate::model::DashboardModel {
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
        m.cards[0].in_flight_since = Some(Instant::now() - Duration::from_secs(712));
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
    fn run_footer_at(m: &crate::model::DashboardModel, now: Instant) -> Vec<Hint> {
        let focus = m.run_focus().expect("the run view is open");
        run_footer(m, focus, now, stock())
    }

    /// [`run_footer_at`] now — the footer of a model with no flash posted.
    fn run_footer_of(m: &crate::model::DashboardModel) -> Vec<Hint> {
        run_footer_at(m, Instant::now())
    }

    /// The bands [`render_split_buf`] draws into at `w`×`h` — the shown pane owns the body.
    fn split_geom(m: &crate::model::DashboardModel, w: u16, h: u16) -> SplitGeometry {
        split_geom_at(m, Instant::now(), w, h)
    }

    /// [`split_geom`] as of `now`, whose live flash (if any) sizes the footer band.
    fn split_geom_at(
        m: &crate::model::DashboardModel,
        now: Instant,
        w: u16,
        h: u16,
    ) -> SplitGeometry {
        let footer_h = footer_rows(&run_footer_at(m, now), w, h).len() as u16;
        split_geometry(
            Rect::new(0, 0, w, h),
            footer_h,
            m.run_focus().expect("the run view is open"),
        )
    }

    /// Render the combined run view full-frame via [`render_split`], mirroring
    /// [`Shell::draw_split`]'s geometry + viewport stamps — the run-view render-test harness.
    fn render_split_buf(
        m: &crate::model::DashboardModel,
        w: u16,
        h: u16,
        palette: Palette,
    ) -> Terminal<ratatui::backend::TestBackend> {
        render_split_buf_at(m, Instant::now(), w, h, palette)
    }

    /// [`render_split_buf`] at a caller-chosen `now` — the clock [`run_footer`] reads a flash's
    /// expiry against, threaded through the footer, the geometry and the log pane alike.
    fn render_split_buf_at(
        m: &crate::model::DashboardModel,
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
        let log = log_view(&m, now, geom.log_body_h, geom.log_content_w).expect("a log view");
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
                CardModel::seed("lunchbox::デプロイ", "manual", false),
                CardModel::seed("lunchbox::café_wörker", "manual", false),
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
        row_text(buf, h - 1, w).trim_end().to_string()
    }

    /// `line` as [`bottom_row`] reads it back: [`as_painted`]'s filler after each wide glyph,
    /// trimmed like the row (a line ending on a wide glyph loses that filler too).
    fn painted_line(line: &str) -> String {
        as_painted(line).trim_end().to_string()
    }

    #[test]
    fn every_silent_path_paints_its_line_on_the_bottom_row() {
        // The four paths that used to say nothing — the `s`/`x`/force ack, a gated
        // refusal, a `ControlNoOp` revert and the drain refusal — each paint a readable line,
        // read off the **rendered** list view (`list_view` → `render_list`, the path
        // `draw_list` paints), on a wide-glyph namespaced name. The acks and refusals are the
        // `Notice`s `afkd top`'s `dispatch_commands` posts (pinned there); the `ControlNoOp`
        // leg is driven through the reducer, not hand-flashed.
        use crate::event::ServiceEvent;
        use crate::notice::{Ack, Notice, Refusal, Verb};
        let (w, h) = (120u16, 30u16);
        let mut m = status_line_model();
        let t0 = m.started;
        let name = "lunchbox::デプロイ";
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
        assert_eq!(painted(&m, t0), painted_line("Stopping lunchbox::デプロイ"));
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
            painted_line("✕ lunchbox::デプロイ is stopped")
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
            painted_line("✕ lunchbox::デプロイ is already stopped")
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
            painted_line("✕ lunchbox::デプロイ has nothing to do")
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
                service: "lunchbox::デプロイ".into(),
            }),
            Notice::Refused(Refusal::NothingToDo {
                service: "lunchbox::café_wörker".into(),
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
                at(&flashed, t0 + timeout - Duration::from_millis(1)),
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
                at(&flashed, t0 + timeout - Duration::from_millis(1)),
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
                want,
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
        // modal, the painted title is `{imperative} {n} {noun(n)}?` and the ack the `y` posts
        // is `{participle} {n} {noun(n)}` — both off `ConfirmVerb::verb()`.
        use crate::notice::{Ack, Notice};
        let names: Vec<String> = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        for verb in [
            ConfirmVerb::Force,
            ConfirmVerb::Run { skipped: 0 },
            ConfirmVerb::Start { skipped: 0 },
            ConfirmVerb::Stop { skipped: 0 },
            ConfirmVerb::Restart { skipped: 0 },
        ] {
            let v = verb.verb();
            let n = names.len();
            let mut m = one_service_model();
            m.request_confirm(verb.clone(), names.clone());
            let (w, h) = (100u16, 30u16);
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render_overlays(frame, &m, Palette::Plain, stock()))
                .unwrap();
            let screen = whole_buf(terminal.backend().buffer(), w, h);
            let title = format!("{} {n} {}?", v.imperative(), v.noun(n));
            assert!(screen.contains(&title), "{verb:?}: {title:?} in {screen}");
            let ack = Notice::Ack(Ack::Fanout { verb: v, count: n }).text();
            assert_eq!(ack, format!("{} {n} {}", v.participle(), v.noun(n)));
        }
    }

    #[test]
    fn the_output_view_shows_the_header_and_one_full_screen_pane() {
        // ADR-0076: `o` opens ONE view showing ONE pane — a pinned list-row
        // header over the full-screen **log**, then `Tab` over the full-screen **tree** — at a
        // realistic size, on a BUSY service with wide/unicode streamed lines. The other pane is
        // absent from the buffer entirely, and each pane comes back at the offset it left.
        let (w, h) = (120u16, 40u16);
        let mut m = split_fixture(Pane::Log);
        let body_h =
            |m: &DashboardModel| h - TITLE_ROWS - footer_rows(&run_footer_of(m), w, h).len() as u16;
        let screen = |m: &DashboardModel| {
            whole_buf(
                render_split_buf(m, w, h, Palette::Ansi).backend().buffer(),
                w,
                h,
            )
        };

        // --- On entry: the log fills the body, the tree is nowhere on screen. ---
        let term = render_split_buf(&m, w, h, Palette::Ansi);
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
        let term = render_split_buf(&m, w, h, Palette::Ansi);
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
        // `both_panes_keep_independent_scroll_across_focus_toggles`): while the tree was shown
        // the log's viewport stamped 0 every frame, and a 0-row viewport must not move the
        // stored `LogScroll` value. ---
        m.apply_intent(UiIntent::RunFocusToggle);
        assert_eq!(
            screen(&m),
            frozen,
            "the log comes back at the same frozen offset"
        );
    }

    #[test]
    fn s_from_the_tree_lands_on_the_log_scoped_to_the_cursor_node_and_titles_it() {
        // ADR-0071 slice C, ADR-0076: with the tree shown, `s` scopes the log to the tree
        // cursor node's own output **and** swaps to it — one keystroke to the node-scoped log —
        // and the pane title names the scope (`Log · <node>` vs `Log · all`). Driven on a busy
        // two-leaf service whose node 2 carries 40 wide/unicode lines: scope onto node 2 and
        // read the screen — node 2's lines show, node 3's do not.
        use crate::logsink::LogLine;
        use afkd_engine::log::LogStream;
        let (w, h) = (120u16, 40u16);
        let mut m = split_fixture(Pane::Tree); // node 2 (`tools/bcx …`) carries 40 wide lines
                                               // Give node 3 (`cargo test …`) its own distinct line, so the scope filter is observable.
        m.apply_log(LogLine {
            service: "svc".into(),
            stream: LogStream::Stdout,
            stamp: tree_stamp(),
            line: "linking the release binary — a node-three-only line".into(),
            node: Some(3),
        });
        let screen = |m: &DashboardModel| {
            whole_buf(
                render_split_buf(m, w, h, Palette::Ansi).backend().buffer(),
                w,
                h,
            )
        };

        // The tree is the shown pane, so the log — unscoped behind it — is off screen.
        let tree_shown = screen(&m);
        assert!(
            tree_shown.contains("Tree") && !tree_shown.contains("Log ·"),
            "the tree is the shown pane: {tree_shown}"
        );

        // Move the cursor onto node 2 (tree keys apply here) and press `s`.
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::RunScopeToggle);
        assert_eq!(
            m.log_scope_node(),
            Some(2),
            "scoped to the cursor node (node 2)"
        );
        assert_eq!(
            m.run_focus(),
            Some(Pane::Log),
            "and the same keystroke swapped to the log"
        );

        let scoped = screen(&m);
        // The title names the scoped node (its `node_line` label) …
        assert!(
            scoped.contains("Log · tools/bcx build"),
            "the pane title names the scoped node: {scoped}"
        );
        // … node 2's own lines fill the scoped log pane, and node 3's line is filtered out.
        assert!(
            scoped.contains("compiling crate"),
            "node 2's output shows in the scoped log: {scoped}"
        );
        assert!(
            !scoped.contains("linking the release binary"),
            "node 3's line is excluded from the node-2 scope: {scoped}"
        );
        // The tree is no longer on screen — one pane at a time.
        assert!(
            !scoped.contains("afkd_selfdev run"),
            "the tree pane gave the body to the log: {scoped}"
        );

        // A second `s`, now on the log, un-scopes **in place**: the title goes back to
        // `Log · all`, node 3's line returns, and the log is still the shown pane.
        m.apply_intent(UiIntent::RunScopeToggle);
        let unscoped = screen(&m);
        assert_eq!(
            m.run_focus(),
            Some(Pane::Log),
            "s on the log stays on the log"
        );
        assert!(
            unscoped.contains("Log · all") && unscoped.contains("linking the release binary"),
            "the whole-service log is back: {unscoped}"
        );

        // `Tab` to the tree, move the cursor onto node 3, `s` — the log
        // arrives scoped to the node the cursor moved to.
        m.apply_intent(UiIntent::RunFocusToggle);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::RunScopeToggle);
        let node_three = screen(&m);
        assert!(
            node_three.contains("Log · cargo test")
                && node_three.contains("linking the release binary"),
            "the log re-scoped to the node the cursor moved to: {node_three}"
        );
        assert!(
            !node_three.contains("compiling crate"),
            "node 2's lines are excluded from the node-3 scope: {node_three}"
        );
    }

    #[test]
    fn the_shown_panes_title_is_bold_and_the_other_pane_is_absent() {
        // ADR-0076: the shown pane's `Tree`/`Log · …` title is BOLD — with one pane
        // on screen it is the only thing naming which pane you are in — and the other pane's
        // title is not in the buffer at all. A modifier-based affordance, so it survives
        // NO_COLOR (asserted with `color=false`). Proven for each shown pane.
        let (w, h) = (120u16, 40u16);
        let title_modifier = |m: &crate::model::DashboardModel, label: &str| -> Modifier {
            let term = render_split_buf(m, w, h, Palette::Plain);
            let buf = term.backend().buffer();
            // Find the first cell of the pane title `label` and read its modifier.
            let (x, y) = (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .find(|&(x, y)| row_text(buf, y, w)[..].starts_with(label) && x == 0)
                .expect("the pane title renders");
            buf.cell((x, y)).unwrap().modifier
        };
        let screen = |m: &DashboardModel| {
            whole_buf(
                render_split_buf(m, w, h, Palette::Plain).backend().buffer(),
                w,
                h,
            )
        };
        // Tree shown: the `Tree` title is bold, and no `Log ·` title exists to be dim.
        let tree_shown = split_fixture(Pane::Tree);
        assert!(
            title_modifier(&tree_shown, "Tree").contains(Modifier::BOLD),
            "the shown tree pane title is bold"
        );
        assert!(
            !screen(&tree_shown).contains("Log ·"),
            "the hidden log pane draws no title"
        );
        // Log shown: the affordance flips.
        let log_shown = split_fixture(Pane::Log);
        assert!(
            title_modifier(&log_shown, "Log · all").contains(Modifier::BOLD),
            "the shown log pane title is bold"
        );
        assert!(
            !screen(&log_shown).contains("Tree"),
            "the hidden tree pane draws no title"
        );
    }

    // ---- a VS16 glyph keeps the column afkd measured for it -------------------------

    /// `icon` is stamped on every card; `None` leaves [`layout::card_icon`] to resolve
    /// one, which is how the `Badge::Stopped` board exercises afkd's own ▪️
    /// [`layout::STOPPED_ICON`] with no operator input at all. `stale` marks the last
    /// row, adding afkd's other shipped VS16 glyph — the 🕸️ [`layout::STALE_MARKER`] —
    /// *mid*-row rather than at column 0.
    ///
    /// Groups are left empty deliberately: the reported rows sit at top level, which is what
    /// puts the icon at column 0 — so its trailing column is column 1, which is where the info
    /// page's `Overview` panel draws its left border in the frame the list is diffed against.
    fn vs16_board(icon: Option<&str>, badge: Option<Badge>, stale: bool) -> DashboardModel {
        use crate::model::CardModel;
        let card = |name: &str, own: Badge, stale: bool| {
            let mut c = CardModel::seed(name, "Kanban", false);
            c.badge = badge.unwrap_or(own);
            c.stale = stale;
            if let Some(icon) = icon {
                c.icon = icon.to_string();
            }
            c
        };
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                card("autochill::develop", Badge::Queued, false),
                card("autochill::discuss", Badge::Idle, false),
                card("watch::監視サービス", Badge::Busy, false),
                card("watch::café_wörker", Badge::Idle, stale),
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
        let tail = |frame: &mut ratatui::Frame, model: &DashboardModel| {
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

        let lview = list_view(m, m.started, stock());
        let mut state = TableState::default();
        state.select(lview.selected);
        let next = terminal
            .draw(|frame| {
                render_list(frame, &lview, &mut state, m.run_state, Palette::Plain);
                tail(frame, m);
            })
            .unwrap()
            .buffer
            .clone();
        (prev, next)
    }

    /// Replay the crossterm backend's cursor rule over a frame diff: it emits `MoveTo` only
    /// for a cell that is **not** contiguous with the last one, and otherwise just prints,
    /// letting the terminal's own advance carry the cursor. One entry per emitted cell —
    /// `(buffer_x, y, symbol, printed_column)` — so an entry whose printed column is not its
    /// buffer column is exactly the drift the report describes. This is the only way to see
    /// the bug from a test: `TestBackend::draw` writes every cell at its own coordinates and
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
                let emitted = (x, y, cell.symbol().to_string(), cursor);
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
                    .then(|| (x, y, symbol.to_string()))
            })
            .collect()
    }

    /// The row's symbols from `x` rightward, concatenated — a wide glyph's continuation cell
    /// carries an empty symbol, so the string reads as the terminal would print it.
    fn row_from(buf: &ratatui::buffer::Buffer, x: u16, y: u16, w: u16) -> String {
        (x..w)
            .map(|cx| buf.cell((cx, y)).map(|c| c.symbol()).unwrap_or(""))
            .collect()
    }

    #[test]
    fn a_vs16_icon_row_prints_where_the_buffer_put_it() {
        let (w, h) = (120u16, 24u16);
        // (a) an operator's custom ❄️ and (b) afkd's own ▪️, resolved by `card_icon` from the
        // badge with no `icon` set at all — so the guard covers a shipped glyph, not only a
        // user-supplied one.
        let cases = [
            (
                "custom ❄️",
                vs16_board(Some("\u{2744}\u{FE0F}"), None, true),
                vs16_board(Some("🔹"), None, true),
            ),
            (
                "stock ▪️",
                vs16_board(None, Some(Badge::Stopped), true),
                vs16_board(Some("🔷"), Some(Badge::Stopped), true),
            ),
        ];

        for (what, board, twin) in cases {
            let (prev, next) = vs16_frames(&board, w, h, true);

            // Precondition 1 — the fixture paints what it claims to: an icon on every service
            // row *and* the 🕸️ marker mid-row, so the pass is exercised at column 0 and away
            // from it.
            let vs16 = vs16_cells(&next, w, h);
            let rows: std::collections::BTreeSet<u16> = vs16.iter().map(|(_, y, _)| *y).collect();
            assert_eq!(
                rows.len(),
                4,
                "{what}: all four service rows carry a wide VS16 glyph: {vs16:?}"
            );
            assert!(
                vs16.iter().any(|(_, _, s)| s == layout::STALE_MARKER),
                "{what}: the stale row paints the 🕸️ marker: {vs16:?}"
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

            // Precondition 3 — the *effect*: the same two frames, drawn through the tail the
            // closures ran before this fix, really do drift. Without this the guard could go
            // green on a fixture that never reproduced the report.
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

            // The icon is the leftmost VS16 cell of its row (the 🕸️ marker sits right of
            // it, hard against the name).
            let mut icons: Vec<(u16, u16, String)> = vs16.clone();
            icons.dedup_by_key(|(_, y, _)| *y);
            for (x, y, symbol) in &icons {
                let width = next.cell((*x, *y)).map(|c| c.cell_width()).unwrap_or(0);
                assert_eq!(
                    width, 2,
                    "{what}: the icon {symbol:?} on row {y} reserves two columns"
                );
                // `x + 1` is the glyph's own trailing column, which is never printed — that
                // is the fix — so the *printed* gap is what the cells from `x + 2` hold.
                let gap = row_from(&next, x + 2, *y, w);
                assert!(
                    gap.starts_with(' ') && !gap[1..].starts_with(' '),
                    "{what}: exactly one space between the icon and the name on row {y}: \
                     {:?}",
                    row_from(&next, *x, *y, w)
                );
            }

            // Read off both real renders of one shared fixture, not two hand-written
            // expectations; the icon's own two columns are skipped because that is the cell
            // that legitimately differs.
            let (_, twin_next) = vs16_frames(&twin, w, h, true);
            let icon_at: Vec<(u16, u16)> = icons.iter().map(|(x, y, _)| (*x, *y)).collect();
            assert!(
                vs16_cells(&twin_next, w, h)
                    .iter()
                    .all(|(x, y, _)| !icon_at.contains(&(*x, *y))),
                "{what}: the twin's icons are VS16-free, so it is a real control (it keeps \
                 the same 🕸️ marker, or the rows would not line up in the first place)"
            );
            for y in 0..h {
                assert_eq!(
                    row_from(&next, 2, y, w),
                    row_from(&twin_next, 2, y, w),
                    "{what}: row {y} past the icon sits where the VS16-free twin's does"
                );
            }
        }
    }

    #[test]
    fn pinning_leaves_vs16_free_glyphs_byte_identical() {
        let (w, h) = (120u16, 24u16);
        // Every VS16-free wide glyph afkd renders as a status icon, plus the two markers.
        // A frame holding none of them must diff **cell for cell** the same with the pass and
        // without it — full cells, not just symbols, so a stray `diff_option` left on an
        // unrelated cell would fail here too.
        for icon in ["🔹", "🔸", "🔷", "🔶", "📦", "📜", "🪦"] {
            let m = vs16_board(Some(icon), None, false);
            let (prev, next) = vs16_frames(&m, w, h, false);
            let (pinned_prev, pinned_next) = vs16_frames(&m, w, h, true);
            assert!(
                vs16_cells(&next, w, h).is_empty() && vs16_cells(&prev, w, h).is_empty(),
                "{icon}: neither frame carries a VS16 glyph, so the pass has nothing to do"
            );
            let before: Vec<(u16, u16, ratatui::buffer::Cell)> = prev
                .diff(&next)
                .into_iter()
                .map(|(x, y, c)| (x, y, c.clone()))
                .collect();
            let after: Vec<(u16, u16, ratatui::buffer::Cell)> = pinned_prev
                .diff(&pinned_next)
                .into_iter()
                .map(|(x, y, c)| (x, y, c.clone()))
                .collect();
            assert_eq!(
                before, after,
                "{icon}: a VS16-free frame's diff is untouched by the pass"
            );
        }
    }
    #[test]
    fn the_lane_verbs_shadow_the_group_fold_only_on_a_lane_row() {
        // On a lane row `h`/`←` and `l`/`→` resolve through the `queues` scope to the two lane
        // verbs; on every other row the same chords fall through to `overview`'s group fold,
        // exactly as before. Both directions are asserted, so the two-step lookup can neither
        // leak the lane verbs onto a service row nor let the group fold swallow them on a lane
        // row.
        for chord in [key('h'), code(KeyCode::Left)] {
            assert_eq!(list_on_lane(chord), Control::QueueNarrow, "{chord:?}");
            assert_eq!(
                list(chord),
                Control::Intent(UiIntent::GroupCollapse),
                "{chord:?} off a lane row"
            );
        }
        for chord in [key('l'), code(KeyCode::Right)] {
            assert_eq!(list_on_lane(chord), Control::QueueWiden, "{chord:?}");
            assert_eq!(
                list(chord),
                Control::Intent(UiIntent::GroupExpand),
                "{chord:?} off a lane row"
            );
        }
        // Everything else in the overview keeps working on a lane row — the `queues` scope
        // shadows two chords, it does not capture the surface.
        for (chord, want) in [
            (key('j'), Control::Intent(UiIntent::SelectDown)),
            (key('v'), Control::Intent(UiIntent::ViewToggle)),
            (key('/'), Control::Intent(UiIntent::FilterBegin)),
            (key('s'), Control::StartSelected),
            (key('q'), Control::Quit),
        ] {
            assert_eq!(list_on_lane(chord), want, "{chord:?} still routes normally");
        }
    }

    #[test]
    fn an_unbound_lane_verb_falls_through_to_the_group_fold() {
        // `keys { queues { narrow } }` leaves `narrow` unbound, so `h` on a lane row
        // falls through to `overview.group_collapse` — which a lane row has no group to fold
        // (the model's `selected_group_target` returns `None` there). The fall-through is the
        // whole point of looking `queues` up *first* rather than instead.
        let km = keymap_of("keys { queues { narrow [ ] } }");
        assert_eq!(
            list_on_lane_with(&km, key('h')),
            Control::Intent(UiIntent::GroupCollapse),
        );
        // Its twin is untouched.
        assert_eq!(list_on_lane_with(&km, key('l')), Control::QueueWiden);
        // And a rebind moves the verb onto the new chord, leaving the old one to `overview`.
        let km = keymap_of("keys { queues { narrow [ \",\" ]; widen [ \".\" ] } }");
        assert_eq!(list_on_lane_with(&km, key(',')), Control::QueueNarrow);
        assert_eq!(list_on_lane_with(&km, key('.')), Control::QueueWiden);
        assert_eq!(
            list_on_lane_with(&km, key('h')),
            Control::Intent(UiIntent::GroupCollapse),
        );
    }

    /// The queue fixture with its pane width stamped for `w`, as `draw_list` stamps it every
    /// frame. Without the stamp the section's name column floors at its minimum and every lane
    /// name renders elided — a *vacuous* green, not a red, which is why every render assertion
    /// below stamps per width.
    fn stamped_queue_board(w: u16) -> crate::model::DashboardModel {
        let mut m = crate::model::testkit::queue_board();
        m.set_list_content_width(list_content_width(w));
        m
    }

    /// The queue fixture whose `ops::io` lane is renamed to something far longer than any
    /// service name on the board — the shape that used to hold the `Service` column at its cap,
    /// and the one the decoupling has to leave alone.
    fn long_lane_board(w: u16) -> crate::model::DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::io") {
            card.queue = "ops::an-extremely-long-lane-name-indeed-yes".to_string();
        }
        m
    }

    /// The queue fixture whose `ops::gpu` lane — the one lane that draws all three runs — is
    /// renamed to a **separator-less** name, the way `long_lane_board` renames `ops::io`. The
    /// leg a flat-span fallback silently drops: a name spelling no `::` contributes no
    /// separator run, and the bar has to be hued anyway.
    fn sepless_lane_board(w: u16) -> crate::model::DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::gpu") {
            card.queue = "bulk".to_string();
        }
        m
    }

    /// The queue fixture whose `ops::io` lane is **paused** — `parallelism 0` (65c087f6), a
    /// width the lane really holds, so the number reads `0` and only the bar goes. No fixture
    /// on the board carries one otherwise, and it is the second of the two bar-less shapes.
    fn paused_lane_board(w: u16) -> crate::model::DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::io") {
            card.queue_parallelism = Some(0);
        }
        m
    }

    /// [`paused_lane_board`]'s sibling, with its one lane-mate badged `▷ Queued` too: a paused
    /// lane held `0`, waiting `1`. The board's `ops::io` members are all `Idle` otherwise, so
    /// no other fixture puts a waiter behind a bar-less lane — the shape this change is about.
    fn paused_lane_with_waiters_board(w: u16) -> crate::model::DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::io") {
            card.queue_parallelism = Some(0);
            card.badge = Badge::Queued;
        }
        m
    }

    /// The queue fixture whose `ops::gpu` lane is **narrowed under its holders** — the two
    /// members the board badges `▶ Busy`/`◎ Checking` still hold it while `parallelism` has
    /// dropped to `1`, the shape `QueueSlot::set_parallelism` leaves behind ("narrowing never
    /// touches a live guard"). No other fixture on the board is over its width, and it is the
    /// one shape whose bar runs past the capacity the lane declares.
    fn over_held_lane_board(w: u16) -> crate::model::DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::gpu") {
            card.queue_parallelism = Some(1);
        }
        m
    }

    /// The queue fixture whose `ops::io` lane has **no width at all** — every member reports
    /// `None` (wire skew, or a card that learned its lane from a live `Queued` event), so the
    /// lane reads `?` under `Parallelism`. The first of the two bar-less shapes, and the one no
    /// other fixture on the board carries.
    fn no_width_lane_board(w: u16) -> crate::model::DashboardModel {
        let mut m = stamped_queue_board(w);
        for card in m.cards.iter_mut().filter(|c| c.queue == "ops::io") {
            card.queue_parallelism = None;
        }
        m
    }

    /// The row index and row of `lane`'s **lane** row in `view` — matched by identity **and**
    /// kind, never `row_index_of`, whose `service.contains` would land on the `ops::gpu-render`
    /// *service* row first.
    fn lane_row<'v>(view: &'v ListView, lane: &str) -> (usize, &'v Row) {
        view.rows
            .iter()
            .enumerate()
            .find(|(_, r)| r.name == lane && matches!(r.kind, RowKind::Queue { .. }))
            .unwrap_or_else(|| panic!("the `{lane}` lane row"))
    }

    /// The [`CapacityRanges`] a lane row carries, for a test that has already matched its kind.
    fn lane_capacity(row: &Row) -> &CapacityRanges {
        match &row.kind {
            RowKind::Queue { capacity, .. } => capacity,
            other => panic!("not a lane row: {other:?}"),
        }
    }

    /// Assert every cell of the `Capacity` run at `range` paints what the composed `line` put
    /// there, in exactly the style `want` asks for over a row painted `row` — and hand back the
    /// `(fg, modifier)` pair observed, for the caller's pairwise-distinctness fold.
    ///
    /// The run's screen columns are folded from the **composed line's** own display width at
    /// the range's byte start, so a range that missed its glyphs fails here rather than passing
    /// on a neighbour's cells: this checks the layout's arithmetic as much as the paint. An
    /// empty run panics rather than passing vacuously.
    fn assert_capacity_run(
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

    /// The four runs of a lane row's `Capacity` field, each with the helper production asks for
    /// its style. One list, so a render assertion and a selected-row assertion cannot drift
    /// into two vocabularies — and so a re-hued badge moves both. The fence is nothing, like
    /// the free cells it stands beside, so it takes their recede — which is why the pairwise
    /// distinctness fold below runs over the **three** roles that must differ, not over this.
    fn capacity_roles(selected: bool, palette: Palette) -> [(&'static str, Style); 4] {
        [
            ("held", badge_style(Badge::Busy, selected, palette)),
            ("free", recede_style(true, selected, palette)),
            ("fence", recede_style(true, selected, palette)),
            ("waiting", badge_style(Badge::Queued, selected, palette)),
        ]
    }

    #[test]
    fn a_painted_lane_row_hues_its_held_free_and_waiting_runs() {
        // The four runs inside a lane's `Capacity` field
        // take the roles the badges two rows above already state — a held `▮` is a lane-mate
        // badged `▶ Busy`, a waiting `∙` one badged `▷ Queued`, and a free `▯` is nothing, so
        // it recedes; the `╎` fence between the two runs is nothing either, so it recedes with
        // them. Every expectation is **asked** from the helper production asks, never re-typed
        // as a colour, and the three that must differ are asserted pairwise-distinct in the
        // same row so a whole-line tint cannot pass. Driven over a `::`-qualified lane **and** a
        // separator-less one, because the second is the leg a flat-span fallback would drop.
        let (w, h) = (110u16, 21u16);
        let run = |glyph: char, n: usize| -> String { std::iter::repeat_n(glyph, n).collect() };
        for (m, lane) in [
            (stamped_queue_board(w), "ops::gpu"),
            (sepless_lane_board(w), "bulk"),
        ] {
            let view = list_view(&m, m.started, stock());
            let (d, row) = lane_row(&view, lane);
            let capacity = lane_capacity(row);
            // The ranges slice the glyph runs they claim — built from the constants, not typed
            // — so the render half below cannot be reading the wrong cells, and the counts are
            // the fixture's own (`▮▮▯ ╎ ∙`: two runs holding a lane of capacity 3, one run waiting).
            assert_eq!(
                (
                    &row.service[capacity.held.clone()],
                    &row.service[capacity.free.clone()],
                    &row.service[capacity.fence.clone()],
                    &row.service[capacity.waiting.clone()]
                ),
                (
                    run(crate::layout::QUEUE_CELL_HELD, 2).as_str(),
                    run(crate::layout::QUEUE_CELL_FREE, 1).as_str(),
                    crate::layout::QUEUE_FENCE,
                    run(crate::layout::QUEUE_PIP_WAITING, 1).as_str()
                ),
                "{lane}: the ranges do not address the fixture's own bar: {:?}",
                row.service
            );
            for palette in [Palette::Ansi, Palette::Rgb, Palette::Plain] {
                let terminal = render_list_buf(&m, w, h, palette);
                let buf = terminal.backend().buffer();
                let y = LIST_TITLE_ROWS + 1 + d as u16;
                let ranges = [
                    &capacity.held,
                    &capacity.free,
                    &capacity.fence,
                    &capacity.waiting,
                ];
                let seen: Vec<(Color, Modifier)> = capacity_roles(false, palette)
                    .into_iter()
                    .zip(ranges)
                    .map(|((what, want), range)| {
                        assert_capacity_run(
                            buf,
                            y,
                            &row.service,
                            range,
                            want,
                            row_style(false, palette),
                            &format!("{lane} ({palette:?}) {what}"),
                        )
                    })
                    .collect();
                // The whole point: three runs, three *different* looks, in one row. Under
                // `Plain` two of them share a fg (neither has one of its own) and are told
                // apart by weight alone, which is why the pair is the unit of comparison. The
                // fence is deliberately **not** a fourth look — it recedes with the free cells
                // — so it is held to that instead of to the distinctness.
                let [held, free, fence, waiting] = seen[..] else {
                    unreachable!("four runs")
                };
                let distinct = [held, free, waiting];
                for (i, a) in distinct.iter().enumerate() {
                    for b in &distinct[i + 1..] {
                        assert_ne!(
                            a, b,
                            "{lane} ({palette:?}): two runs paint alike, so a whole-line tint would pass: {seen:?}"
                        );
                    }
                }
                assert_eq!(
                    fence, free,
                    "{lane} ({palette:?}): the fence stopped receding with the free cells"
                );
                // …and the four-run partition still reconstructs the composed line byte for
                // byte: a run out of order degrades the whole cell to one flat, colourless
                // span behind a `debug_assert`, which is a silent loss of every hue above.
                let spans = queue_lane_spans(
                    &row.service,
                    row.name_range.clone(),
                    capacity,
                    false,
                    palette,
                );
                let rebuilt: String = spans.iter().map(|s| s.content.as_ref()).collect();
                assert_eq!(
                    rebuilt, row.service,
                    "{lane} ({palette:?}): the spans do not rebuild the line"
                );
                assert!(
                    spans.len() > 1,
                    "{lane} ({palette:?}): the partition degraded to one flat span: {spans:?}"
                );
            }
        }
    }

    #[test]
    fn an_over_held_lane_hues_its_extra_cell_like_the_one_beside_it() {
        // A lane draining a narrow draws one `▮` per holder, the
        // one past its declared width included, and that extra cell is the **same** glyph in
        // the **same** style as the one inside the width — the field gains no fourth glyph and
        // no new hue, and what tells the two apart is the `Parallelism` count beside it. Its
        // free run is structurally empty (the bar's target is the holder count, so every cell
        // is held), which is why this is a sibling of
        // `a_painted_lane_row_hues_its_held_free_and_waiting_runs` rather than a leg inside its
        // four-range loop — `assert_capacity_run` panics on an empty run. Every expectation is
        // **asked** from `capacity_roles`, so a re-hued `▶ Busy` moves this with production.
        let (w, h) = (110u16, 21u16);
        let run = |glyph: char, n: usize| -> String { std::iter::repeat_n(glyph, n).collect() };
        let (m, lane) = (over_held_lane_board(w), "ops::gpu");
        let view = list_view(&m, m.started, stock());
        let (d, row) = lane_row(&view, lane);
        let capacity = lane_capacity(row);
        // The ranges first, built from the constants: two held cells for the fixture's two
        // holders on a one-wide lane, no free cell at all, then the door and its one pip.
        assert_eq!(
            (
                &row.service[capacity.held.clone()],
                &row.service[capacity.free.clone()],
                &row.service[capacity.fence.clone()],
                &row.service[capacity.waiting.clone()]
            ),
            (
                run(crate::layout::QUEUE_CELL_HELD, 2).as_str(),
                "",
                crate::layout::QUEUE_FENCE,
                run(crate::layout::QUEUE_PIP_WAITING, 1).as_str()
            ),
            "{lane}: the ranges do not address an over-held bar: {:?}",
            row.service
        );
        // …and the fixture really is over its width: the model's own fold reads a width of `1`
        // holding `2`, so the two `▮` above are the `Held` count and the `Parallelism` cell
        // beside them is what resolves them against a full two-wide lane.
        let fold = m
            .queue_lanes()
            .into_iter()
            .find(|l| l.lane == lane)
            .expect("the fixture's own lane");
        assert_eq!(
            (fold.parallelism, fold.held),
            (Some(1), 2),
            "{lane}: the fixture is not over its width"
        );
        for palette in [Palette::Ansi, Palette::Rgb, Palette::Plain] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let y = LIST_TITLE_ROWS + 1 + d as u16;
            let roles = capacity_roles(false, palette);
            // `assert_capacity_run` holds **every** cell of the run to one style, so driving the
            // whole two-cell `▮` run through it *is* the claim that the cell past the width
            // paints like the one inside it.
            let seen: Vec<(Color, Modifier)> = [
                (&roles[0], &capacity.held),
                (&roles[2], &capacity.fence),
                (&roles[3], &capacity.waiting),
            ]
            .into_iter()
            .map(|((what, want), range)| {
                assert_capacity_run(
                    buf,
                    y,
                    &row.service,
                    range,
                    *want,
                    row_style(false, palette),
                    &format!("{lane} ({palette:?}) {what}"),
                )
            })
            .collect();
            // Three roles, three *different* looks, so a whole-field tint cannot pass the run
            // above — the free cells are not in this fold because there are none to hue.
            for (i, a) in seen.iter().enumerate() {
                for b in &seen[i + 1..] {
                    assert_ne!(
                        a, b,
                        "{lane} ({palette:?}): two runs paint alike, so a whole-field tint would pass: {seen:?}"
                    );
                }
            }
            // …and the partition still reconstructs the composed line byte for byte with an
            // empty free run between the bar and the door: out of order it would degrade to
            // one flat, colourless span behind a `debug_assert`.
            let spans = queue_lane_spans(
                &row.service,
                row.name_range.clone(),
                capacity,
                false,
                palette,
            );
            let rebuilt: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(
                rebuilt, row.service,
                "{lane} ({palette:?}): the spans do not rebuild the line"
            );
            assert!(
                spans.len() > 1,
                "{lane} ({palette:?}): the partition degraded to one flat span: {spans:?}"
            );
        }
    }

    #[test]
    fn a_selected_lane_row_keeps_its_bar_hues_and_quiets_its_free_cell() {
        // On the selection bar each helper's own on-bar leg applies — held and the pips
        // keep their hues exactly as a `▶ Busy`/`▷ Queued` badge does, while the free cell
        // drops its fg and cancels the row's BOLD. Both legs are **asked** from the helpers
        // with `selected = true`, so neither is re-spelled and a change to `recede_style` moves
        // the test with production. The lane is picked by index rather than `SelectLast`,
        // because `ops::gpu` is the one lane on the fixture that draws all four runs — the last
        // lane, `wide`, has nobody waiting, so it draws neither fence nor pip.
        let (w, h) = (110u16, 21u16);
        let mut m = stamped_queue_board(w);
        let d = lane_row(&list_view(&m, m.started, stock()), "ops::gpu").0;
        m.select_index(d);
        let view = list_view(&m, m.started, stock());
        assert_eq!(view.selected, Some(d), "the cursor sits on the lane row");
        let row = &view.rows[d];
        let capacity = lane_capacity(row).clone();
        for palette in [Palette::Ansi, Palette::Rgb, Palette::Plain] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let y = LIST_TITLE_ROWS + 1 + d as u16;
            let ranges = [
                &capacity.held,
                &capacity.free,
                &capacity.fence,
                &capacity.waiting,
            ];
            let seen: Vec<(Color, Modifier)> = capacity_roles(true, palette)
                .into_iter()
                .zip(ranges)
                .map(|((what, want), range)| {
                    assert_capacity_run(
                        buf,
                        y,
                        &row.service,
                        range,
                        want,
                        row_style(true, palette),
                        &format!("selected ({palette:?}) {what}"),
                    )
                })
                .collect();
            let [held, free, fence, waiting] = seen[..] else {
                unreachable!("four runs")
            };
            assert_eq!(
                fence, free,
                "{palette:?}: the fence left the free cells' on-bar leg"
            );
            assert!(
                held.1.contains(Modifier::BOLD),
                "{palette:?}: a held cell lost its weight on the bar"
            );
            assert!(
                waiting.1.contains(Modifier::DIM),
                "{palette:?}: a pip lost its step on the bar"
            );
            assert!(
                free.1.contains(Modifier::DIM),
                "{palette:?}: the free cell stopped receding"
            );
            if palette.on() {
                // The coloured bar: the free cell inherits the row's fg (which reads on the
                // blue) instead of sinking a `DarkGray` into it, and the row's BOLD is gone.
                assert_eq!(
                    free.0,
                    row_style(true, palette).fg.unwrap_or(Color::Reset),
                    "{palette:?}: the free cell kept an fg of its own on the bar"
                );
                assert!(
                    !free.1.contains(Modifier::BOLD),
                    "{palette:?}: the free cell kept the row's BOLD"
                );
            } else {
                // `Plain` has no colour bar to drop an fg onto, so `recede_style` takes its
                // ungated muted leg — the same fg the `::` on this very line keeps.
                assert_eq!(
                    free.0,
                    palette.always_hue(Hue::Muted),
                    "under Plain the free cell dropped the muted leg the `::` beside it keeps"
                );
            }
        }
    }

    #[test]
    fn a_barless_or_paused_lane_paints_no_hued_cell() {
        // The two shapes with neither capacity nor a holder to
        // picture — a lane whose width the daemon has not sent (`?`) and a **paused** one
        // (`parallelism 0`), each holding nothing — draw no bar, and with nobody standing
        // behind them no door and no pip either, so all four runs are empty at the field's own
        // offset and there is nothing to hue. It is *holding nothing* that empties the field
        // and not the pause: `queue_board`'s only `ops::io` member is badged `Idle`, so neither
        // fixture has a holder, and a paused lane that still does draws its cell
        // (`an_over_held_lane_hues_its_extra_cell_like_the_one_beside_it`). The waiting leg is
        // `a_paused_lane_with_waiters_hues_its_door_and_its_pips` below. The line paints
        // byte-identically to the one the layout composed, and no cell on it wears a badge's
        // weight. These are the only blank cases left: a lane wider than the field draws a cut
        // bar, not nothing.
        let (w, h) = (110u16, 21u16);
        for (m, lane) in [
            (no_width_lane_board(w), "ops::io"),
            (paused_lane_board(w), "ops::io"),
        ] {
            let view = list_view(&m, m.started, stock());
            let (d, row) = lane_row(&view, lane);
            let capacity = lane_capacity(row);
            let empty = capacity.held.start..capacity.held.start;
            assert_eq!(
                (
                    capacity.held.clone(),
                    capacity.free.clone(),
                    capacity.fence.clone(),
                    capacity.waiting.clone()
                ),
                (empty.clone(), empty.clone(), empty.clone(), empty),
                "{lane}: a lane with no capacity and no holder has runs off the field's offset"
            );
            assert!(
                row.service.get(capacity.waiting.clone()).is_some(),
                "{lane}: an absent run must still be `get`-able: {:?}",
                row.service
            );
            // The displayed name's own span, in screen columns — the one place a `DIM` on this
            // line is legitimate.
            let name = row.service[..row.name_range.start].width()
                ..row.service[..row.name_range.end].width();
            for palette in [Palette::Ansi, Palette::Rgb, Palette::Plain] {
                let terminal = render_list_buf(&m, w, h, palette);
                let buf = terminal.backend().buffer();
                let y = LIST_TITLE_ROWS + 1 + d as u16;
                let line = row_text(buf, y, w);
                assert_eq!(
                    line.trim_end(),
                    as_painted(&row.service).trim_end(),
                    "{lane} ({palette:?}): the line moved"
                );
                for x in 0..row.service.width() {
                    let cell = buf.cell((x as u16, y)).expect("a painted cell");
                    assert!(
                        !cell.modifier.contains(Modifier::BOLD),
                        "{lane} ({palette:?}): column {x} wears a held cell's weight: {line:?}"
                    );
                    assert!(
                        !cell.modifier.contains(Modifier::DIM) || name.contains(&x),
                        "{lane} ({palette:?}): column {x} wears a pip's step: {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_paused_lane_with_waiters_hues_its_door_and_its_pips() {
        // A lane paused at `parallelism 0` with a
        // lane-mate badged `▷ Queued` behind it opens its `Capacity` field with the door and
        // stacks its pips behind it — nothing inside. The door wears the muted recede the free
        // cells take and the pips `▷ Queued`'s own step, both **asked** from `capacity_roles` so a
        // re-hued badge moves this with it, and no cell on the line wears a held cell's weight
        // because there is no held cell. `assert_capacity_run` panics on an empty run, so the two
        // bar runs are asserted empty by range instead of driven through it.
        let (w, h) = (110u16, 21u16);
        let run = |glyph: char, n: usize| -> String { std::iter::repeat_n(glyph, n).collect() };
        let (m, lane) = (paused_lane_with_waiters_board(w), "ops::io");
        let view = list_view(&m, m.started, stock());
        let (d, row) = lane_row(&view, lane);
        let capacity = lane_capacity(row);
        // The ranges first, built from the constants: `held` and `free` empty at the field's
        // own offset, the door opening it, one pip for the fixture's one waiter.
        let empty = capacity.held.start..capacity.held.start;
        assert_eq!(
            (capacity.held.clone(), capacity.free.clone()),
            (empty.clone(), empty),
            "{lane}: a paused lane drew a bar run: {:?}",
            row.service
        );
        assert_eq!(
            (
                &row.service[capacity.fence.clone()],
                &row.service[capacity.waiting.clone()]
            ),
            (
                crate::layout::QUEUE_FENCE_LEAD,
                run(crate::layout::QUEUE_PIP_WAITING, 1).as_str()
            ),
            "{lane}: the door and the pips are not where the ranges say: {:?}",
            row.service
        );
        // The displayed name's own span, in screen columns — the one place a `DIM` outside the
        // door and the pips is legitimate.
        let name =
            row.service[..row.name_range.start].width()..row.service[..row.name_range.end].width();
        for palette in [Palette::Ansi, Palette::Rgb, Palette::Plain] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let y = LIST_TITLE_ROWS + 1 + d as u16;
            let roles = capacity_roles(false, palette);
            let seen: Vec<(Color, Modifier)> =
                [(&roles[2], &capacity.fence), (&roles[3], &capacity.waiting)]
                    .into_iter()
                    .map(|((what, want), range)| {
                        assert_capacity_run(
                            buf,
                            y,
                            &row.service,
                            range,
                            *want,
                            row_style(false, palette),
                            &format!("{lane} ({palette:?}) {what}"),
                        )
                    })
                    .collect();
            assert_ne!(
                seen[0], seen[1],
                "{lane} ({palette:?}): the door and the pips paint alike, so a whole-field tint would pass"
            );
            // No held cell was drawn, so no cell on the line may wear one's weight — and the
            // `DIM` the door and the pips do wear is confined to the field they were composed
            // into, never smeared over a number beside it.
            let field = row.service[..capacity.fence.start].width()
                ..row.service[..capacity.waiting.end].width();
            let line = row_text(buf, y, w);
            for x in 0..row.service.width() {
                let cell = buf.cell((x as u16, y)).expect("a painted cell");
                assert!(
                    !cell.modifier.contains(Modifier::BOLD),
                    "{lane} ({palette:?}): column {x} wears a held cell's weight: {line:?}"
                );
                assert!(
                    !cell.modifier.contains(Modifier::DIM)
                        || name.contains(&x)
                        || field.contains(&x),
                    "{lane} ({palette:?}): column {x} wears a step of its own: {line:?}"
                );
            }
            // …and the line paints byte-identically to the one the layout composed, through a
            // four-run partition two of whose runs are empty.
            assert_eq!(
                line.trim_end(),
                as_painted(&row.service).trim_end(),
                "{lane} ({palette:?}): the line moved"
            );
            let spans = queue_lane_spans(
                &row.service,
                row.name_range.clone(),
                capacity,
                false,
                palette,
            );
            let rebuilt: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(
                rebuilt, row.service,
                "{lane} ({palette:?}): the spans do not rebuild the line"
            );
        }
    }

    #[test]
    fn a_selected_lane_row_wears_a_service_rows_selection_bar_band_and_all() {
        // A lane row carries no badge, so its whole line takes the neutral
        // selection style — which is byte-identical to a **service** row's for every badge,
        // since `stopped_recede` is false whenever the row is selected. Asserted over the
        // badge set rather than against a hand-written `Style`, so a future tint that broke
        // the promise fails here.
        for badge in [
            Badge::Idle,
            Badge::Busy,
            Badge::Queued,
            Badge::Checking,
            Badge::Stopped,
            Badge::Crashed,
            Badge::Stopping,
            Badge::Starting,
        ] {
            for palette in [Palette::Ansi, Palette::Plain] {
                assert_eq!(
                    row_line_style(badge, true, palette),
                    row_style(true, palette),
                    "{badge:?} (palette={palette:?}): a selected row's bar is the neutral one"
                );
            }
        }
        // …and the bar runs the **whole** table width on the observed render, not just the
        // grid's cells: the section escapes the grid, so its overpaint has to carry the style
        // or the bar would stop at the emptied `Service` cell.
        let (w, h) = (110u16, 21u16);
        let mut m = stamped_queue_board(w);
        m.apply_intent(UiIntent::SelectLast); // the last lane row
        let view = crate::layout::list_view(&m, m.started, stock());
        let selected = view.selected.expect("a selected row");
        assert!(matches!(view.rows[selected].kind, RowKind::Queue { .. }));
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let y = LIST_TITLE_ROWS + 1 + selected as u16;
            let want = row_style(true, palette);
            for x in 0..w {
                // The column a wide glyph *covers* is exempt: `ratatui` blanks it as the line
                // paints and its diff never emits it — "no double-width cell is followed by a
                // non-blank cell" is the buffer's stated contract — so on screen the lane's
                // two-cell 🧵 lead (and any CJK lane name) owns both its columns and the bar
                // reads unbroken. Every column the terminal is actually sent is the bar's.
                if x > 0 && buf.cell((x - 1, y)).is_some_and(|c| c.symbol().width() > 1) {
                    continue;
                }
                let cell = buf.cell((x, y)).expect("a painted cell");
                assert_eq!(
                    (cell.bg, cell.modifier.contains(Modifier::REVERSED)),
                    (
                        want.bg.unwrap_or(cell.bg),
                        want.add_modifier.contains(Modifier::REVERSED)
                    ),
                    "{palette:?}: the selection bar stops at column {x}: {:?}",
                    row_text(buf, y, w)
                );
            }
        }
    }

    #[test]
    fn the_queues_section_renders_its_own_table() {
        // The section paints its own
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
        let cols = crate::layout::queue_cols(
            m.list_content_width(),
            m.queue_lanes()
                .iter()
                .map(|lane| lane.lane.width())
                .max()
                .expect("the fixture's lanes"),
        );
        let section = crate::layout::queue_header_line(cols);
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
        // weight `render_list` gives the list's own column-header row, which is what the
        // retired bold `Queues` word was carrying.
        let y = header as u16;
        for x in 0..section.width() as u16 {
            assert!(
                buf.cell((x, y))
                    .is_some_and(|c| c.modifier.contains(Modifier::BOLD)),
                "the header row is not bold at column {x}: {section:?}"
            );
        }
        // At 110 columns the section **fills** them — the header line is
        // exactly the list's content width, its last column (`Waiting`, 7 wide and full) ending
        // on the terminal's right edge rather than parking the remainder there.
        assert_eq!(
            section.width(),
            list_content_width(w),
            "the section stopped short of the screen: {section:?}"
        );
        // The three lanes, in order, each as one whole composed line at column 0 — the name
        // column fit to the board's own `ops::gpu`, the slack spent on `Capacity` alone, and every
        // count flush at its own header's first letter: `wide`'s two-digit `12` opens in the
        // same screen column as `ops::gpu`'s one-digit `3` above it. `wide` is the case —
        // capacity 12, where the field painted **blank** before this change and now
        // draws one cell per unit of capacity with room to spare. Read off the buffer, so
        // the two-cell 🧵 lead shows here as the glyph plus the blank cell it covers plus its
        // own single space — three columns, exactly as the layout composes them
        // ([`as_painted`]).
        for (i, want) in [
            "🧵  ops::gpu   ▮▮▯ ╎ ∙                                                             3             2      1",
            "🧵  ops::io    ▯                                                                   1             0      0",
            "🧵  wide       ▯▯▯▯▯▯▯▯▯▯▯▯                                                        12            0      0",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(painted[header + 1 + i], want, "lane {i}: {painted:#?}");
        }
        // Every column of every lane line starts under its header's label — measured off the
        // painted screen, not off the composer, so a rect that started anywhere but column 0
        // fails here.
        for label in ["Queue", "Capacity", "Parallelism", "Held", "Waiting"] {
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
        // "`State` sits right of `Capacity`", which was only ever true of the widths the two
        // ladders happened to hold: both tables stretch now, and either may pass the other.
        let capacity_x = section.find("Capacity").expect("the Capacity label");
        assert_eq!(
            capacity_x,
            cols.name + COLUMN_SPACING as usize,
            "the section's second column is off its own ladder: {section:?}"
        );
        let head = header_line(buf, w);
        for label in ["Service", "State", "Trigger", "Last Activity", "Next Run"] {
            assert_ne!(
                head.find(label).expect("a list column header"),
                capacity_x,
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
        m.apply_intent(crate::model::UiIntent::ToggleCollapse);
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
        // The section's floor is now **its own** — the folded name column plus the 48
        // cells its four fixed columns and their gaps cost — not the list's shed ladder. At and
        // above that width every lane paints whole with no eliding `…`; one column below it,
        // the name column loses a cell and the names elide (the numbers never do).
        //
        // Driven on the adversarial fixture *and* on the long-named variant, whose lane name
        // used to hold the `Service` column at its cap — each at its own floor, derived below
        // from that fixture's own lane names.
        let painted = |m: &crate::model::DashboardModel, w: u16| -> Vec<String> {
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
            let floor = (crate::layout::QUEUE_LANE_PREFIX_W
                + widest
                + crate::layout::queue_floor_cols()) as u16;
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
                // `Capacity` field, so a surviving digit at the end *is* the surviving number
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
        let (w, h) = (110u16, 21u16);
        let plain = stamped_queue_board(w);
        let renamed = long_lane_board(w);
        let before = list_view(&plain, plain.started, stock());
        let after = list_view(&renamed, renamed.started, stock());
        let lane = after
            .rows
            .iter()
            .find(|r| r.name == "ops::an-extremely-long-lane-name-indeed-yes")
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
        let state_x = |m: &crate::model::DashboardModel| {
            let terminal = render_list_buf(m, w, h, Palette::Plain);
            header_line(terminal.backend().buffer(), w)
                .find("State")
                .expect("the State column header")
        };
        assert_eq!(state_x(&renamed), state_x(&plain));
        // Under the content fit this rename moved the whole table, counts included.
        let section = |m: &crate::model::DashboardModel| {
            let terminal = render_list_buf(m, w, h, Palette::Plain);
            let buf = terminal.backend().buffer();
            (0..h)
                .map(|y| row_text(buf, y, w))
                .find(|line| line.trim_end().starts_with("Queue "))
                .expect("the section's header row")
        };
        let (renamed_head, plain_head) = (section(&renamed), section(&plain));
        for label in ["Parallelism", "Held", "Waiting"] {
            assert_eq!(
                renamed_head.find(label),
                plain_head.find(label),
                "the longest lane name moved the section's {label:?} column"
            );
        }
        assert_ne!(
            renamed_head.find("Capacity"),
            plain_head.find("Capacity"),
            "the bar did not follow the lane name it belongs to: {renamed_head:?}"
        );
    }

    #[test]
    fn a_painted_lane_row_recedes_its_name_separators() {
        // The lane name's `::` still recedes now
        // that the whole line escapes the grid, because `render_queue_rows` carries the split
        // on its overpaint. A pure-function test cannot see this — the production call site
        // moved off the `Service` cell — so this is the assertion that fails if the recede is
        // ever dropped from the paint.
        let (w, h) = (110u16, 21u16);
        let m = stamped_queue_board(w);
        let view = list_view(&m, m.started, stock());
        let (d, row) = view
            .rows
            .iter()
            .enumerate()
            .find(|(_, r)| r.name == "ops::gpu")
            .expect("the `ops::gpu` lane row");
        for palette in [Palette::Ansi, Palette::Plain] {
            let terminal = render_list_buf(&m, w, h, palette);
            let buf = terminal.backend().buffer();
            let y = LIST_TITLE_ROWS + 1 + d as u16;
            let line = row_text(buf, y, w);
            // The `::` sits where the **composed** line puts it, in cells: a byte offset is
            // not a screen column (🧵 is 4 bytes over 2 cells), and the *dump* is not one
            // either — it carries a filler space for the cell the wide lead covers.
            let sep =
                row.service[..row.service.find("::").expect("the lane name's separator")].width();
            let want = recede_style(true, false, palette);
            for x in sep..sep + 2 {
                let cell = buf.cell((x as u16, y)).expect("a painted separator cell");
                assert_eq!(
                    (cell.fg, cell.modifier.contains(Modifier::DIM)),
                    (want.fg.unwrap_or(cell.fg), true),
                    "{palette:?}: the `::` at column {x} does not recede: {line:?}"
                );
            }
            // Its neighbours keep full weight — otherwise a whole-line dim would pass above.
            let name = buf
                .cell(((sep - 1) as u16, y))
                .expect("a painted name cell");
            assert!(
                !name.modifier.contains(Modifier::DIM),
                "{palette:?}: the whole name receded, not just its separators: {line:?}"
            );
        }
        assert_eq!(&row.service[row.name_range.clone()], "ops::gpu");
    }

    #[test]
    fn elide_spans_cuts_at_the_budget_with_one_ellipsis() {
        // The clip `render_queue_rows` fits its composed line with. A line that fits comes back
        // **unchanged** — same spans, same styles — which is what keeps the recede's byte
        // partition intact at every width the whole line paints at; one that overruns is cut
        // span-wise, ending in a single `…` in the style of the span it cut.
        let styled = Style::default().add_modifier(Modifier::DIM);
        let spans = || {
            vec![
                Span::raw("🧵 ops".to_string()),
                Span::styled("::", styled),
                Span::raw("gpu   ▮▮▯".to_string()),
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
            // Every surviving span keeps its own style — the `::` still recedes wherever it
            // still paints.
            for span in &cut {
                if span.content.contains("::") {
                    assert_eq!(
                        span.style, styled,
                        "budget {budget}: the recede was flattened"
                    );
                }
            }
        }
        // A zero budget paints nothing rather than an ellipsis it has no cell for.
        assert!(elide_spans(spans(), 0).is_empty());
    }

    #[test]
    fn the_painted_lane_spans_partition_the_composed_line() {
        // The spans
        // `render_queue_rows` builds — the name's recede, the three capacity runs, then the width
        // clip — concatenate back to `Row::service` byte for byte whenever the rect holds the
        // whole line. That is what makes `row.service[row.name_range]` still exactly the lane
        // name on screen, and what a string-first elision would silently break. It holds over
        // the whole section, so the bar-less `wide` lane (three empty runs) rides it too.
        let m = stamped_queue_board(110);
        let view = list_view(&m, m.started, stock());
        for row in view
            .rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Queue { .. }))
        {
            for palette in [Palette::Ansi, Palette::Rgb, Palette::Plain] {
                for selected in [false, true] {
                    let spans = queue_lane_spans(
                        row.service.as_str(),
                        row.name_range.clone(),
                        lane_capacity(row),
                        selected,
                        palette,
                    );
                    let clipped = elide_spans(spans, 110);
                    let text: String = clipped.iter().map(|s| s.content.to_string()).collect();
                    assert_eq!(text, row.service, "{palette:?}: the spans lost a byte");
                }
            }
        }
    }
}
