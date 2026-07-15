//! The **pure** dashboard view-model and its event reducer (ADR-0024).
//!
//! No TTY and no clock: timestamps arrive as data (the shell stamps each event
//! with its arrival [`Instant`] and passes it to [`DashboardModel::apply`]), so
//! the whole model is a deterministic fold over [`ServiceEvent`]s and is
//! unit-tested without a terminal.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::event::ServiceEvent;
use crate::history::FireRing;
use crate::logring::{LogEntry, LogRing};
use crate::logsink::LogLine;
use crate::logview::{civil_date, wrap_rows_of};
use crate::tracetree::TraceTree;
use crate::treeview::{self, TreeRow};

/// The **minimum** sparkline window — what a very narrow terminal keeps (ADR-0036). The
/// per-card ring is now sized to the Activity column (deep enough that a full ring fills
/// the whole column, [`set_ring_capacity`](DashboardModel::set_ring_capacity)), but never
/// below this floor: at the 1 s `SAMPLE_CADENCE` a 256-sample window is ~4¼ minutes, long
/// enough that several fires/idle gaps stay visible even on a narrow terminal. A bare card
/// with no model context seeds at this floor; the shell floors its width-derived capacity
/// against it.
pub(crate) const RING_CAPACITY_FLOOR: usize = 256;

/// A service's current lifecycle state badge.
///
/// The six service states form a total machine: a service begins
/// [`Starting`](Badge::Starting) (arming — its `init` is running), lifts to
/// [`Idle`](Badge::Idle) on `service_armed`, and a fire moves it to
/// [`Busy`](Badge::Busy) and back to `Idle`. A control stop drives it
/// [`Stopping`](Badge::Stopping) → [`Stopped`](Badge::Stopped); a `Start` re-arms it
/// `Stopped`/`Crashed` → `Starting`. An **involuntary** exit (an `init` fault,
/// [`ServiceEvent::Crashed`]) lands it [`Crashed`](Badge::Crashed) — the terminal
/// alarm, distinct from a voluntary `Stopped`.
///
/// `Starting` and `Stopping` are the two **transitional** states. They are sourced
/// front-end side: the dashboard owns the control channel, so it sets them
/// optimistically (at launch / when it sends a `Start`/`Stop`), and the engine's
/// existing `service_armed` / `service_paused(true)` events confirm the terminal
/// `Idle` / `Stopped`.
///
/// A **transient** fire fault no longer changes state (it bumps the Errors column and
/// the service stays `Idle`); only an unrecoverable exit reaches `Crashed`.
///
/// The quit overlay shows **per-card** drain progress (ADR-0026). As each service's
/// thread joins, the engine emits `service_paused(true)`, which settles that card to
/// [`Stopped`](Badge::Stopped) through the normal fold; the layout renders every
/// not-yet-settled card as [`stopping`](Badge::Stopping) while quitting. The stored
/// badge is untouched by the overlay (it only reads it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    /// Arming: the thread is spawning / `init` is running, before it goes `Idle`. A
    /// **transitional** state (the initial seed at launch, and where a re-`Start` lands).
    Starting,
    /// Armed and waiting for the next fire.
    Idle,
    /// A fire is in flight.
    Busy,
    /// A control stop is in flight: its drain has begun, not yet confirmed `Stopped`. A
    /// **transitional** state, set optimistically when the dashboard sends the `Stop`.
    Stopping,
    /// Voluntarily stopped (a control `Stop`, or a reconcile-added service not yet
    /// started). Terminal until a `Start` re-arms it.
    Stopped,
    /// Exited **involuntarily** — its `init` faulted ([`ServiceEvent::Crashed`]). The
    /// terminal alarm state; a `Start` recovers it. Distinct from a transient fire
    /// fault, which leaves the service `Idle`.
    Crashed,
}

impl Badge {
    /// The label rendered in the list's `state` cell: the full state word
    /// (`Starting` / `Idle` / `Busy` / `Stopping` / `Stopped` / `Crashed`).
    ///
    /// **Casing system (ADR-0032).** A status *state word* is a named status **value**,
    /// exactly like the Title-Case column labels ([`Column::label`]), so it leads with a
    /// capital — the lone definition feeding the list cell, the contextual footer, and the
    /// info/log titles, so capitalizing here lands uniformly on every status surface. What
    /// stays lowercase is true connector prose, keybinding hints, the brand `afkd`, and the
    /// `orphan` config-state tag — not status values. The `Crashed` alarm still
    /// carries its alarm in the red+bold style and the word, not in caps beyond the lead.
    /// The labels are full words (not the old jammed 4-char abbreviations), so the `state`
    /// column is sized to the widest (`Stopping`/`Starting`); casing leaves width unchanged.
    ///
    /// [`Column::label`]: crate::layout::Column::label
    pub fn label(self) -> &'static str {
        match self {
            Badge::Starting => "Starting",
            Badge::Idle => "Idle",
            Badge::Busy => "Busy",
            Badge::Stopping => "Stopping",
            Badge::Stopped => "Stopped",
            Badge::Crashed => "Crashed",
        }
    }

    /// Whether `s` (start) applies to a service in this state (ADR-0026 §key gating):
    /// only a **stopped** or **crashed** (terminal) service can be started — never a
    /// transitional `starting`/`stopping` or an already-live one.
    pub fn can_start(self) -> bool {
        matches!(self, Badge::Stopped | Badge::Crashed)
    }

    /// Whether `x` (stop) applies to a service in this state (ADR-0026 §key gating):
    /// only a live **idle** or **busy** service can be stopped — not one already
    /// `stopping`/`stopped` or terminal.
    pub fn can_stop(self) -> bool {
        matches!(self, Badge::Idle | Badge::Busy)
    }

    /// Whether `t` (trigger) applies to a service in this state: the single source of
    /// truth for "is a fire live", read by **both** the `[t] trigger` footer hint
    /// (`layout.rs`) and the client's fire-command dispatch (`afkd top`) so the advertised
    /// key and the acted-on key can never drift. A fire forces one run of any idle service
    /// whatever its trigger kind; only **idle** (armed and waiting) qualifies — a
    /// stopped/crashed/transitional/busy service cannot fire.
    pub fn can_fire(self) -> bool {
        matches!(self, Badge::Idle)
    }

    /// Whether the service is **alive** for the sparkline baseline gate (ADR-0036): the
    /// four live/transitional states (`Starting`/`Idle`/`Busy`/`Stopping`) render a
    /// baseline low line under the Activity column, while the terminal / not-running
    /// states (`Stopped`/`Crashed`) may render blank. The single source of the
    /// alive ⟹ baseline gate `layout.rs` feeds to [`sparkline`](crate::sparkline::sparkline).
    pub fn is_alive(self) -> bool {
        matches!(
            self,
            Badge::Starting | Badge::Idle | Badge::Busy | Badge::Stopping
        )
    }

    /// The leading status glyph for the `state` cell: `●` idle, `▶` busy, `✕` crashed,
    /// `◐` stopping (half-filled = draining/in-transition), `○` stopped, `◌` starting
    /// (dotted circle = forming/not-yet-armed).
    ///
    /// Alignment matters, but this set is **not** uniformly East Asian Width *Narrow*:
    /// `▶` (U+25B6) and `◐` (U+25D0) are EAW *Ambiguous* with emoji-presentation, and
    /// `○` (U+25CB) and the pre-existing `●` (U+25CF) are EAW *Ambiguous* too — an
    /// emoji-first or CJK-wide terminal may render any of them double-width and shift the
    /// columns to their right. The single-width guarantee is therefore **best-effort**:
    /// it holds on non-CJK terminals and on any terminal configured ambiguous=narrow (the
    /// common default), matching how `●` was already caveated. These glyphs are the
    /// deliberate authored choice for the state vocabulary; `✕` (U+2715) and `◌`
    /// (U+25CC) are unambiguously Narrow.
    pub fn glyph(self) -> char {
        match self {
            Badge::Starting => '◌',
            Badge::Idle => '●',
            Badge::Busy => '▶',
            Badge::Stopping => '◐',
            Badge::Stopped => '○',
            Badge::Crashed => '✕',
        }
    }
}

/// The run's lifecycle state for the dashboard header (slice 5). A **single** total
/// state replaces the old `running: bool` + `quitting: bool` pair, which encoded four
/// combinations for three legal states (the fourth — not-running *and* not-quitting —
/// was meaningless). The header renders via a total `match` over this, so no illegal
/// pair can reach the screen.
///
/// The transitions are a small DAG: a run begins [`Running`](RunState::Running), `q` moves
/// it to [`Quitting`](RunState::Quitting) via
/// [`begin_quitting`](DashboardModel::begin_quitting), and a config that never armed any
/// service (a refused build) is seeded [`Stopped`](RunState::Stopped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// The supervisor is live; services are armed and firing.
    Running,
    /// `q` was pressed: the graceful drain is in flight (ADR-0026). The dashboard keeps
    /// rendering the drain until the supervisor finishes.
    Quitting,
    /// The run never started (a refused build) or has fully stopped — the dashboard is
    /// shown only to surface the pinned refusal flash, with no live supervisor behind it.
    Stopped,
}

/// The outcome of a **completed** fire (ADR-0034): the compact word the info view's
/// `Last fire` row shows inside its parenthetical (`(ok, 4s)` / `(failed, …)`). A
/// terse value, not a status state word — the casing system (ADR-0032) reserves the
/// capital lead for status *states*, so this stays lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireOutcome {
    /// The fire finished cleanly ([`ServiceEvent::FireOk`]).
    Ok,
    /// The fire faulted ([`ServiceEvent::FireFailed`]).
    Failed,
}

impl FireOutcome {
    /// The lowercase outcome word for the info view's `Last fire` parenthetical
    /// (`ok`/`failed`).
    pub fn word(self) -> &'static str {
        match self {
            FireOutcome::Ok => "ok",
            FireOutcome::Failed => "failed",
        }
    }
}

/// A **completed** fire's record (ADR-0034), the source of the info view's `Last fire`
/// row: when it finished, whether it succeeded, and how long it ran. Recorded by
/// [`complete_fire`](DashboardModel::complete_fire) on each `FireOk`/`FireFailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastFire {
    /// The completion instant (the arrival `at` of the `FireOk`/`FireFailed`).
    pub at: Instant,
    /// Whether the fire finished cleanly or faulted.
    pub outcome: FireOutcome,
    /// The engine-measured fire duration carried on the completion event.
    pub duration: Duration,
}

/// One service's card in the dashboard.
#[derive(Debug, Clone)]
pub struct CardModel {
    /// The service name.
    pub name: String,
    /// The trigger kind + cadence label (e.g. `"interval 30s"`), seeded from config.
    pub trigger_label: String,
    /// The **expanded** trigger string for the info view's `Trigger` row (ADR-0034):
    /// the kind plus each present setting (`interval · every 30s`), formatted app-side
    /// and handed across pre-rendered (the settings tree never enters the pure core).
    /// Defaults to [`trigger_label`](Self::trigger_label) (the bare-kind fallback the
    /// app overwrites); kinds outside the expansion set keep that bare value.
    pub trigger_detail: String,
    /// Whether the service applies an `in_sandbox`/`in_worktree` scope, seeded from
    /// config (ADR-0024 §0.5) — the sandbox/net indicator source, never probed.
    // retained for ADR-0026 sandbox/net indicator (control seam slice consumes it)
    pub confined: bool,
    /// The service's dashboard group (ADR-0066), seeded from the snapshot — defaults to
    /// the basename of the defining `.conf`. Empty until stamped by
    /// `seed_from_snapshot`; the collapsible tree view (a later slice) buckets on it.
    pub group: String,
    /// The service's icon (ADR none — the service `icon` key), rendered `<icon> <name>`
    /// in the service cell. Empty until stamped by `seed_from_snapshot` or a `Changed`;
    /// the layout falls back to 🔹 at the render point for an empty value.
    pub icon: String,
    /// The current state badge.
    pub badge: Badge,
    /// The most recent breadcrumb (the step last entered / last failure reason).
    // retained for ADR-0027 log capture (the `o` log view surfaces it)
    pub breadcrumb: String,
    /// Total fires observed (ok + fail).
    pub fires: u64,
    /// Fires that faulted.
    pub fail: u64,
    /// afkd's own swallowed trigger/service diagnostics ([`ServiceEvent::Errored`]):
    /// poll/claim/lifecycle/scratch faults that are **not** fires, counted separately so
    /// a swallowed trigger error reads as a visible non-idle signal without inflating the
    /// per-fire `fail` count.
    pub errors: u64,
    /// When the in-flight fire started (cleared on completion).
    pub in_flight_since: Option<Instant>,
    /// The reason of the most recent fault, if any — set from a faulted fire
    /// ([`ServiceEvent::FireFailed`]) or a swallowed trigger/service diagnostic
    /// ([`ServiceEvent::Errored`]), `None` until the first fault. The `i` info view
    /// surfaces it as the "last error" line (ADR-0030). Distinct from `breadcrumb`,
    /// which is overloaded (last step entered *or* last failure reason) and so cannot
    /// honestly stand in for a fault-only record.
    pub last_error: Option<String>,
    /// Cumulative wall time of **completed** fires this session (ADR-0030): the
    /// engine-measured `elapsed` carried on each completion event is added in
    /// [`complete_fire`](DashboardModel::complete_fire).
    /// This is the persistent fold; a still-in-flight fire's elapsed time is *not* stored
    /// here (it folds in only on completion). The `i` info view adds the live in-flight
    /// remainder (`now - in_flight_since`) at render time so its "total run time" line is
    /// honest for a busy service (see [`crate::infoview::info_view`]).
    pub busy_total: Duration,
    /// Cumulative wall time of **non-fire service-thread work** this session — trigger
    /// polls, `init`/`cleanup` bodies, and terminal lifecycle actions
    /// ([`ServiceEvent::Busy`]) — kept **separate** from `busy_total` so it feeds the
    /// activity sparkline without touching the info view's fire-only "total run time" row
    /// (ADR-0030). Disjoint in time from the fire (the trigger loop is serial), so summing
    /// it into the sparkline's `busy_elapsed` never double-counts. Seeded `ZERO`.
    pub activity_total: Duration,
    /// When an in-flight unit of **non-fire service-thread work** started — the
    /// non-fire twin of [`in_flight_since`](Self::in_flight_since). Set on
    /// [`ServiceEvent::BusyStarted`], cleared when the balancing
    /// [`ServiceEvent::Busy`] folds the span into `activity_total`. Its purpose is the
    /// sparkline only (never the badge): a long poll — a trello claim sits ~10s inside
    /// one poll span — would otherwise read flat until completion, when it lands as one
    /// saturated bar. While set, `busy_elapsed` adds the live remainder (`now − s`) so
    /// each sample tick animates the running span, exactly like the fire's
    /// `in_flight_since` term. `None` on a fresh card and whenever no non-fire work is
    /// in flight.
    pub busy_since: Option<Instant>,
    /// The monotonic `busy_elapsed` value captured at the last
    /// [`sample_activity`](DashboardModel::sample_activity) call — the per-card baseline
    /// the next tick's delta subtracts (ADR-0036). `busy_elapsed(now) = busy_total +
    /// activity_total + in_flight_since.map(|s| now − s) + busy_since.map(|s| now − s)`;
    /// because `complete_fire` folds a
    /// finished fire's
    /// full duration into `busy_total`, a fire that starts and finishes between two
    /// samples is still captured here at the next sample — no dropped sub-tick fire, no
    /// double-count across the in-flight boundary. Seeded `ZERO` (a fresh card has
    /// `busy_total == 0` and no in-flight fire, so `busy_elapsed == 0`); reads `busy_total`
    /// only, leaving its ADR-0030 info-view meaning untouched.
    pub busy_sampled: Duration,
    /// Recent per-interval busy samples (ms) for the card's sparkline.
    pub ring: FireRing,
    /// The service's bounded scrollback of recent log lines (ADR-0027): the `o` log
    /// view reads this. Fed one line per captured prefixed output / fault line,
    /// drop-oldest.
    pub log: LogRing,
    /// The service's bounded run tree (ADR-0068): folded from the `trace` frame stream
    /// the daemon fans over the wire (`DashboardModel::apply_trace`). Empty until the
    /// first trace event; refills forward on a reconnect (live-only attach). The
    /// renderer reads it.
    pub trace: TraceTree,
    /// Whether the service was removed from the config but is still running (ADR-0028):
    /// a small `orphan` tag beside the state cell. A **flag**, not a [`Badge`], so the
    /// orphan keeps its running badge; cleared when a returning id re-adopts it.
    pub orphan: bool,
    /// When the service last (re)started — the anchor for the info view's `Started` row
    /// (ADR-0034). Stamped at seed (to the model launch instant) and re-stamped on each
    /// `Starting` (re)start. `None` only on a never-seeded card; the info view falls back
    /// to the model launch instant defensively.
    pub started_at: Option<Instant>,
    /// When the card entered its **current** badge — the anchor for the info view's
    /// `State`-row "duration in state" (ADR-0034). Maintained in one place via
    /// [`enter`](CardModel::enter), which stamps it only on a real badge change (a no-op
    /// transition does not reset the duration). `None` only on a never-seeded card.
    pub state_entered_at: Option<Instant>,
    /// The last **completed** fire (ADR-0034) for the info view's `Last fire` row, or
    /// `None` before the first fire.
    pub last_fire: Option<LastFire>,
    /// Cumulative tokens consumed by this service's agent runs this session — summed
    /// from each [`ServiceEvent::AgentFinished`] that carried a token total (the
    /// envelope's `usage` block). One run with an unconfirmed total adds nothing;
    /// session-only (reset on restart). The info view shows it, and
    /// [`total_tokens`](DashboardModel::total_tokens) sums it across services for the
    /// header.
    pub tokens_total: u64,
    /// Cumulative agent turns for this service this session, summed the same way from
    /// each [`ServiceEvent::AgentFinished`]'s confirmed turn count.
    pub turns_total: u64,
    /// Cumulative agent run cost (USD) for this service this session, summed from each
    /// [`ServiceEvent::AgentFinished`]'s confirmed cost.
    pub cost_total: f64,
}

impl CardModel {
    /// Set the state `badge`, stamping [`state_entered_at`](Self::state_entered_at)
    /// **only when the badge actually changes** (ADR-0034). Every badge write in the
    /// fold routes through here, so the info view's "duration in state" is maintained in
    /// exactly one place — and a no-op transition (the same badge re-applied) can never
    /// spuriously reset it.
    fn enter(&mut self, badge: Badge, at: Instant) {
        if self.badge != badge {
            self.badge = badge;
            self.state_entered_at = Some(at);
        }
    }

    /// Seed a card from config (badges/counters start empty; the service is `Starting`
    /// — arming — until `service_armed` lifts it to `idle`). The reconcile-`Added` path
    /// overrides the badge to `Stopped` for a service that is not auto-started.
    pub fn seed(name: impl Into<String>, trigger_label: impl Into<String>, confined: bool) -> Self {
        // The info-view `trigger_detail` defaults to the bare list label (the kind, or
        // `interval 30s`); the app overwrites it with the expanded string (ADR-0034).
        let trigger_label = trigger_label.into();
        Self {
            name: name.into(),
            trigger_detail: trigger_label.clone(),
            trigger_label,
            confined,
            // Seeded empty; `seed_from_snapshot` stamps the real group post-seed
            // (like `trigger_detail`), keeping this constructor 3-arg.
            group: String::new(),
            // Seeded empty; the render fallback covers it (🔹) until stamped.
            icon: String::new(),
            badge: Badge::Starting,
            breadcrumb: String::new(),
            fires: 0,
            fail: 0,
            errors: 0,
            in_flight_since: None,
            last_error: None,
            busy_total: Duration::ZERO,
            activity_total: Duration::ZERO,
            busy_since: None,
            busy_sampled: Duration::ZERO,
            ring: FireRing::new(RING_CAPACITY_FLOOR),
            log: LogRing::default(),
            trace: TraceTree::default(),
            orphan: false,
            // The timing anchors are stamped to the launch/add instant by
            // `DashboardModel::seed` / the `Added` fold; a bare seed has none yet.
            started_at: None,
            state_entered_at: None,
            last_fire: None,
            tokens_total: 0,
            turns_total: 0,
            cost_total: 0.0,
        }
    }

    /// Whether this card has a fire a forced shutdown would interrupt — the shared predicate
    /// behind [`in_flight_count`](DashboardModel::in_flight_count) and
    /// [`in_flight_services`](DashboardModel::in_flight_services), so the two can never
    /// drift. A fire is live iff `in_flight_since.is_some()` (set with `Badge::Busy` at
    /// `FireStarted`, cleared by `FireOk`/`FireFailed`); a card being stopped **mid-fire**
    /// keeps that stamp while it wears `Badge::Stopping`, so it still counts. An
    /// idle/armed card stopped without ever firing has `in_flight_since == None` and is
    /// excluded, as are `Crashed`/`Idle`/`Stopped` cards.
    fn is_in_flight(&self) -> bool {
        self.in_flight_since.is_some() && matches!(self.badge, Badge::Busy | Badge::Stopping)
    }
}

/// A pure UI intent: a key translated by the shell into a model operation. The
/// shell maps a `crossterm` `KeyEvent` to one of these (no `crossterm` type leaks
/// into the pure model), then the model applies it via pure methods — so every
/// selection/filter transition is unit-testable without a terminal (ADR-0025 §key
/// handling, "one source of truth").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiIntent {
    /// Move the selection one visible row up (clamped at the top; no wrap).
    SelectUp,
    /// Move the selection one visible row down (clamped at the bottom; no wrap).
    SelectDown,
    /// Jump the selection to the first visible row (`g`).
    SelectFirst,
    /// Jump the selection to the last visible row (`G`).
    SelectLast,
    /// Begin filter typing: prime an empty filter so the footer shows the prompt and
    /// every service stays visible until a character is typed (`/`).
    FilterBegin,
    /// Append a character to the filter string (only while typing a filter).
    FilterPush(char),
    /// Delete the last filter character (only while typing a filter).
    FilterPop,
    /// Confirm the typed filter: keep filtering but return to list navigation
    /// (`Typing(s)` → `Active(s)`, or `Off` if the needle is empty).
    FilterConfirm,
    /// Clear the filter entirely back to `Off` (Esc — from either typing or active).
    FilterClear,
    /// Leave the log view (`o` in the log view, ADR-0027): a whole-service open (from the
    /// list) is no longer bound to `o` — since ADR-0068's amendment the list `o` opens the
    /// run tree, and the log is a drill-down from it — so this only fires *inside* the log
    /// view to pop back to wherever it was opened from (the tree, or the list). A no-op in
    /// the list view.
    LogToggle,
    /// Leave the log view back to its origin (`Esc` in the log view): to the run **tree** the
    /// log drilled down from, else the list (ADR-0068 amendment; the origin is tracked by
    /// [`UiState::log_from_tree`]). A no-op in the list view (the list's own `Esc` is the
    /// filter-clear intent).
    LogExit,
    /// Scroll the log view up one line (`i`/`↑`), toward older lines — disengages
    /// follow. A no-op outside the log view.
    LogScrollUp,
    /// Scroll the log view down one line (`j`/`↓`), toward newer lines. A no-op outside
    /// the log view.
    LogScrollDown,
    /// Scroll the log view up half a viewport (`Ctrl-U`), toward older lines —
    /// disengages follow. A no-op outside the log view.
    LogHalfPageUp,
    /// Scroll the log view down half a viewport (`Ctrl-D`), toward newer lines. A no-op
    /// outside the log view.
    LogHalfPageDown,
    /// Scroll the log view up a full viewport (`PageUp`), toward older lines —
    /// disengages follow. A no-op outside the log view.
    LogPageUp,
    /// Scroll the log view down a full viewport (`PageDown`), toward newer lines. A no-op
    /// outside the log view.
    LogPageDown,
    /// Jump to the top of the log (`g`) — disengages follow. A no-op outside the log
    /// view.
    LogTop,
    /// Jump to the bottom of the log (`G`) and engage follow. A no-op outside the log
    /// view.
    LogBottom,
    /// Toggle follow/tail (`f`): when engaged, new lines auto-scroll to the bottom. A
    /// no-op outside the log view.
    LogFollowToggle,
    /// Toggle the info/detail view for the **selected** service (`i`, ADR-0030): enter
    /// `Info{name}` from the list, or return to the list from the info view. A no-op in
    /// the list view when no service is selected (mirrors [`LogToggle`](UiIntent::LogToggle)).
    InfoToggle,
    /// Leave the info view back to the list (`Esc` in the info view); a no-op elsewhere
    /// (mirrors [`LogExit`](UiIntent::LogExit)).
    InfoExit,
    /// Toggle the `?` help overlay (open from any base view, or close it again). The
    /// overlay legend is keyed off the current base view.
    HelpToggle,
    /// Close the `?` help overlay (`Esc`); a no-op when it is not open.
    HelpClose,
    /// Toggle the collapse state of the **selected** group row in the tree view
    /// (`Enter`/`Space`, ADR-0066): a collapsed group hides its member rows but keeps its
    /// own. A no-op when the selected row is a service (`selected_card().is_some()`).
    ToggleCollapse,
    /// Collapse the selected row's group (`h`/`←`, ADR-0066): on a group row folds that
    /// group; on a service row folds its **parent** group and moves the selection onto
    /// that header (the selection follows, standard tree behaviour). Idempotent when the
    /// group is already collapsed.
    GroupCollapse,
    /// Expand the selected row's group (`l`/`→`, ADR-0066): the mirror of
    /// [`GroupCollapse`](UiIntent::GroupCollapse). On a service row it moves the selection
    /// onto the (already-expanded) parent header rather than acting as a silent no-op.
    GroupExpand,
    /// Open the run-tree view for the **selected** service (`o`, ADR-0068 amendment): enter
    /// `Tree{name}` from the list. The tree is the **default** run view — drilling into a
    /// service from the list lands here, and the flat log is a drill-down reached from a tree
    /// node ([`TreeOpenLogAtNode`](UiIntent::TreeOpenLogAtNode)). A no-op when no service is
    /// selected.
    TreeOpen,
    /// Leave the run-tree view back to the list (`Esc` in the tree view); a no-op
    /// elsewhere (ADR-0068).
    TreeExit,
    /// Move the run-tree cursor one visible row up (`k`/`↑`); a no-op outside the tree.
    TreeCursorUp,
    /// Move the run-tree cursor one visible row down (`j`/`↓`); a no-op outside the tree.
    TreeCursorDown,
    /// Toggle collapse on the run-tree cursor node (`Enter`/`Space`, ADR-0068): a node with
    /// children flips its collapse; a `Cmd`/`Tool` leaf flips its own body. A no-op outside
    /// the tree.
    TreeToggleCollapse,
    /// Collapse the run-tree cursor (`h`/`←`, ADR-0068): collapse an expanded parent, hide an
    /// expanded leaf body, else step the cursor to its parent. A no-op outside the tree.
    TreeCollapse,
    /// Expand the run-tree cursor (`l`/`→`, ADR-0068): expand a collapsed parent, show a
    /// `Cmd`/`Tool` leaf's body, else step the cursor to its first child. A no-op outside
    /// the tree.
    TreeExpand,
    /// Drill from the run tree into the flat log (`o`, ADR-0068): with a cursor, open the log
    /// anchored at that node's first output line (not the tail); with **no** cursor (an
    /// empty/thin tree) open the whole-service log following the tail, so an empty tree is
    /// never a dead-end. `o`/`Esc` in the log pops back to the tree. A no-op outside the tree.
    TreeOpenLogAtNode,
    /// Jump the run-tree cursor to the first visible row (`g`, ADR-0068): also disengages
    /// follow (a manual move). A no-op outside the tree.
    TreeFirst,
    /// Toggle run-tree follow mode (`f`, ADR-0068): engage tracking of the live frontier,
    /// or freeze where the view sits. A no-op outside the tree.
    TreeFollowToggle,
    /// Jump the run-tree cursor to the frontier and engage follow (`G`, ADR-0068). A no-op
    /// outside the tree.
    TreeFollowFrontier,
    /// Expand every run-tree node (`E`, ADR-0068): clear the collapse set. A no-op outside
    /// the tree.
    TreeExpandAll,
    /// Collapse every run-tree parent (`A`, ADR-0068): collapse every node with children.
    /// A no-op outside the tree.
    TreeCollapseAll,
}

/// One row of the collapsible tree view (ADR-0066): either a **group header** or a
/// **service** nested under one. This is the flattened sequence selection indexes over —
/// group rows are selectable (you can press a key on one), but [`selected_card`] returns
/// `None` on a group. The layer that renders it ([`crate::layout`]) projects each variant
/// onto a neutral row; the pure model owns the flattening so the "row *n* is row *n*"
/// invariant lives in exactly one place.
///
/// [`selected_card`]: DashboardModel::selected_card
#[derive(Debug, Clone, Copy)]
pub enum VisibleRow<'a> {
    /// A group header: its name, how many members it holds under the active filter, and
    /// whether it is collapsed. A group name is never empty — an empty-group service
    /// (`group none`) is a [`VisibleRow::Service`] top-level row, not a header.
    Group {
        /// The group name (always non-empty).
        name: &'a str,
        /// How many **visible** (filtered) member services the group holds.
        members: usize,
        /// Whether the group is collapsed (its members hidden).
        collapsed: bool,
    },
    /// A service row. Usually nested under a group; `last` marks the final visible member
    /// of its group, so the renderer draws a `└─` connector instead of `├─`. When
    /// `top_level` (a `group none` service, ADR-0066 amendment) it has no parent group and
    /// is drawn at column 0 like a header — no connector, no indent; `last` is then moot.
    Service {
        /// The card this row renders.
        card: &'a CardModel,
        /// Whether this is the last visible member of its group. Ignored when `top_level`.
        last: bool,
        /// Whether this service is in **no** bucket (`group none`): drawn at the top level
        /// as a peer of the group headers, with no connector and no indent.
        top_level: bool,
    },
}

/// A folded rollup of a group's **visible** members (ADR-0066/ADR-0064), the source of a
/// group header row's aggregate cells. **Pure** and **clock-free**: it returns the oldest
/// member `in_flight_since` as an `Instant`, never an elapsed duration, so the layout owns
/// the clock (the ADR-0025 boundary) exactly as the per-service `elapsed_cell` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRollup {
    /// Whether any member is [`Crashed`](Badge::Crashed) — the **only** state a group
    /// header surfaces (its `✕ Crashed` badge). There is deliberately no busy/idle/stopped
    /// aggregate (ADR-0064): health is the exception, not the resting state, so a crash is
    /// the one thing that must survive a collapse.
    pub any_crashed: bool,
    /// The summed fires across members — the group `Runs` cell.
    pub runs: u64,
    /// The summed failures across members — the group `Errors` cell (styled red when
    /// `> 0` via the shell's `fails_style`, the same per-cell path a service row takes).
    pub fails: u64,
    /// The **earliest** member [`in_flight_since`](CardModel::in_flight_since), i.e. the
    /// **longest-running** member — the group `Elapsed` cell answers "how long has this
    /// group been stuck". `None` when no member is in flight.
    pub oldest_in_flight_since: Option<Instant>,
}

/// The **pure** filter state, the single source of truth for filtering (ADR-0025).
/// The shell holds **no** parallel input-mode flag; it asks the model whether it is
/// [typing](Filter::is_typing) to decide if a keystroke is filter input or a list
/// command.
///
/// - `Off` — no filter; every service is visible.
/// - `Typing(s)` — `/` was pressed; keystrokes append to `s` and the footer shows
///   the prompt. An empty `Typing("")` still shows everything.
/// - `Active(s)` — Enter-confirmed: the list is still filtered by `s`, but the user
///   is navigating again (the contextual footer returns).
///
/// Both `Typing` and `Active` filter by their needle; only `Off` shows all.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Filter {
    /// No filter is set.
    #[default]
    Off,
    /// Capturing keystrokes after `/`; the footer shows the prompt.
    Typing(String),
    /// Enter-confirmed; still filtering but back in list navigation.
    Active(String),
}

impl Filter {
    /// The needle to filter by, if any (`None` when [`Off`](Filter::Off)). Both
    /// `Typing` and `Active` filter by their string.
    pub fn needle(&self) -> Option<&str> {
        match self {
            Filter::Off => None,
            Filter::Typing(s) | Filter::Active(s) => Some(s.as_str()),
        }
    }

    /// Whether the filter is mid-typing (the shell routes keystrokes to it).
    pub fn is_typing(&self) -> bool {
        matches!(self, Filter::Typing(_))
    }

    /// Begin typing an empty filter (`/`). A no-op if already typing.
    fn begin(&mut self) {
        if !self.is_typing() {
            *self = Filter::Typing(String::new());
        }
    }

    /// Append a character (only while typing).
    fn push(&mut self, c: char) {
        if let Filter::Typing(s) = self {
            s.push(c);
        }
    }

    /// Backspace the last character (only while typing).
    fn pop(&mut self) {
        if let Filter::Typing(s) = self {
            s.pop();
        }
    }

    /// Confirm the typed filter (Enter): `Typing(s)` → `Active(s)`, or `Off` if the
    /// needle is empty. A no-op when not typing.
    fn confirm(&mut self) {
        if let Filter::Typing(s) = self {
            *self = if s.is_empty() {
                Filter::Off
            } else {
                Filter::Active(std::mem::take(s))
            };
        }
    }

    /// Clear the filter back to `Off` (Esc), from either typing or active.
    fn clear(&mut self) {
        *self = Filter::Off;
    }
}

/// Which view the dashboard is showing (ADR-0027): the service **list** (the
/// default) or a single service's **log** with scrollback. `o` toggles between them;
/// the held `service` name is the log being shown. Pure state — the shell reads it to
/// pick which renderable to draw and which key table to translate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// The full-height service list (ADR-0025).
    #[default]
    List,
    /// A single service's live log with scrollback (ADR-0027).
    Log {
        /// The service whose log is shown.
        service: String,
    },
    /// A single service's static info/detail page (ADR-0030).
    Info {
        /// The service whose detail is shown.
        service: String,
    },
    /// A single service's collapsible **run tree** (ADR-0068): the folded
    /// [`TraceTree`](crate::tracetree::TraceTree) as a navigable, collapsible row list.
    Tree {
        /// The service whose run tree is shown.
        service: String,
    },
}

impl ViewMode {
    /// The service being logged, if in the log view.
    pub fn log_service(&self) -> Option<&str> {
        match self {
            ViewMode::Log { service } => Some(service.as_str()),
            ViewMode::List | ViewMode::Info { .. } | ViewMode::Tree { .. } => None,
        }
    }

    /// Whether the log view is active.
    pub fn is_log(&self) -> bool {
        matches!(self, ViewMode::Log { .. })
    }

    /// The service being detailed, if in the info view (ADR-0030).
    pub fn info_service(&self) -> Option<&str> {
        match self {
            ViewMode::Info { service } => Some(service.as_str()),
            ViewMode::List | ViewMode::Log { .. } | ViewMode::Tree { .. } => None,
        }
    }

    /// Whether the info view is active (ADR-0030).
    pub fn is_info(&self) -> bool {
        matches!(self, ViewMode::Info { .. })
    }

    /// The service whose run tree is shown, if in the tree view (ADR-0068).
    pub fn tree_service(&self) -> Option<&str> {
        match self {
            ViewMode::Tree { service } => Some(service.as_str()),
            ViewMode::List | ViewMode::Log { .. } | ViewMode::Info { .. } => None,
        }
    }

    /// Whether the run-tree view is active (ADR-0068).
    pub fn is_tree(&self) -> bool {
        matches!(self, ViewMode::Tree { .. })
    }
}

/// The **pure** scroll state of the log view (ADR-0027), a **sum type** that makes the
/// invalid state unrepresentable: the view is either [`Following`](LogScroll::Following)
/// the live bottom (no stored offset — there is nothing to remember while tailing) or
/// [`Frozen`](LogScroll::Frozen) at a specific top-line offset. The old `{top, follow}`
/// pair could encode a meaningless "following with a stale top"; this cannot. All
/// scroll math — clamping at top/bottom, the visible window, the scrollbar thumb — is
/// derived from this against a line count + viewport height (see [`crate::logview`]),
/// so it is unit-tested without a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogScroll {
    /// Auto-scrolling to the bottom as new lines arrive (`f`/`G`, the fresh-log
    /// default). A scroll-up disengages it into [`Frozen`](LogScroll::Frozen).
    Following,
    /// Frozen at a manual scroll position: `top` is the 0-based index of the top
    /// visible line, clamped to a valid range on every query against the current line
    /// count + viewport. A scroll-down that reaches the bottom re-engages following.
    Frozen {
        /// The stored top-line offset (clamped on read).
        top: usize,
    },
}

impl Default for LogScroll {
    /// A fresh log view starts **following** at the bottom — opening a log shows the
    /// latest output, tailing live (ADR-0027).
    fn default() -> Self {
        LogScroll::Following
    }
}

impl LogScroll {
    /// Whether the view is following (tailing) the live bottom.
    pub fn is_following(&self) -> bool {
        matches!(self, LogScroll::Following)
    }

    /// A view **frozen** at physical row `top` (ADR-0068): the anchor the run-tree's
    /// jump-to-log (`o`/`enter`) lands on so the reader sees a node's own output, not the
    /// tail. `Frozen` (not `Following`), so `top_line` renders at that row (clamped in range).
    pub fn freeze_at(top: usize) -> Self {
        LogScroll::Frozen { top }
    }

    /// The greatest valid top-line offset for `lines` total lines in a `viewport` of
    /// rows: `lines - viewport`, or `0` when everything fits. The bottom of the
    /// scrollable range.
    fn max_top(lines: usize, viewport: usize) -> usize {
        lines.saturating_sub(viewport.max(1))
    }

    /// The effective top-line offset to render at, given `lines` total and a
    /// `viewport` height. While **following**, this pins to the bottom (`max_top`) so
    /// new lines stay in view; while **frozen** it is the stored offset clamped into
    /// range.
    pub fn top_line(&self, lines: usize, viewport: usize) -> usize {
        let max = Self::max_top(lines, viewport);
        match self {
            LogScroll::Following => max,
            LogScroll::Frozen { top } => (*top).min(max),
        }
    }

    /// Scroll up by `n` lines (toward older output), clamped at the top. Disengages
    /// follow — the user took manual control of the viewport. One-line `k`/`↑` is
    /// `n == 1`; half/full-page paging passes a larger step (see
    /// [`apply_intent`](DashboardModel::apply_intent)).
    fn scroll_up_by(&mut self, n: usize, lines: usize, viewport: usize) {
        // Resolve the current effective top first (following pins to the bottom), so a
        // scroll-up from a followed view steps off the bottom rather than from row 0.
        let cur = self.top_line(lines, viewport);
        *self = LogScroll::Frozen {
            top: cur.saturating_sub(n),
        };
    }

    /// Scroll down by `n` lines (toward newer output), clamped at the bottom. Re-engages
    /// follow once it reaches the bottom (so paging to the end resumes tailing). One-line
    /// `j`/`↓` is `n == 1`.
    fn scroll_down_by(&mut self, n: usize, lines: usize, viewport: usize) {
        let max = Self::max_top(lines, viewport);
        let cur = self.top_line(lines, viewport);
        let next = cur.saturating_add(n).min(max);
        // Reaching the bottom re-engages tailing; otherwise stay frozen at `next`.
        *self = if next >= max {
            LogScroll::Following
        } else {
            LogScroll::Frozen { top: next }
        };
    }

    /// Follow the ring down by `n` front-evictions so a **frozen** view keeps naming the
    /// same content (ADR-0027). The stored `top` is an absolute 0-based index into the
    /// ring, and each drop-oldest push shifts every surviving line down by one; decrement
    /// the anchor in lockstep so it stays over the same line, saturating at 0 — once the
    /// anchored content has itself aged out, the view clamps to the oldest surviving line.
    /// A no-op while **following** (its top is derived from `max_top`, so eviction must
    /// not touch it).
    fn on_evict(&mut self, n: usize) {
        match self {
            LogScroll::Frozen { top } => *top = top.saturating_sub(n),
            LogScroll::Following => {}
        }
    }

    /// Jump to the top (`g`): the first line, follow disengaged.
    fn jump_top(&mut self) {
        *self = LogScroll::Frozen { top: 0 };
    }

    /// Jump to the bottom (`G`): pin to the last page and engage follow.
    fn jump_bottom(&mut self) {
        *self = LogScroll::Following;
    }

    /// Toggle follow (`f`): engaging it snaps the view to the bottom on the next
    /// render (via [`top_line`](LogScroll::top_line)); disengaging it freezes the
    /// current effective top so the view does not jump.
    fn toggle_follow(&mut self, lines: usize, viewport: usize) {
        *self = match self {
            // Freeze where we are looking before releasing the tail.
            LogScroll::Following => LogScroll::Frozen {
                top: self.top_line(lines, viewport),
            },
            LogScroll::Frozen { .. } => LogScroll::Following,
        };
    }
}

/// The **pure** scroll state of the run-tree view (ADR-0068), the tree twin of
/// [`LogScroll`] and the same **sum type** that makes the invalid state unrepresentable:
/// the view is either [`Following`](TreeScroll::Following) the live **frontier** (the
/// deepest active node, tracked as it opens — no stored offset to go stale) or
/// [`Frozen`](TreeScroll::Frozen) at a specific top row. The old `{top, follow}` pair
/// could encode a meaningless "following with a stale top"; this cannot. The frontier
/// resolution + clamp math live on the model (they read the flattened walk), so this
/// carries only the discriminant plus the frozen offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeScroll {
    /// Auto-scrolling to keep the live frontier in view as nodes open (`f`/`G`, the
    /// fresh-tree default). A manual cursor move disengages it into
    /// [`Frozen`](TreeScroll::Frozen).
    Following,
    /// Frozen at a manual scroll position: `top` is the 0-based index of the top visible
    /// row, clamped to a valid range on every query against the current row count +
    /// viewport (via [`window`](crate::treeview::window)). A re-engage (`f`/`G`) returns
    /// to [`Following`](TreeScroll::Following).
    Frozen {
        /// The stored top row offset (clamped on read).
        top: usize,
    },
}

impl Default for TreeScroll {
    /// A fresh run-tree view starts **following** the frontier (ADR-0068). A live run
    /// opens at its growing edge; a completed run has no running node, so the frontier
    /// degrades to the last row and the view opens anchored static at the bottom — never
    /// thrashing, since no new node ever arrives to move it.
    fn default() -> Self {
        TreeScroll::Following
    }
}

impl TreeScroll {
    /// Whether the view is following (tracking) the live frontier.
    pub fn is_following(&self) -> bool {
        matches!(self, TreeScroll::Following)
    }
}

/// The half-page scroll step (`Ctrl-U`/`Ctrl-D`) for a `viewport` of rows: half the
/// viewport, at least one line so a zero/one-row viewport still moves.
fn half_page(viewport: usize) -> usize {
    (viewport / 2).max(1)
}

/// The full-page scroll step (`PageUp`/`PageDown`) for a `viewport` of rows: a whole
/// viewport, at least one line.
fn full_page(viewport: usize) -> usize {
    viewport.max(1)
}

/// Whether a node kind is a body-capable **leaf** (`Cmd`/`Tool`, ADR-0068) — the kinds whose
/// own output the run-tree can reveal beneath them. A `Workflow`/`Agent`/other kind expands
/// to its children, never a body.
fn body_capable(kind: afkd_engine::trace::NodeKind) -> bool {
    use afkd_engine::trace::NodeKind;
    matches!(kind, NodeKind::Cmd | NodeKind::Tool)
}

/// The **pure** local UI state the model owns: the selected visible row and the
/// [`Filter`]. Selection is an index over the **currently visible (filtered)** rows —
/// the shell renumbers and clamps through these, never holding the state itself
/// (ADR-0025: selection/filter live in the pure core).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiState {
    /// The selected row, indexed over the **visible** (filtered) set. Clamped to the
    /// visible count on every query; defaults to the first row.
    selected: usize,
    /// The filter state (the single source of truth for filtering).
    filter: Filter,
    /// Which view is shown — the list (default) or a service's log (ADR-0027).
    view: ViewMode,
    /// The log view's scroll/follow state (ADR-0027), reset each time a log is opened.
    log_scroll: LogScroll,
    /// The most recent log-view viewport height (visible log rows), stamped by the
    /// shell each frame via [`DashboardModel::set_log_viewport`]. Scroll ops clamp
    /// against it; `0`/unknown is treated as one row so clamping never divides by
    /// zero. Held here so the pure scroll math (driven by `apply_intent`) has the
    /// viewport without the layout/shell owning scroll state.
    log_viewport: usize,
    /// The most recent log-view **content width** (display columns available to a
    /// wrapped line), stamped by the shell each frame via
    /// [`DashboardModel::set_log_content_width`] (ADR-0042). Physical-row eviction
    /// ([`DashboardModel::apply_log`]) reads it to count how many rows a dropped line
    /// occupied; `0` (before the first draw) is treated as one column by the wrap math.
    /// Held here beside [`log_viewport`](Self::log_viewport) so the pure core has the
    /// render geometry without owning a terminal.
    log_content_width: usize,
    /// Whether the `?` help overlay is open. A capturing overlay drawn on top of the
    /// current base view; defaults closed.
    help_open: bool,
    /// Whether the client has lost its connection to the daemon and is waiting to
    /// reconnect (ADR-0060). While set, the shell freezes the board (the driver pins the
    /// clock so no motion advances) and draws a centered "lost connection — reconnecting"
    /// overlay over every view. The driver sets it on disconnect via
    /// [`DashboardModel::mark_disconnected`]; a successful re-attach reseeds the model
    /// wholesale, so a fresh `UiState` is born `false` and the overlay clears with no
    /// explicit teardown. Defaults connected (`false`).
    disconnected: bool,
    /// The set of **expanded** group names in the collapsible tree view (ADR-0066).
    /// Per-session and client-side: never persisted, never on the wire. A group **absent**
    /// from the set is collapsed, so a fresh `UiState::default()` (an empty set) is fully
    /// collapsed — and because a re-attach reseeds the model wholesale, a reconnect boots
    /// fully collapsed too (a group the user expanded is re-collapsed on reseed; a reload
    /// fold never touches the set, so an expand survives it — within-session persistence).
    /// A top-level (`group none`) service has no group name and never enters the set — its
    /// collapse keys are inert. Mutated only through
    /// [`toggle_collapse`](UiState::toggle_collapse); queried through
    /// [`is_collapsed`](UiState::is_collapsed).
    expanded: BTreeSet<String>,
    /// The **explicit** collapse overrides in the run-tree view (ADR-0068 amendment),
    /// `id → collapsed?`. A node **absent** from the map reads its per-kind default — an
    /// `Agent` is collapsed (its tool subtree is opt-in detail), everything else expanded —
    /// and a default-collapsed agent whose subtree failed auto-expands so a `✗` is never
    /// hidden ([`treeview::is_row_collapsed`]). An entry is the user's own choice in either
    /// direction (`true` = collapsed-anyway, `false` = expanded-anyway), which wins over both
    /// the default and the failure auto-expand — so once you open an agent it stays open
    /// across streaming frames. Per-session and client-side; cleared each time the tree view
    /// is (re)entered ([`enter_tree_view`](DashboardModel::enter_tree_view)) so it lands at
    /// the defaults and never bleeds one service's node ids onto another's (ids are
    /// per-service).
    tree_overrides: BTreeMap<u64, bool>,
    /// The run-tree cursor (ADR-0068): the **node id** the selection sits on, so it stays
    /// on the same node when rows are inserted above it (never a row index). `None` when
    /// the tree is empty or no node is selected.
    tree_cursor: Option<u64>,
    /// The run-tree view's scroll/follow state (ADR-0068), the tree twin of
    /// [`log_scroll`](Self::log_scroll): [`Following`](TreeScroll::Following) tracks the
    /// live frontier as nodes open, [`Frozen`](TreeScroll::Frozen) holds a manual top row
    /// re-clamped by [`window`](crate::treeview::window) so the cursor stays on screen. A
    /// manual cursor move disengages follow (freezes); `f`/`G` re-engage. Reset to the
    /// following default on (re)enter.
    tree_scroll: TreeScroll,
    /// The most recent run-tree viewport height (visible rows), stamped by the shell each
    /// frame via [`set_tree_viewport`](DashboardModel::set_tree_viewport) so the cursor
    /// re-clamp math has the height without the shell owning scroll state (mirrors
    /// [`log_viewport`](Self::log_viewport)). `0`/unknown is treated as one row.
    tree_viewport: usize,
    /// The set of **body-expanded** leaf node ids in the run-tree view (ADR-0068): a `Cmd`/
    /// `Tool` leaf in this set shows its own output beneath it. A `Failed`/`Killed` leaf
    /// shows its body unconditionally (auto-expand) — so `shown = failed || in-set` —
    /// and is not tracked here. Per-session, client-side; cleared on every (re)enter of the
    /// tree view, like [`tree_overrides`](Self::tree_overrides).
    tree_body_expanded: BTreeSet<u64>,
    /// Whether the log view was opened as a drill-down **from the run tree** (ADR-0068
    /// amendment: the tree is the default run view, the log a drill-down from it). Set `true`
    /// by [`open_log_at_node`](DashboardModel::open_log_at_node) (tree `o`), `false` by every
    /// whole-service open ([`toggle_log_view`](DashboardModel::toggle_log_view)). Read by
    /// [`exit_log_view`](DashboardModel::exit_log_view) to route `o`/`Esc` back to the tree it
    /// came from (cursor intact) rather than the list. Per-session, client-side; reset
    /// implicitly on every log open.
    log_from_tree: bool,
}

impl UiState {
    /// The raw selected index (over the visible set), **before** clamping. Use
    /// [`clamped_selected`](UiState::clamped_selected) for a render-safe value.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// The filter state (the single source of truth for filtering).
    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    /// The current view mode (list or a service's log, ADR-0027).
    pub fn view(&self) -> &ViewMode {
        &self.view
    }

    /// The log view's scroll/follow state (ADR-0027).
    pub fn log_scroll(&self) -> &LogScroll {
        &self.log_scroll
    }

    /// The run-tree view's scroll/follow state (ADR-0068).
    pub fn tree_scroll(&self) -> &TreeScroll {
        &self.tree_scroll
    }

    /// Whether the log view was opened as a drill-down from the run tree (ADR-0068
    /// amendment): drives the log footer's back-route wording and `exit_log_view`'s target.
    pub fn log_from_tree(&self) -> bool {
        self.log_from_tree
    }

    /// The selected index clamped to a visible set of `visible` rows: the last row
    /// when the set shrank past the selection, `0` for an empty set. Internal to the
    /// select ops; external callers route through
    /// [`DashboardModel::selected_index`](DashboardModel::selected_index).
    fn clamped_selected(&self, visible: usize) -> usize {
        if visible == 0 {
            0
        } else {
            self.selected.min(visible - 1)
        }
    }

    /// Move the selection up one row (clamped at the top; no wrap).
    fn select_up(&mut self, visible: usize) {
        let cur = self.clamped_selected(visible);
        self.selected = cur.saturating_sub(1);
    }

    /// Move the selection down one row (clamped at the bottom; no wrap).
    fn select_down(&mut self, visible: usize) {
        if visible == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.clamped_selected(visible);
        self.selected = (cur + 1).min(visible - 1);
    }

    /// Jump to the first visible row (`g`).
    fn select_first(&mut self) {
        self.selected = 0;
    }

    /// Jump to the last visible row (`G`); the empty set stays at `0`.
    fn select_last(&mut self, visible: usize) {
        self.selected = visible.saturating_sub(1);
    }

    /// Set the selection to an already-resolved visible-row index (used by the group
    /// collapse/expand navigation, which resolves a group header's row before setting it
    /// here); the caller has already bounded `idx`, so this is a plain store (mirroring
    /// [`select_first`](Self::select_first)).
    fn select_to(&mut self, idx: usize) {
        self.selected = idx;
    }

    /// Whether `name` is currently collapsed in the tree view (ADR-0066). A group absent
    /// from the **expanded** set is collapsed (the default).
    fn is_collapsed(&self, name: &str) -> bool {
        !self.expanded.contains(name)
    }

    /// Toggle the collapse state of the group `name` (ADR-0066): a present (expanded)
    /// group is removed (collapse), an absent (collapsed) one is inserted (expand).
    fn toggle_collapse(&mut self, name: String) {
        if !self.expanded.remove(&name) {
            self.expanded.insert(name);
        }
    }

    /// Force the collapse state of the group `name` (ADR-0066): remove it from the
    /// **expanded** set when `collapsed`, insert it otherwise. The explicit setter the
    /// directional keys (`h`/`l`) need — [`toggle_collapse`](Self::toggle_collapse) can
    /// only flip, but `h` must always collapse and `l` must always expand regardless of
    /// the prior state.
    fn set_collapsed(&mut self, name: String, collapsed: bool) {
        if collapsed {
            self.expanded.remove(&name);
        } else {
            self.expanded.insert(name);
        }
    }
}

/// How long a timed [`Flash`] stays visible before it auto-expires (R1). A single
/// tunable constant, mirroring [`SAMPLE_CADENCE`](crate::shell)'s role in the shell: a
/// ~3–4 s band is long enough to read a one-line reload summary, short enough that it
/// gets out of the way. Pinned flashes ([`pin_flash`](DashboardModel::pin_flash)) ignore
/// it entirely.
pub(crate) const FLASH_TIMEOUT: Duration = Duration::from_secs(4);

/// A transient one-line message surfaced in the footer (a reload summary, a parse
/// failure, the no-supervisor startup refusal). Feature-agnostic: the flash names
/// nothing reload-specific, it is merely the channel those callers post to.
///
/// `posted_at == Some(t)` is a **timed** flash posted at `t` — it auto-expires once
/// [`FLASH_TIMEOUT`] has elapsed. `posted_at == None` is a **pinned** flash that never
/// expires (the startup refusal, which leaves the run stopped with nothing else to say).
#[derive(Debug, Clone)]
pub struct Flash {
    /// The line to show.
    pub message: String,
    /// When it was posted, or `None` for a pinned (never-expiring) flash.
    pub posted_at: Option<Instant>,
}

/// The whole dashboard: header state plus one card per service.
#[derive(Debug, Clone)]
pub struct DashboardModel {
    /// The version shown in the header prefix (`afkd <version> · `). Defaults to the
    /// local build ([`env!("CARGO_PKG_VERSION")`]); overwritten by `afkd top` via
    /// [`set_version`](Self::set_version) with the daemon's wire version, so the header
    /// names the daemon it watches rather than the client rendering it. Distinct from
    /// [`client_version`](Self::client_version), which stays the local build.
    pub version: String,
    /// The rendering binary's own compile-time version ([`env!("CARGO_PKG_VERSION")`]),
    /// seeded once and never overwritten — unlike [`version`](Self::version), which
    /// `afkd top` restamps with the daemon's wire version. The header surfaces this as a
    /// dim `top <version>` segment only when it differs from `version` (i.e. a skewed
    /// `afkd top` client), so the operator sees which build is rendering.
    pub client_version: String,
    /// The config path the run loaded (shown in the header).
    pub config_path: String,
    /// When the dashboard attached (for the header uptime; the layout subtracts it
    /// from a `now` passed in as data, so the model holds no clock).
    pub started: Instant,
    /// The anchor the header `up` measures from — `now − up_since`. For a local run this is
    /// the launch instant (defaulted to [`started`](Self::started) at seed, so the header
    /// renders identically). Under `afkd top` the app **back-dates** it to the watched
    /// daemon's boot: the wire carries the daemon's uptime as a *duration* and the client
    /// reconstructs `up_since = Instant::now() − uptime` on its *own* monotonic clock (via
    /// [`set_up_since`](Self::set_up_since)), so the header reads the daemon's uptime and
    /// survives a reconnect — never subtracting one machine's wall clock from another's.
    /// Kept separate from [`started`](Self::started) so the info-view time-of-day projection
    /// and the per-card anchor still measure from the true attach instant.
    pub up_since: Instant,
    /// Seconds since local midnight **at the launch instant** ([`started`](Self::started))
    /// — the wall-clock anchor the info view projects every time of day from (ADR-0034).
    /// The pure core never reads a clock: the app stamps this once at seed via
    /// [`set_started_tod`](Self::set_started_tod), and any later instant `t`'s time of
    /// day is pure arithmetic — `(started_tod + (t − started).as_secs()) mod 86_400` —
    /// over data already in the model. Defaults to `0` until the app sets the real anchor.
    pub started_tod: u32,
    /// One card per configured service, in config order.
    pub cards: Vec<CardModel>,
    /// The run's lifecycle state (running / quitting / stopped) — the single total
    /// source for the header indicator, replacing the old `running`+`quitting` bool
    /// pair. Set to [`Quitting`](RunState::Quitting) by
    /// [`begin_quitting`](DashboardModel::begin_quitting) (`q`, ADR-0026): once
    /// quitting, each service renders its real per-card drain progress
    /// ([`stopping`](Badge::Stopping) until the engine confirms its stop, then
    /// [`stopped`](Badge::Stopped)), the header shows `◓ quitting · draining N in-flight`,
    /// and the footer becomes the drain line. Pure UI state; the actual drain is
    /// the existing supervisor shutdown machine, not anything this flag drives.
    pub run_state: RunState,
    /// The current transient footer message, if any — a reload summary, a parse/refusal
    /// error, or the pinned startup refusal. `None` when there is nothing to surface.
    /// Posting overwrites; a timed flash auto-expires (see [`Flash`]), so the footer
    /// reverts to its contextual line on its own.
    pub flash: Option<Flash>,
    /// The pure local UI state (selection + filter). Survives event folds; the shell
    /// drives it via [`apply_intent`](DashboardModel::apply_intent).
    pub ui: UiState,
    /// The session high-water sparkline-ring capacity: the deepest Activity window seen
    /// this run. Initialised to [`RING_CAPACITY_FLOOR`], ratcheted up (never down) by
    /// [`set_ring_capacity`](Self::set_ring_capacity) as the terminal widens, and the depth
    /// a newly-`Added` card adopts so every card's ring stays a comparable time series.
    pub ring_capacity: usize,
}

impl DashboardModel {
    /// Seed the model from config: the config path, the attach instant, and a card
    /// per service.
    pub fn seed(
        config_path: impl Into<String>,
        started: Instant,
        mut cards: Vec<CardModel>,
    ) -> Self {
        // Stamp every card's timing anchors to the launch instant so a card living in a
        // model always has them (ADR-0034) — the info view never has to special-case a
        // missing anchor for a seeded card.
        for card in &mut cards {
            card.started_at = Some(started);
            card.state_entered_at = Some(started);
        }
        let mut model = Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            config_path: config_path.into(),
            started,
            up_since: started,
            started_tod: 0,
            cards,
            run_state: RunState::Running,
            flash: None,
            ui: UiState::default(),
            ring_capacity: RING_CAPACITY_FLOOR,
        };
        model.select_initial();
        model
    }

    /// Place the initial selection on the first visible row (row 0), which under the
    /// collapse-by-default (ADR-0066) is the leading **group header** — its members are
    /// hidden, so there is no member row to land on, and a group header is itself
    /// actionable (a group hotkey fans to its members, and `l` expands it). A model whose
    /// leading row is a top-level `group none` service boots on that service instead —
    /// still an actionable row. Called from [`seed`](Self::seed), which is also the
    /// reconnect reseed path, so a re-attach boots the same way. `g`/[`SelectFirst`]
    /// (UiIntent::SelectFirst) also targets row 0.
    ///
    /// `pub(crate)` so a test that stamps groups onto a bare seed (which happens *after*
    /// [`seed`](Self::seed) has already run this) can re-boot the selection.
    pub(crate) fn select_initial(&mut self) {
        self.ui.selected = 0;
    }

    /// Set the wall-clock anchor — [`started_tod`](Self::started_tod), seconds since
    /// local midnight at launch (ADR-0034). The app reads the real clock **once**,
    /// post-seed, and hands the value in as data, so the pure core stays clock-free.
    pub fn set_started_tod(&mut self, secs: u32) {
        self.started_tod = secs;
    }

    /// Back-date the header `up` anchor — [`up_since`](Self::up_since). Under `afkd top` the
    /// app reconstructs the watched daemon's boot instant on the client's own monotonic
    /// clock (`Instant::now() − uptime`) and stamps it here post-seed, so the header `up`
    /// reads the daemon's uptime rather than time-since-attach. Left untouched on a local run
    /// (it defaults to the launch instant at seed).
    pub fn set_up_since(&mut self, at: Instant) {
        self.up_since = at;
    }

    /// Override the header version — [`version`](Self::version). The app stamps the
    /// daemon's wire version in post-seed under `afkd top`, so the header names the
    /// daemon it watches rather than the client build rendering it.
    pub fn set_version(&mut self, version: impl Into<String>) {
        self.version = version.into();
    }

    /// Whether the dashboard has entered **quitting** mode (`q`, ADR-0026): the
    /// graceful drain is in flight. Derived from [`run_state`](Self::run_state); the
    /// shell/app read this rather than the enum directly.
    pub fn is_quitting(&self) -> bool {
        self.run_state == RunState::Quitting
    }

    /// Enter **quitting** mode (`q`, ADR-0026): the graceful drain has begun. Pure UI
    /// state — it moves [`run_state`](Self::run_state) to [`Quitting`](RunState::Quitting)
    /// so the layout renders each
    /// service's real per-card drain progress (`stopping`/`stopped`, driven by the engine's
    /// per-service `service_paused(true)` as each thread joins) and the footer becomes the
    /// drain line. It also
    /// returns to the **list** view (leaving any open log) so the user sees the
    /// drain-progress frame the ADR-0026 quitting target shows, and it **clears any
    /// in-progress filter typing** (P0-A): once quitting, the shell must not route keys
    /// into the filter. It also clears the `?` help overlay — the drain frame owns the
    /// screen. It drives **no** drain itself: the app
    /// raises the first interrupt onto the existing supervisor shutdown machine in
    /// parallel. Idempotent (a second `q` is a no-op).
    pub fn begin_quitting(&mut self) {
        self.run_state = RunState::Quitting;
        // Drop back to the list so the quitting frame (drain progress) is visible.
        self.ui.view = ViewMode::List;
        // Clear any active filter typing so `is_filter_typing()` is false while quitting.
        self.ui.filter = Filter::Off;
        // The drain frame owns the screen: drop the help overlay.
        self.ui.help_open = false;
    }

    /// Whether the `?` help overlay is open (the shell draws it on top of the current
    /// base view; the translator captures keys while it is up).
    pub fn is_help_open(&self) -> bool {
        self.ui.help_open
    }

    /// Toggle the `?` help overlay (`?`): open it from any base view, or close it again.
    pub fn toggle_help(&mut self) {
        self.ui.help_open = !self.ui.help_open;
    }

    /// Close the `?` help overlay (`Esc`); a no-op when it is not open.
    pub fn close_help(&mut self) {
        self.ui.help_open = false;
    }

    /// Whether the client has lost its connection to the daemon and is awaiting a
    /// reconnect (ADR-0060). The shell draws the disconnected overlay iff this is true;
    /// the driver additionally pins the render clock while it holds so the frozen board
    /// reads as frozen, not live.
    pub fn is_disconnected(&self) -> bool {
        self.ui.disconnected
    }

    /// Flag the dashboard as disconnected — the driver calls this on entering the
    /// reconnect wait. Raises the overlay; the flag is cleared by the wholesale reseed on
    /// re-attach (a fresh [`UiState`] is born `false`), so there is no explicit clear.
    pub fn mark_disconnected(&mut self) {
        self.ui.disconnected = true;
    }

    /// The names of every still-in-flight service, in config order — the work a forced
    /// shutdown would interrupt. Counts a card whose
    /// fire is live *and* whose badge is `Busy` **or** `Stopping`: a service stopped
    /// mid-fire is still draining an agent a forced shutdown would interrupt. Mirrors
    /// [`in_flight_count`](Self::in_flight_count) at the name level via the shared
    /// [`is_in_flight`](CardModel::is_in_flight) predicate, so the two never drift.
    pub fn in_flight_services(&self) -> impl Iterator<Item = &str> {
        self.cards
            .iter()
            .filter(|c| c.is_in_flight())
            .map(|c| c.name.as_str())
    }

    /// How many services are still **in-flight** — the drain count the quitting header
    /// reports (`draining N in-flight`). A card counts when its fire is live
    /// (`in_flight_since.is_some()`) and it is either [`Busy`](Badge::Busy) or being
    /// stopped mid-fire ([`Stopping`](Badge::Stopping)) — the latter still counts because
    /// a forced shutdown would interrupt its running agent. As each fire completes the existing
    /// `FireOk`/`FireFailed` fold clears `in_flight_since`, so the count falls without any
    /// new engine event. Idle/stopped/starting services (and an idle service merely
    /// *stopping* with no live fire) have no in-flight fire and are excluded.
    pub fn in_flight_count(&self) -> usize {
        self.cards.iter().filter(|c| c.is_in_flight()).count()
    }

    /// The session's total tokens consumed across **all** services (every card, not
    /// just the visible/filtered set) — the header's usage counter. Summed from the
    /// per-card folds, so it carries the same envelope-confirmed-only semantics.
    pub fn total_tokens(&self) -> u64 {
        self.cards.iter().map(|c| c.tokens_total).sum()
    }

    /// The session's total agent cost (USD) across all services — the header's cost
    /// counter, summed from the per-card folds.
    pub fn total_cost(&self) -> f64 {
        self.cards.iter().map(|c| c.cost_total).sum()
    }

    /// The cards currently **visible** under the active filter (case-insensitive
    /// substring match on the service **or its group name**, ADR-0064), in config order,
    /// as a borrowing iterator (no `Vec` allocation). A group-name match pulls in every
    /// member; a service-name match keeps that card (its group header re-appears in
    /// [`visible_rows`](Self::visible_rows)'s bucketing). The `OR` yields each card at
    /// most once, so a group whose name *and* member match still lists the member once.
    /// With no filter, every card is visible. This is the set selection indexes over and
    /// the layout renumbers `1..N` (ADR-0025 filter).
    pub fn visible_cards(&self) -> impl Iterator<Item = &CardModel> {
        let needle = self.ui.filter().needle().map(str::to_lowercase);
        self.cards.iter().filter(move |c| match &needle {
            None => true,
            Some(needle) => {
                c.name.to_lowercase().contains(needle.as_str())
                    || c.group.to_lowercase().contains(needle.as_str())
            }
        })
    }

    /// The flattened tree rows (ADR-0066) currently visible: one [`VisibleRow::Group`]
    /// header per group, followed — unless the group is collapsed — by one
    /// [`VisibleRow::Service`] per member, in config order. Groups appear in **first-member
    /// config order** (no sorting); members keep config order within a group. An
    /// **empty-group** card (`group none`, ADR-0066 amendment) is instead a **top-level
    /// peer row** — a bare [`VisibleRow::Service`] with `top_level: true` and no header
    /// above it, taking its place in the same first-appearance sequence (so a `group none`
    /// service written between two project files sits between their headers). The `/`
    /// filter applies via [`visible_cards`], matching **service and group names**
    /// (ADR-0064): a group with no matching member and a non-matching name does not appear.
    /// A **non-empty** needle also transiently force-expands every surviving group (its
    /// rows read `collapsed: false`) so a match inside a folded group is shown — this
    /// overrides the collapse set for display only, never mutating it, so clearing the
    /// filter restores the user's true collapse state. An empty needle (`/` just pressed)
    /// does not force-expand: the collapse state stands.
    ///
    /// This is the sequence selection indexes over ([`selected_index`], [`selected_card`],
    /// the `apply_intent` clamping) and the layout renders `#`-numbered `1..N` over its
    /// service rows. Recomputed per call, matching [`visible_cards`]'s recompute pattern (N
    /// is small; the `Vec` is negligible).
    ///
    /// [`selected_index`]: Self::selected_index
    /// [`selected_card`]: Self::selected_card
    pub fn visible_rows(&self) -> Vec<VisibleRow<'_>> {
        // A non-empty needle force-expands every surviving group for display, so a match
        // inside a folded group is shown; the persistent collapse set is left untouched.
        let filtering = self.ui.filter().needle().is_some_and(|n| !n.is_empty());
        self.build_rows(self.visible_cards(), filtering)
    }

    /// The width-measurement basis for the `Service` column: the tree as if **every group
    /// were expanded and no filter were set**. A pure function of the config — every card
    /// and every group header, in config order, none dropped by a collapse or filter — so
    /// column geometry (and the sparkline ring it sizes) moves only on a reload or a
    /// terminal resize, never on a per-session view preference (collapse/filter). This is
    /// what `service_col_width` measures; contrast [`visible_rows`](Self::visible_rows),
    /// which is the *view* (collapsed and filtered). Both share [`build_rows`](Self::build_rows)
    /// so the two can never drift on how a card buckets into a group or top-level row.
    /// Recomputed per call, matching [`visible_rows`]'s recompute posture (N is small).
    pub fn measure_rows(&self) -> Vec<VisibleRow<'_>> {
        self.build_rows(self.cards.iter(), true)
    }

    /// Bucket `cards` (config order) into the interleaved group/top-level row sequence
    /// shared by [`visible_rows`](Self::visible_rows) (the view) and
    /// [`measure_rows`](Self::measure_rows) (the width basis). A top-level (`group none`)
    /// service takes its own first-appearance slot among the group headers; a named group is
    /// find-or-created (skipping `Top` entries); an empty-group card pushes its own `Top`
    /// entry. When `all_expanded` is set (measurement, or a filtered view force-expanding
    /// survivors) the collapse set is ignored and every group emits its members; otherwise a
    /// collapsed group emits only its header.
    fn build_rows<'a>(
        &'a self,
        cards: impl Iterator<Item = &'a CardModel>,
        all_expanded: bool,
    ) -> Vec<VisibleRow<'a>> {
        enum Entry<'a> {
            Group(&'a str, Vec<&'a CardModel>),
            Top(&'a CardModel),
        }
        let mut entries: Vec<Entry<'_>> = Vec::new();
        for card in cards {
            if card.group.is_empty() {
                entries.push(Entry::Top(card));
                continue;
            }
            let existing = entries.iter_mut().find_map(|e| match e {
                Entry::Group(k, members) if *k == card.group.as_str() => Some(members),
                _ => None,
            });
            match existing {
                Some(members) => members.push(card),
                None => entries.push(Entry::Group(card.group.as_str(), vec![card])),
            }
        }

        let mut rows = Vec::new();
        for entry in entries {
            match entry {
                Entry::Top(card) => rows.push(VisibleRow::Service {
                    card,
                    last: true,
                    top_level: true,
                }),
                Entry::Group(name, members) => {
                    let collapsed = !all_expanded && self.ui.is_collapsed(name);
                    rows.push(VisibleRow::Group {
                        name,
                        members: members.len(),
                        collapsed,
                    });
                    if !collapsed {
                        let last = members.len() - 1;
                        for (i, card) in members.into_iter().enumerate() {
                            rows.push(VisibleRow::Service {
                                card,
                                last: i == last,
                                top_level: false,
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    /// Fold the **visible** members of the group named `name` into a [`GroupRollup`]
    /// (ADR-0066/ADR-0064). A group name is never empty — a `group none` service is a
    /// top-level row, not a member of any group, so it contributes to no rollup.
    /// Re-derived from the model
    /// by name rather than carried on [`VisibleRow::Group`] (which stays `Copy`, holding
    /// only the member count), matching `visible_rows`'s recompute-per-call posture — N is
    /// small. See [`GroupRollup`] for the aggregation rules (notably the
    /// earliest-in-flight `Elapsed`).
    pub fn group_rollup(&self, name: &str) -> GroupRollup {
        let members: Vec<&CardModel> = self
            .visible_cards()
            .filter(|c| c.group.as_str() == name)
            .collect();
        let mut any_crashed = false;
        let mut runs = 0u64;
        let mut fails = 0u64;
        let mut oldest_in_flight_since: Option<Instant> = None;
        for card in &members {
            any_crashed |= card.badge == Badge::Crashed;
            runs += card.fires;
            fails += card.fail;
            if let Some(since) = card.in_flight_since {
                oldest_in_flight_since = Some(match oldest_in_flight_since {
                    Some(cur) => cur.min(since),
                    None => since,
                });
            }
        }
        GroupRollup {
            any_crashed,
            runs,
            fails,
            oldest_in_flight_since,
        }
    }

    /// How many **rows** are visible in the tree — group headers plus each expanded
    /// group's members (ADR-0066). This is the selection domain: `apply_intent` clamps
    /// against it and [`selected_index`](Self::selected_index) bounds against it, so a
    /// group row is selectable just like a service row.
    pub fn visible_count(&self) -> usize {
        self.visible_rows().len()
    }

    /// The selected row index over the **visible** set, clamped to the visible count
    /// (the last row when the set shrank past the selection, `0` for an empty set).
    /// The single selection accessor external callers (layout/footer) route through;
    /// clamping during select ops stays internal to [`apply_intent`].
    pub fn selected_index(&self) -> usize {
        self.ui.selected.min(self.visible_count().saturating_sub(1))
    }

    /// Whether the user is mid-typing a filter (the shell routes keystrokes to it
    /// rather than treating them as list commands). The single source of truth lives
    /// in the model's [`Filter`]; the shell holds no parallel flag.
    pub fn is_filter_typing(&self) -> bool {
        self.ui.filter().is_typing()
    }

    /// The selected card, if the selected row is a **service** (ADR-0066). Returns `None`
    /// when the selection sits on a group header — which is the sharp edge the tree view
    /// depends on: it keeps every operator key ([`crate::top`]) and the `l`/`i` views a
    /// clean no-op on a group, rather than silently acting on a neighbouring card. Indexes
    /// the flattened [`visible_rows`](Self::visible_rows), so a collapsed group above the
    /// selection can never shift it onto the wrong card.
    pub fn selected_card(&self) -> Option<&CardModel> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Service { card, .. }) => Some(card),
            _ => None,
        }
    }

    /// The cards an operator key acts on given the current selection (ADR-0064) — the seam
    /// that turns "the selected row" into "the cards a group op targets". A selected
    /// **service** row is its one card (including a top-level `group none` row — its own
    /// target); a selected **group** header is every member of that group, re-derived by name
    /// exactly as [`group_rollup`](Self::group_rollup) does (so it holds for a **collapsed**
    /// group — collapse hides rows, never [`visible_cards`](Self::visible_cards)); an empty
    /// model is `vec![]`.
    /// Single-service selection stays 1-element, so the per-service dispatch is the
    /// 1-member case of the same call — the client then fans out one wire command per card.
    pub fn selected_targets(&self) -> Vec<&CardModel> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Service { card, .. }) => vec![card],
            Some(VisibleRow::Group { name, .. }) => self
                .visible_cards()
                .filter(|c| c.group.as_str() == name)
                .collect(),
            None => vec![],
        }
    }

    /// Stamp the log view's viewport height (visible log rows), called by the shell
    /// each frame so the pure scroll math (in [`apply_intent`](Self::apply_intent))
    /// clamps against the real height (ADR-0027). The model holds no terminal; this is
    /// the data hand-off, exactly as `now` is passed to the layout.
    pub fn set_log_viewport(&mut self, height: usize) {
        self.ui.log_viewport = height;
    }

    /// Stamp the log view's content width (display columns a wrapped line may use),
    /// called by the shell each frame beside [`set_log_viewport`](Self::set_log_viewport)
    /// so the physical-row eviction math in [`apply_log`](Self::apply_log) knows the
    /// render width (ADR-0042). The model holds no terminal; this is the data hand-off,
    /// exactly as the viewport height is.
    pub fn set_log_content_width(&mut self, width: usize) {
        self.ui.log_content_width = width;
    }

    /// The last log-view content width the shell stamped (`0` before the first draw).
    /// The wrap/eviction math reads this; exposed for the shell's frame geometry tests.
    pub fn log_content_width(&self) -> usize {
        self.ui.log_content_width
    }

    /// Stamp the wanted sparkline-ring capacity, derived shell-side from the Activity
    /// column width and handed in as a plain `usize` each frame (ADR-0036) — the data
    /// hand-off, exactly like [`set_log_viewport`]; the model holds no terminal. It is a
    /// **resize-wider grow**: a `capacity` no larger than the current high-water is ignored
    /// (the ring never shrinks, so a narrower terminal keeps the deeper history), otherwise
    /// the high-water ratchets up and **every** card's ring grows to it — uniformly, so all
    /// rings stay a comparable time series. Growing preserves every retained sample (see
    /// [`FireRing::grow_to`](crate::history::FireRing::grow_to)).
    pub fn set_ring_capacity(&mut self, capacity: usize) {
        if capacity <= self.ring_capacity {
            return;
        }
        self.ring_capacity = capacity;
        for card in &mut self.cards {
            card.ring.grow_to(capacity);
        }
    }

    /// Whether the dashboard is currently showing a service's log view (ADR-0027). The
    /// shell reads this to choose the log renderable + key table.
    pub fn is_log_view(&self) -> bool {
        self.ui.view.is_log()
    }

    /// The card whose log is currently shown, if in the log view (ADR-0027).
    pub fn log_card(&self) -> Option<&CardModel> {
        let service = self.ui.view.log_service()?;
        self.cards.iter().find(|c| c.name == service)
    }

    /// Whether the dashboard is currently showing a service's info/detail view
    /// (ADR-0030). The shell reads this to choose the info renderable + key table.
    pub fn is_info_view(&self) -> bool {
        self.ui.view.is_info()
    }

    /// The card whose detail is currently shown, if in the info view (ADR-0030).
    pub fn info_card(&self) -> Option<&CardModel> {
        let service = self.ui.view.info_service()?;
        self.cards.iter().find(|c| c.name == service)
    }

    /// Whether the dashboard is currently showing a service's run-tree view (ADR-0068).
    /// The shell reads this to choose the tree renderable + key table.
    pub fn is_tree_view(&self) -> bool {
        self.ui.view.is_tree()
    }

    /// The card whose run tree is currently shown, if in the tree view (ADR-0068).
    pub fn tree_card(&self) -> Option<&CardModel> {
        let service = self.ui.view.tree_service()?;
        self.cards.iter().find(|c| c.name == service)
    }

    /// The run tree flattened to its **node** rows (ADR-0068): one row per visible node,
    /// honouring the per-kind collapse default + user overrides + cursor. The cursor
    /// navigation (move/collapse/expand, re-settle) walks these — body rows are never
    /// selectable (decision 5). Empty outside the tree view / for an unknown service.
    pub fn tree_node_rows(&self) -> Vec<TreeRow> {
        self.tree_card().map_or_else(Vec::new, |card| {
            treeview::flatten(&card.trace, &self.ui.tree_overrides, self.ui.tree_cursor)
        })
    }

    /// Empty outside the tree view / for an unknown service.
    pub fn tree_rows(&self) -> Vec<treeview::TreeVisibleRow> {
        self.tree_card().map_or_else(Vec::new, |card| {
            treeview::with_bodies(
                self.tree_node_rows(),
                &card.log,
                &self.ui.tree_body_expanded,
            )
        })
    }

    /// The run-tree view's top visible row (ADR-0068), read by
    /// [`treeview::tree_view`](crate::treeview::tree_view) as the clamp-on-read anchor. A
    /// **frozen** view returns its stored top verbatim (the renderer re-windows it against
    /// the cursor); a **following** view *resolves* the anchor live — [`reveal`] on the
    /// current frontier row — so the growing edge stays in view with no keypress.
    ///
    /// [`reveal`]: crate::treeview::reveal
    pub fn tree_scroll_top(&self) -> usize {
        match &self.ui.tree_scroll {
            TreeScroll::Frozen { top } => *top,
            TreeScroll::Following => {
                let rows = self.tree_rows();
                let vp = self.ui.tree_viewport.max(1);
                self.tree_frontier(&rows)
                    .map_or(0, |(row, _)| treeview::reveal(rows.len(), row, vp))
            }
        }
    }

    /// The run-tree **frontier** (ADR-0068): the `(row_index, node_id)` of the last
    /// visible **`Running`** node row in the interleaved walk — the growing edge follow
    /// mode tracks. Reading the row's *display* status means a still-running subtree hidden
    /// under a collapsed agent keeps that agent's header as the frontier, so collapse never
    /// loses the anchor. When nothing is running (a completed run) it falls back to the
    /// **last** visible node row, so a fresh following tree opens anchored static at the
    /// bottom. `None` only for an empty tree. Read by the [`tree_scroll_top`](Self::tree_scroll_top)
    /// resolver and the `f`/`G` follow keys.
    fn tree_frontier(&self, rows: &[treeview::TreeVisibleRow]) -> Option<(usize, u64)> {
        let mut last_node = None;
        let mut last_running = None;
        for (i, row) in rows.iter().enumerate() {
            if let treeview::TreeVisibleRow::Node(node) = row {
                last_node = Some((i, node.id));
                if node.status == crate::tracetree::NodeStatus::Running {
                    last_running = Some((i, node.id));
                }
            }
        }
        last_running.or(last_node)
    }

    /// Stamp the run-tree view's viewport height (visible rows), called by the shell each
    /// frame so the cursor re-clamp math has the real height (ADR-0068) — the tree twin of
    /// [`set_log_viewport`](Self::set_log_viewport).
    pub fn set_tree_viewport(&mut self, height: usize) {
        self.ui.tree_viewport = height;
    }

    /// How many **physical rows** the log view's service currently renders to (its
    /// expanded [`LogRing`](crate::logring::LogRing): day markers + wrapped lines at the
    /// stamped width), or `0` outside the log view / for an unknown service. The count
    /// the scroll math clamps against (ADR-0042 physical-row accounting).
    fn log_line_count(&self) -> usize {
        // Physical rows, not logical entries (ADR-0042): the scroll math in
        // `apply_intent` must clamp against the same width-coupled physical total the
        // renderer (`log_view`) windows over, so a wrapped line / day marker counts as
        // its full span. Uses the last render width the shell stamped.
        let width = self.ui.log_content_width;
        self.log_card()
            .map_or(0, |c| crate::logview::physical_rows(&c.log, width))
    }

    /// Apply a pure [`UiIntent`] (a key translated by the shell) to the UI state,
    /// clamped against the **current** visible count. No `crossterm` types reach
    /// here, so the transitions are unit-tested without a terminal.
    pub fn apply_intent(&mut self, intent: UiIntent) {
        let visible = self.visible_count();
        // Log-view scroll math clamps against the live line count + the stamped
        // viewport; resolved once here so the borrow of `self.ui` below is clean.
        let lines = self.log_line_count();
        let viewport = self.ui.log_viewport;
        match intent {
            UiIntent::SelectUp => self.ui.select_up(visible),
            UiIntent::SelectDown => self.ui.select_down(visible),
            UiIntent::SelectFirst => self.ui.select_first(),
            UiIntent::SelectLast => self.ui.select_last(visible),
            UiIntent::FilterBegin => self.ui.filter.begin(),
            UiIntent::FilterPush(c) => self.ui.filter.push(c),
            UiIntent::FilterPop => self.ui.filter.pop(),
            UiIntent::FilterConfirm => self.ui.filter.confirm(),
            UiIntent::FilterClear => self.ui.filter.clear(),
            UiIntent::LogToggle => self.toggle_log_view(),
            UiIntent::LogExit => self.exit_log_view(),
            UiIntent::LogScrollUp => {
                if self.ui.view.is_log() {
                    self.ui.log_scroll.scroll_up_by(1, lines, viewport);
                }
            }
            UiIntent::LogScrollDown => {
                if self.ui.view.is_log() {
                    self.ui.log_scroll.scroll_down_by(1, lines, viewport);
                }
            }
            UiIntent::LogHalfPageUp => {
                if self.ui.view.is_log() {
                    self.ui
                        .log_scroll
                        .scroll_up_by(half_page(viewport), lines, viewport);
                }
            }
            UiIntent::LogHalfPageDown => {
                if self.ui.view.is_log() {
                    self.ui
                        .log_scroll
                        .scroll_down_by(half_page(viewport), lines, viewport);
                }
            }
            UiIntent::LogPageUp => {
                if self.ui.view.is_log() {
                    self.ui
                        .log_scroll
                        .scroll_up_by(full_page(viewport), lines, viewport);
                }
            }
            UiIntent::LogPageDown => {
                if self.ui.view.is_log() {
                    self.ui
                        .log_scroll
                        .scroll_down_by(full_page(viewport), lines, viewport);
                }
            }
            UiIntent::LogTop => {
                if self.ui.view.is_log() {
                    self.ui.log_scroll.jump_top();
                }
            }
            UiIntent::LogBottom => {
                if self.ui.view.is_log() {
                    self.ui.log_scroll.jump_bottom();
                }
            }
            UiIntent::LogFollowToggle => {
                if self.ui.view.is_log() {
                    self.ui.log_scroll.toggle_follow(lines, viewport);
                }
            }
            UiIntent::InfoToggle => self.toggle_info_view(),
            UiIntent::InfoExit => self.exit_info_view(),
            UiIntent::HelpToggle => self.toggle_help(),
            UiIntent::HelpClose => self.close_help(),
            UiIntent::ToggleCollapse => self.toggle_selected_collapse(),
            UiIntent::GroupCollapse => self.collapse_selected_group(),
            UiIntent::GroupExpand => self.expand_selected_group(),
            UiIntent::TreeOpen => self.enter_tree_view(),
            UiIntent::TreeExit => self.exit_tree_view(),
            UiIntent::TreeCursorUp => {
                if self.ui.view.is_tree() {
                    self.move_tree_cursor(|cur, _| cur.saturating_sub(1));
                }
            }
            UiIntent::TreeCursorDown => {
                if self.ui.view.is_tree() {
                    self.move_tree_cursor(|cur, n| (cur + 1).min(n - 1));
                }
            }
            UiIntent::TreeFirst => {
                if self.ui.view.is_tree() {
                    self.move_tree_cursor(|_, _| 0);
                }
            }
            UiIntent::TreeFollowToggle => {
                if self.ui.view.is_tree() {
                    self.tree_toggle_follow();
                }
            }
            UiIntent::TreeFollowFrontier => {
                if self.ui.view.is_tree() {
                    self.tree_engage_follow();
                }
            }
            UiIntent::TreeToggleCollapse => {
                if self.ui.view.is_tree() {
                    self.tree_toggle_collapse();
                }
            }
            UiIntent::TreeCollapse => {
                if self.ui.view.is_tree() {
                    self.tree_collapse();
                }
            }
            UiIntent::TreeExpand => {
                if self.ui.view.is_tree() {
                    self.tree_expand();
                }
            }
            UiIntent::TreeOpenLogAtNode => {
                if self.ui.view.is_tree() {
                    self.open_log_at_node();
                }
            }
            UiIntent::TreeExpandAll => {
                if self.ui.view.is_tree() {
                    self.tree_expand_all();
                }
            }
            UiIntent::TreeCollapseAll => {
                if self.ui.view.is_tree() {
                    self.tree_collapse_all();
                }
            }
        }
    }

    /// Toggle the log view for the **selected** service (`o`, ADR-0027): from the list,
    /// enter `Log{selected}` with a fresh (following) scroll; from a log, return to the
    /// list. A no-op in the list view when nothing is selected.
    fn toggle_log_view(&mut self) {
        if self.ui.view.is_log() {
            self.exit_log_view();
        } else if let Some(name) = self.selected_card().map(|c| c.name.clone()) {
            self.ui.view = ViewMode::Log { service: name };
            self.ui.log_scroll = LogScroll::default();
            self.ui.log_from_tree = false;
        }
    }

    /// Leave the log view (`o`/`Esc`), routing back to where the log was opened from
    /// (ADR-0068 amendment): to the run **tree** it drilled down from when
    /// [`log_from_tree`](UiState::log_from_tree) is set (the tree cursor/overrides are
    /// preserved — [`open_log_at_node`](Self::open_log_at_node) never clears them), else back
    /// to the **list**. A no-op when already outside the log view.
    fn exit_log_view(&mut self) {
        if self.ui.log_from_tree {
            if let Some(service) = self.ui.view.log_service().map(str::to_owned) {
                self.ui.view = ViewMode::Tree { service };
                return;
            }
        }
        self.ui.view = ViewMode::List;
    }

    /// Toggle the info view for the **selected** service (`i`, ADR-0030): from the list,
    /// enter `Info{selected}`; from the info view, return to the list. A no-op in the
    /// list view when nothing is selected. The info view is a static detail page, so
    /// there is no scroll state to reset (unlike [`toggle_log_view`](Self::toggle_log_view)).
    fn toggle_info_view(&mut self) {
        if self.ui.view.is_info() {
            self.exit_info_view();
        } else if let Some(name) = self.selected_card().map(|c| c.name.clone()) {
            self.ui.view = ViewMode::Info { service: name };
        }
    }

    /// Return to the list view (`i`/`Esc` in the info view); a no-op when already in the
    /// list (ADR-0030).
    fn exit_info_view(&mut self) {
        self.ui.view = ViewMode::List;
    }

    /// Toggle the collapse state of the selected **group** row (`Enter`/`Space`, ADR-0066);
    /// a no-op when the selected row is a service. The group name is cloned to a `String`
    /// to end the immutable borrow of `visible_rows()` before mutating `self.ui`.
    fn toggle_selected_collapse(&mut self) {
        let name = match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Group { name, .. }) => name.to_string(),
            _ => return,
        };
        self.ui.toggle_collapse(name);
    }

    /// Resolve the collapse/expand target for the directional keys (`h`/`l`/`←`/`→`,
    /// ADR-0066): on a **group** row the row itself; on a **service** row its **parent**
    /// group (found by matching [`CardModel::group`] against the visible group rows), so a
    /// directional key on a leaf acts on the group it lives under and the selection follows
    /// to that header. Returns the group name (owned, to end the `visible_rows()` borrow
    /// before `self.ui` is mutated — the same shape as
    /// [`toggle_selected_collapse`](Self::toggle_selected_collapse)) and its flattened row
    /// index. `None` only on an empty set.
    fn selected_group_target(&self) -> Option<(String, usize)> {
        let rows = self.visible_rows();
        let sel = self.selected_index();
        let group = match rows.get(sel)? {
            VisibleRow::Group { name, .. } => return Some(((*name).to_string(), sel)),
            VisibleRow::Service { card, .. } => card.group.as_str(),
        };
        rows.iter().enumerate().find_map(|(idx, row)| match row {
            VisibleRow::Group { name, .. } if *name == group => Some(((*name).to_string(), idx)),
            _ => None,
        })
    }

    /// Collapse the selected row's group (`h`/`←`, ADR-0066) and move the selection onto
    /// that group's header. See [`selected_group_target`](Self::selected_group_target) for
    /// the leaf→parent resolution; idempotent when the group is already collapsed.
    fn collapse_selected_group(&mut self) {
        if let Some((name, row)) = self.selected_group_target() {
            self.ui.select_to(row);
            self.ui.set_collapsed(name, true);
        }
    }

    /// Expand the selected row's group (`l`/`→`, ADR-0066) and move the selection onto that
    /// group's header — the mirror of [`collapse_selected_group`](Self::collapse_selected_group).
    /// On an already-expanded parent this only moves the selection (never a silent no-op on
    /// a leaf).
    fn expand_selected_group(&mut self) {
        if let Some((name, row)) = self.selected_group_target() {
            self.ui.select_to(row);
            self.ui.set_collapsed(name, false);
        }
    }

    /// Open the run-tree view for the **selected** service (`e`, ADR-0068): enter
    /// `Tree{selected}`, reset the collapse overrides + scroll, and land the cursor on the
    /// first root. A no-op when nothing is selected (mirrors [`toggle_log_view`](Self::toggle_log_view)).
    /// The overrides are cleared on every (re)enter so the tree opens at its per-kind defaults
    /// (agents collapsed, the skeleton expanded) and one service's node ids never bleed onto
    /// another's tree (ids are per-service).
    fn enter_tree_view(&mut self) {
        if let Some(name) = self.selected_card().map(|c| c.name.clone()) {
            self.ui.view = ViewMode::Tree { service: name };
            self.ui.tree_overrides.clear();
            self.ui.tree_body_expanded.clear();
            self.ui.tree_scroll = TreeScroll::Following;
            self.ui.tree_cursor = self
                .tree_card()
                .and_then(|card| card.trace.roots().first().copied());
        }
    }

    /// Return to the list view (`Esc` in the tree view, ADR-0068); a no-op when already in
    /// the list.
    fn exit_tree_view(&mut self) {
        self.ui.view = ViewMode::List;
    }

    /// Move the run-tree cursor to a new visible row (ADR-0068): `pick(cur, total)` chooses
    /// the destination index (clamped in range), the cursor is stored as that row's **node
    /// id** (so a later insert-above keeps it), and the scroll re-clamps so it stays on
    /// screen. A no-op on an empty tree.
    fn move_tree_cursor(&mut self, pick: impl Fn(usize, usize) -> usize) {
        let rows = self.tree_node_rows();
        if rows.is_empty() {
            self.ui.tree_cursor = None;
            return;
        }
        let cur = rows
            .iter()
            .position(|r| Some(r.id) == self.ui.tree_cursor)
            .unwrap_or(0);
        let idx = pick(cur, rows.len()).min(rows.len() - 1);
        self.ui.tree_cursor = Some(rows[idx].id);
        // Re-clamp against the FULL visible walk (nodes + interleaved bodies), so the
        // cursor's screen row is counted in the same space the renderer draws.
        self.reclamp_tree_to_cursor();
    }

    /// Re-clamp the run-tree scroll so the cursor node's row — located in the **full**
    /// visible walk (nodes + body rows) — stays inside the viewport (ADR-0068). The cursor
    /// is a node id; its row is the `Node` row carrying it. A gone cursor pins to the top.
    fn reclamp_tree_to_cursor(&mut self) {
        let full = self.tree_rows();
        let cursor_row = full
            .iter()
            .position(|r| {
                matches!(r, treeview::TreeVisibleRow::Node(n) if Some(n.id) == self.ui.tree_cursor)
            })
            .unwrap_or(0);
        self.reclamp_tree_scroll(full.len(), cursor_row);
    }

    /// Toggle collapse on the run-tree cursor node (`Enter`/`Space`, ADR-0068): a node with
    /// children flips its collapse; a childless `Cmd`/`Tool` **leaf** flips its own body
    /// (ADR-0068 — decision 7), so `Enter` on a leaf reveals/hides its output. Re-settles
    /// the cursor + scroll (the row count changed either way).
    fn tree_toggle_collapse(&mut self) {
        let Some(id) = self.ui.tree_cursor else {
            return;
        };
        let Some((has_children, is_leaf, effective)) = self.tree_card().and_then(|card| {
            let node = card.trace.get(id)?;
            let effective = treeview::is_row_collapsed(&card.trace, node, &self.ui.tree_overrides);
            Some((
                !node.children.is_empty(),
                body_capable(node.kind),
                effective,
            ))
        }) else {
            return;
        };
        // `reveal` iff the flip *opened* rows (so the anchor pulls the node toward the top so
        // its new subtree shows below it); a collapse keeps the plain cursor clamp.
        let reveal = if has_children {
            // Flip the *effective* state, so `Enter` always visually toggles — including
            // collapsing an auto-expanded failing agent or one open by default. The pre-flip
            // `effective` (collapsed) means this flip expands.
            self.ui.tree_overrides.insert(id, !effective);
            effective
        } else if is_leaf {
            if self.ui.tree_body_expanded.remove(&id) {
                false
            } else {
                self.ui.tree_body_expanded.insert(id);
                true
            }
        } else {
            return;
        };
        if reveal {
            self.resettle_tree_reveal();
        } else {
            self.resettle_tree_cursor();
        }
    }

    /// Collapse the run-tree cursor (`h`/`←`, ADR-0068): collapse an expanded parent, hide an
    /// expanded leaf body, else step the cursor onto its parent (selection-follows-collapse,
    /// the shape of [`collapse_selected_group`](Self::collapse_selected_group)). Re-settles
    /// after.
    fn tree_collapse(&mut self) {
        let Some(id) = self.ui.tree_cursor else {
            return;
        };
        let Some((has_children, is_leaf, parent, effective)) = self.tree_card().and_then(|card| {
            let node = card.trace.get(id)?;
            let effective = treeview::is_row_collapsed(&card.trace, node, &self.ui.tree_overrides);
            Some((
                !node.children.is_empty(),
                body_capable(node.kind),
                node.parent,
                effective,
            ))
        }) else {
            return;
        };
        if has_children && !effective {
            self.ui.tree_overrides.insert(id, true);
        } else if is_leaf && self.ui.tree_body_expanded.remove(&id) {
            // `h` on a body-expanded leaf hides its body (before stepping to the parent).
        } else if let Some(parent) = parent {
            self.ui.tree_cursor = Some(parent);
        }
        self.resettle_tree_cursor();
    }

    /// Expand the run-tree cursor (`l`/`→`, ADR-0068): expand a collapsed parent, show a
    /// `Cmd`/`Tool` leaf's body, else step the cursor onto its first child — the mirror of
    /// [`tree_collapse`](Self::tree_collapse). Re-settles after.
    fn tree_expand(&mut self) {
        let Some(id) = self.ui.tree_cursor else {
            return;
        };
        let Some((first_child, is_collapsed, is_leaf)) = self.tree_card().and_then(|card| {
            let node = card.trace.get(id)?;
            let is_collapsed =
                treeview::is_row_collapsed(&card.trace, node, &self.ui.tree_overrides);
            Some((
                node.children.first().copied(),
                is_collapsed,
                body_capable(node.kind),
            ))
        }) else {
            return;
        };
        // Expanding a collapsed parent or opening a leaf body *reveals* rows → anchor toward
        // the top; stepping the cursor onto an already-visible child is a plain clamp.
        let reveal = if is_collapsed {
            self.ui.tree_overrides.insert(id, false);
            true
        } else if let Some(child) = first_child {
            self.ui.tree_cursor = Some(child);
            false
        } else if is_leaf {
            // `l` on a childless `Cmd`/`Tool` leaf reveals its body.
            self.ui.tree_body_expanded.insert(id);
            true
        } else {
            false
        };
        if reveal {
            self.resettle_tree_reveal();
        } else {
            self.resettle_tree_cursor();
        }
    }

    /// Open the log view from the run tree (`o`, ADR-0068): the tree's drill-down into the
    /// flat log, marked [`log_from_tree`](UiState::log_from_tree) so `o`/`Esc` pop back to the
    /// tree. With a cursor, switch to `Log{service}` frozen at the physical row of that node's
    /// first output line, so the reader lands on the leaf's output — not at the tail (a node
    /// with no output in the ring anchors at the top). With **no** cursor (an empty/thin tree),
    /// open the **whole-service** log following the tail — the empty-tree escape to the flat
    /// log. A no-op with no tree.
    fn open_log_at_node(&mut self) {
        let Some(card) = self.tree_card() else {
            return;
        };
        let service = card.name.clone();
        match self.ui.tree_cursor {
            Some(id) => {
                let top =
                    crate::logview::first_row_of_node(&card.log, self.ui.log_content_width, id)
                        .unwrap_or(0);
                self.ui.view = ViewMode::Log { service };
                self.ui.log_scroll = LogScroll::freeze_at(top);
            }
            None => {
                self.ui.view = ViewMode::Log { service };
                self.ui.log_scroll = LogScroll::default();
            }
        }
        self.ui.log_from_tree = true;
    }

    /// Expand every run-tree node (`E`, ADR-0068): record an **expanded** override on every
    /// parent, then re-settle. `E` must override the per-kind default (a default-collapsed
    /// agent opens too), so it writes explicit `false` overrides rather than clearing the
    /// map — a clear would leave agents at their collapsed default.
    fn tree_expand_all(&mut self) {
        for id in self.tree_parent_ids() {
            self.ui.tree_overrides.insert(id, false);
        }
        self.resettle_tree_cursor();
    }

    /// Collapse every run-tree parent (`A`, ADR-0068): record a **collapsed** override on every
    /// node with children, then re-settle the cursor onto the nearest visible row (a deep
    /// cursor is now hidden under a collapsed ancestor).
    fn tree_collapse_all(&mut self) {
        for id in self.tree_parent_ids() {
            self.ui.tree_overrides.insert(id, true);
        }
        self.resettle_tree_cursor();
    }

    /// Every run-tree node id with children (walked from the roots) — the parents `E`/`A`
    /// write an override onto (a leaf has nothing to collapse).
    fn tree_parent_ids(&self) -> Vec<u64> {
        let Some(card) = self.tree_card() else {
            return Vec::new();
        };
        let mut stack: Vec<u64> = card.trace.roots().to_vec();
        let mut parents = Vec::new();
        while let Some(id) = stack.pop() {
            if let Some(node) = card.trace.get(id) {
                if !node.children.is_empty() {
                    parents.push(id);
                    stack.extend(node.children.iter().copied());
                }
            }
        }
        parents
    }

    /// Re-settle the run-tree cursor + scroll after a mutation that hid or left rows in place
    /// (a collapse, a cursor step): keep the cursor on screen via the clamp — no reveal. See
    /// [`resettle_tree`](Self::resettle_tree).
    fn resettle_tree_cursor(&mut self) {
        self.resettle_tree(false);
    }

    /// Re-settle after a mutation that **revealed** rows (expanding a parent, opening a leaf
    /// body): like [`resettle_tree_cursor`](Self::resettle_tree_cursor), but anchors the
    /// cursor node toward the viewport top so the subtree it just opened shows below it,
    /// rather than leaving it bottom-flush with its children off-screen (ADR-0068).
    fn resettle_tree_reveal(&mut self) {
        self.resettle_tree(true);
    }

    /// Re-settle the run-tree cursor + scroll after a collapse/expand mutation (ADR-0068): if
    /// the cursor node is no longer visible (hidden under a newly-collapsed ancestor, or the
    /// tree emptied) it falls back to the first visible row, then the scroll re-anchors. When
    /// `reveal`, the just-expanded node is pulled toward the top so its revealed children show
    /// below it; otherwise the cursor is merely kept on screen (clamp) — so a collapse never
    /// jumps and the cursor is never left dangling on a hidden node.
    fn resettle_tree(&mut self, reveal: bool) {
        let rows = self.tree_node_rows();
        if rows.is_empty() {
            self.ui.tree_cursor = None;
            self.ui.tree_scroll = TreeScroll::Frozen { top: 0 };
            return;
        }
        // The cursor's node, or the first visible node when it fell out of view.
        let idx = rows
            .iter()
            .position(|r| Some(r.id) == self.ui.tree_cursor)
            .unwrap_or(0);
        self.ui.tree_cursor = Some(rows[idx].id);
        // Re-anchor against the full node-plus-body walk, so the cursor stays on screen even
        // when a leaf's expanded body pushed rows below it.
        if reveal {
            self.reveal_tree_to_cursor();
        } else {
            self.reclamp_tree_to_cursor();
        }
    }

    /// Anchor the run-tree scroll so the cursor node's row — located in the **full** visible
    /// walk (nodes + body rows) — is pulled toward the viewport top, revealing the subtree it
    /// just expanded (ADR-0068), via the pure [`reveal`](crate::treeview::reveal). The reveal
    /// twin of [`reclamp_tree_to_cursor`](Self::reclamp_tree_to_cursor).
    fn reveal_tree_to_cursor(&mut self) {
        let full = self.tree_rows();
        let cursor_row = full
            .iter()
            .position(|r| {
                matches!(r, treeview::TreeVisibleRow::Node(n) if Some(n.id) == self.ui.tree_cursor)
            })
            .unwrap_or(0);
        // A reveal is a manual mutation (expand/collapse), so it freezes follow — the
        // reader took control of the viewport.
        self.ui.tree_scroll = TreeScroll::Frozen {
            top: treeview::reveal(full.len(), cursor_row, self.ui.tree_viewport.max(1)),
        };
    }

    /// Re-clamp the run-tree scroll top so `cursor_row` stays inside the viewport
    /// (ADR-0068), via the pure [`window`](crate::treeview::window) — the tree twin of the
    /// log view's clamp-on-move. Reached only from a manual cursor move, so it also
    /// **disengages follow**: the result is stored [`Frozen`](TreeScroll::Frozen) (a run
    /// read by hand must not yank itself away).
    fn reclamp_tree_scroll(&mut self, total: usize, cursor_row: usize) {
        // Read the *resolved* prev-top (the getter turns a live `Following` anchor into a
        // concrete row) so disengaging follow freezes exactly where the view sits, no jump.
        let prev_top = self.tree_scroll_top();
        let top = treeview::window(total, cursor_row, self.ui.tree_viewport.max(1), prev_top);
        self.ui.tree_scroll = TreeScroll::Frozen { top };
    }

    /// Engage follow on the run-tree frontier (`G`, ADR-0068): pin the cursor to the
    /// frontier node (if any) and switch to [`Following`](TreeScroll::Following), so the
    /// view jumps to and tracks the growing edge. On a completed run the frontier *is* the
    /// last node, so `G` still lands there (it subsumes the old jump-to-last). A no-op
    /// cursor on an empty tree. The tree twin of the log view's `G` (jump-to-bottom).
    fn tree_engage_follow(&mut self) {
        let rows = self.tree_rows();
        if let Some((_, id)) = self.tree_frontier(&rows) {
            self.ui.tree_cursor = Some(id);
        }
        self.ui.tree_scroll = TreeScroll::Following;
    }

    /// Toggle run-tree follow (`f`, ADR-0068): disengaging pins the cursor to the frontier
    /// and **freezes where we look** (the resolved reveal top, so the view does not jump);
    /// re-engaging is [`tree_engage_follow`](Self::tree_engage_follow). The tree twin of the
    /// log view's `f`.
    fn tree_toggle_follow(&mut self) {
        if self.ui.tree_scroll.is_following() {
            let rows = self.tree_rows();
            let vp = self.ui.tree_viewport.max(1);
            match self.tree_frontier(&rows) {
                Some((row, id)) => {
                    self.ui.tree_cursor = Some(id);
                    self.ui.tree_scroll = TreeScroll::Frozen {
                        top: treeview::reveal(rows.len(), row, vp),
                    };
                }
                None => self.ui.tree_scroll = TreeScroll::Frozen { top: 0 },
            }
        } else {
            self.tree_engage_follow();
        }
    }

    /// Find a card by service name (mutable).
    fn card_mut(&mut self, service: &str) -> Option<&mut CardModel> {
        self.cards.iter_mut().find(|c| c.name == service)
    }

    /// Fold one captured [`LogLine`] into its service's scrollback ring (ADR-0027).
    /// Unknown service names (a card we were not seeded with) are ignored. A **following**
    /// log view auto-scrolls to the new bottom on the next render (the scroll state is
    /// derived from the live line count), so no scroll bookkeeping is needed for it. A
    /// **frozen** view of *this* service, however, must have its anchor followed down by
    /// one per front-eviction so its content stays fixed under the ring's drop-oldest push
    /// (via [`LogScroll::on_evict`]).
    pub fn apply_log(&mut self, line: LogLine) {
        // Resolve whether the pushed ring is the currently-viewed one before taking the
        // mutable card borrow — `log_service` is `None` outside the log view, so a
        // background service (or the list/info views) never moves the anchor.
        let viewed = self.ui.view.log_service() == Some(line.service.as_str());
        // The last render width the shell stamped (`0` before the first draw, which the
        // wrap math treats as one column). Eviction is physical-row space (ADR-0042), so
        // it must know how many rows the dropped front line occupied at this width.
        let width = self.ui.log_content_width;
        let incoming = LogEntry {
            stamp: line.stamp,
            text: line.line,
            // Carry the emitting node (ADR-0068) onto the ring entry, so the run-tree view
            // can filter a leaf's own body lines out of the shared ring.
            node: line.node,
        };
        // How many **physical rows** this push evicts, if the ring is already at
        // capacity (a drop-oldest ring evicts exactly then). Evicting the front line
        // `L0` removes its `wrap_rows` physical rows, and — when the surviving front
        // `L1` (or, for a capacity-1 ring, the incoming line) begins a new civil day —
        // collapses the between-marker before it into the persistent leading marker, so
        // the count is `wrap_rows(L0) + (date(next) != date(L0))`. The leading marker
        // itself cancels (it is re-synthesized at the new head). With unwrapped same-day
        // lines this is `1`, matching the pre-ADR behaviour.
        let evicted_rows = if let Some(card) = self.cards.iter().find(|c| c.name == line.service) {
            let ring = &card.log;
            if ring.len() == ring.capacity() {
                let mut it = ring.iter();
                let l0 = it.next();
                let next_date = it
                    .next()
                    .map_or_else(|| civil_date(&incoming.stamp), |e| civil_date(&e.stamp));
                Some(l0.map_or(1, |e0| {
                    wrap_rows_of(e0, width) + (next_date != civil_date(&e0.stamp)) as usize
                }))
            } else {
                None
            }
        } else {
            None
        };
        // Scope the `&mut card` borrow to the push so it ends before we touch `self.ui`.
        if let Some(card) = self.card_mut(&line.service) {
            card.log.push(incoming);
        }
        if viewed {
            if let Some(n) = evicted_rows {
                self.ui.log_scroll.on_evict(n);
            }
        }
    }

    /// Fold one [`TraceEvent`](afkd_engine::trace::TraceEvent) into its service's run
    /// tree (ADR-0068) — the structural sibling of [`apply_log`](Self::apply_log).
    /// Unknown service names (a card we were not seeded with) are ignored, exactly as the
    /// log fold ignores them.
    pub fn apply_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent) {
        if let Some(card) = self.card_mut(service) {
            card.trace.apply(event);
        }
    }

    /// Fold one observed event into the model, stamped with its arrival instant
    /// `at`. Unknown service names (a card we were not seeded with) are ignored.
    pub fn apply(&mut self, event: ServiceEvent, at: Instant) {
        match event {
            ServiceEvent::Armed { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The engine confirms the service is armed: settle it `Idle`. Lift
                    // from `Starting` (the launch/restart transitional) — and recover a
                    // `Stopped`/`Crashed` card a re-arm landed on — but never downgrade a
                    // `Busy` card (a fire already in flight settles via its own ok/fail).
                    if card.badge != Badge::Busy {
                        card.enter(Badge::Idle, at);
                    }
                }
            }
            ServiceEvent::Paused { service, paused } => {
                if let Some(card) = self.card_mut(&service) {
                    // The engine confirms the off-loaded control stop completed: settle
                    // the (optimistically `Stopping`) card to the terminal `Stopped`.
                    // `paused == false` is the resume mirror → back to `Idle`.
                    let badge = if paused { Badge::Stopped } else { Badge::Idle };
                    card.enter(badge, at);
                }
            }
            ServiceEvent::FireStarted { service } => {
                if let Some(card) = self.card_mut(&service) {
                    card.enter(Badge::Busy, at);
                    card.in_flight_since = Some(at);
                    card.breadcrumb.clear();
                }
            }
            ServiceEvent::StepEntered {
                service,
                breadcrumb,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    card.breadcrumb = breadcrumb;
                }
            }
            ServiceEvent::FireOk { service, elapsed } => {
                if let Some(card) = self.card_mut(&service) {
                    card.fires += 1;
                    Self::complete_fire(card, at, FireOutcome::Ok, elapsed);
                    // Settle a completed fire back to `Idle` — but only from `Busy`. If a
                    // control `Stop` already moved the card to `Stopping` mid-fire, leave
                    // it draining; its `Paused`(true) confirmation will land it `Stopped`.
                    if card.badge == Badge::Busy {
                        card.enter(Badge::Idle, at);
                    }
                }
            }
            ServiceEvent::FireFailed {
                service,
                reason,
                elapsed,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // A **transient** fire fault (ADR-0030): it does NOT change service
                    // state — the service stays armed and returns to `Idle`. The fault is
                    // surfaced only as the bumped Errors count + the "last error" line.
                    card.fires += 1;
                    card.fail += 1;
                    Self::complete_fire(card, at, FireOutcome::Failed, elapsed);
                    if card.badge == Badge::Busy {
                        card.enter(Badge::Idle, at);
                    }
                    card.breadcrumb.clone_from(&reason);
                    // Record the fault reason for the info view's "last error" line (ADR-0030).
                    card.last_error = Some(reason);
                }
            }
            ServiceEvent::AgentFinished {
                service,
                turns,
                tokens,
                cost,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // Per-agent-run usage (orthogonal to the fire boundary): accumulate
                    // only the values the provider envelope confirmed, so an unconfirmed
                    // field adds nothing rather than a fabricated 0. A fire that runs
                    // several agents folds in one event each. Session-only.
                    if let Some(t) = tokens {
                        card.tokens_total += t;
                    }
                    if let Some(t) = turns {
                        card.turns_total += u64::from(t);
                    }
                    if let Some(c) = cost {
                        card.cost_total += c;
                    }
                }
            }
            ServiceEvent::Errored { service, reason } => {
                if let Some(card) = self.card_mut(&service) {
                    // A swallowed trigger/service diagnostic — NOT a fire, and NOT a
                    // crash: `fires`/`fail` and the service **state** are untouched. It is
                    // a transient fault surfaced only via the Errors count + breadcrumb +
                    // "last error" line, so a non-fire trigger error never masquerades as
                    // a state change.
                    card.errors += 1;
                    card.breadcrumb.clone_from(&reason);
                    // Record the fault reason for the info view's "last error" line (ADR-0030).
                    card.last_error = Some(reason);
                }
            }
            ServiceEvent::BusyStarted { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // A unit of non-fire service-thread work (a long poll) began: mark it
                    // in flight so each `sample_activity` tick animates its remainder,
                    // instead of the span landing as one saturated bar at completion. The
                    // non-fire twin of `FireStarted`'s `in_flight_since` — but sparkline
                    // only, so the badge is untouched (a claim in flight still reads Idle).
                    card.busy_since = Some(at);
                }
            }
            ServiceEvent::Busy { service, elapsed } => {
                if let Some(card) = self.card_mut(&service) {
                    // A unit of non-fire service-thread work (poll / init·cleanup /
                    // terminal lifecycle) finished: fold its engine-measured span into the
                    // sparkline-only accumulator, disjoint from the fire's `busy_total`,
                    // and clear the in-flight marker its `BusyStarted` set (a no-op when
                    // the span had none — the unpaired lifecycle-body path). A pure fold —
                    // the arrival `at` is ignored, exactly like the fire's duration lands
                    // via `complete_fire`.
                    card.activity_total += elapsed;
                    card.busy_since = None;
                }
            }
            ServiceEvent::Crashed { service, reason } => {
                if let Some(card) = self.card_mut(&service) {
                    // An **involuntary** exit (an `init` fault): the service is no longer
                    // running. Unlike a transient fault this DOES change state — to the
                    // terminal `Crashed` alarm, which `s` (can_start) recovers. Also bump
                    // the Errors count + record the reason so the crash is legible in the
                    // Errors column and the info view's "last error" line.
                    card.errors += 1;
                    card.enter(Badge::Crashed, at);
                    card.in_flight_since = None;
                    card.breadcrumb.clone_from(&reason);
                    card.last_error = Some(reason);
                }
            }
            ServiceEvent::Draining { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The engine confirmed a graceful drain put this running service into
                    // Stopping (ADR-0026): show `stopping` until `Paused(true)` settles it
                    // `stopped`. Same badge/settle path as the optimistic `Stopping`; only
                    // the taxonomy (engine-transcribed, not app-optimistic) differs.
                    card.enter(Badge::Stopping, at);
                }
            }
            ServiceEvent::QuitRequested { .. } => {
                // The `afkd_quit` step raised daemon-wide quit intent (ADR-0049 §4):
                // fold the dashboard into `Quitting`. The app raises the drain interrupt
                // on the same path `q` uses, so the drain plays out identically.
                // Idempotent via `begin_quitting`'s own idempotence.
                self.begin_quitting();
            }
            // --- optimistic transitional group (ADR-0026): app-synthesized, folded
            // here so the in-flight start/stop transition stays in the one reducer. ---
            ServiceEvent::Starting { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The dashboard sent a `Start` (gated to a stopped/crashed card):
                    // reflect it arming until `Armed` settles it `idle`. A `Start` is a
                    // (re)start, so it re-anchors the info view's `Started` row (ADR-0034).
                    card.enter(Badge::Starting, at);
                    card.started_at = Some(at);
                }
            }
            ServiceEvent::Stopping { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The dashboard sent a `Stop` (gated to an idle/busy card): reflect it
                    // draining until `Paused(true)` settles it `stopped`.
                    card.enter(Badge::Stopping, at);
                }
            }
            // --- reconcile group (ADR-0028): app-synthesized, folded here so every
            // model transition stays in the one reducer. ---
            ServiceEvent::Added {
                service,
                trigger_label,
                trigger_detail,
                confined,
                group,
                icon,
            } => {
                // Inserted as Stopped (not auto-started): seed a fresh card and set its
                // badge to `Stopped` so it renders `stopped` and `s` (can_start) works —
                // a `Starting` card could not be started.
                let mut card = CardModel::seed(service, trigger_label, confined);
                card.trigger_detail = trigger_detail;
                // Stamp the config-derived group/icon post-seed (the seed leaves them
                // empty by design) so a reload-added card renders under its declared
                // group without a client restart — parity with the `Changed` path.
                card.group = group;
                card.icon = icon;
                // A bare seed starts at the floor; a card added after a resize adopts the
                // current high-water depth so it stays a comparable time series with its
                // peers (ADR-0036), not a stale 256.
                card.ring.grow_to(self.ring_capacity);
                // Anchor the timing rows to the add instant (ADR-0034); `enter` stamps
                // `state_entered_at` as the badge moves Starting → Stopped.
                card.started_at = Some(at);
                card.enter(Badge::Stopped, at);
                self.cards.push(card);
            }
            ServiceEvent::Changed {
                service,
                trigger_label,
                trigger_detail,
                confined,
                group,
                icon,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // Overwrite only the config-derived metadata; a regroup moves the card
                    // to its new bucket on the next render and an icon recolour repaints in
                    // place. The badge, ring, timing, and in-flight marker are the *live*
                    // state and stay untouched. An absent service is a no-op (mirrors
                    // `Orphaned`), so a `changed` for a card this client never seeded folds
                    // to nothing.
                    card.trigger_label = trigger_label;
                    card.trigger_detail = trigger_detail;
                    card.confined = confined;
                    card.group = group;
                    card.icon = icon;
                }
            }
            ServiceEvent::Orphaned { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // Flag only — the running badge is untouched (an orphan keeps running).
                    card.orphan = true;
                }
            }
            ServiceEvent::Adopted { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // Re-bound to its running instance: clear the orphan flag.
                    card.orphan = false;
                }
            }
            ServiceEvent::Dropped { service } => {
                // Removed and not running: pull the card entirely (ADR-0028). Selection
                // is an index re-clamped lazily on read (mirrors group-collapse hiding
                // rows), so the drop touches no selection bookkeeping. An absent service
                // is a natural no-op (retain removes nothing), mirroring the
                // `Orphaned`/`Changed` absent-card tolerance.
                self.cards.retain(|c| c.name != service);
            }
        }
    }

    /// Mark the in-flight fire as finished: fold the **engine-measured** `duration`
    /// carried on the completion event into `busy_total` (the cumulative completed-fire
    /// runtime the info view reports, ADR-0030), record it as the `last_fire` (its
    /// instant, `outcome`, and duration — the info view's `Last fire` row, ADR-0034), and
    /// clear the in-flight marker. `at` is the completion instant (already carried by the
    /// `FireOk`/`FireFailed` arms) and stays the `last_fire.at`; `duration` is the
    /// authoritative fire span the engine timed, folded instead of `at - in_flight_since`
    /// so a fire that starts and finishes inside one drain window (its arrival gap ≈ 0)
    /// still contributes its real ms. The `in_flight_since.is_some()` guard keeps a stray
    /// completion with no in-flight fire folding nothing. The exact fire count still
    /// advances via those arms (the `Runs` cell); the per-fire *duration* is no longer
    /// stored on the ring — the sparkline now samples per-interval busy activity on a
    /// steady cadence (see [`sample_activity`](Self::sample_activity)), so the ring is fed
    /// uniformly across all services rather than only when one fires.
    fn complete_fire(card: &mut CardModel, at: Instant, outcome: FireOutcome, duration: Duration) {
        if card.in_flight_since.is_some() {
            card.busy_total += duration;
            card.last_fire = Some(LastFire {
                at,
                outcome,
                duration,
            });
        }
        card.in_flight_since = None;
    }

    /// Sample every card's current activity onto its ring, one magnitude per call —
    /// the **steady-cadence** sparkline driver (the shell calls this on a fixed
    /// interval, passing `now` as data so the core stays clock-free). For each card the
    /// magnitude is the **per-interval busy delta** measured by a monotonic accumulator:
    /// `busy_elapsed(now) = busy_total + activity_total +
    /// in_flight_since.map(|s| now − s) + busy_since.map(|s| now − s)` is the total busy
    /// time accrued by `now` — completed fires, completed non-fire
    /// service-thread work (poll / init·cleanup / lifecycle, via `activity_total`), the
    /// still-in-flight fire remainder, and the still-in-flight non-fire remainder (a long
    /// poll, via `busy_since`) — and the pushed delta is `busy_elapsed(now) −
    /// busy_sampled` (the value captured at the previous sample), in ms. The new baseline
    /// is then `busy_elapsed(now)`. While a fire runs uninterrupted the delta is ≈ one
    /// cadence; while idle it is `0`, so a window spanning a busy↔idle transition holds
    /// both and the chart moves. Because **every** ring advances by exactly one per call, a
    /// column of sparklines is a comparable time series across services under one cadence.
    ///
    /// Unlike the old `max(in_flight_since, last_sample)` clamp, a fire shorter than one
    /// cadence is **not dropped**: [`complete_fire`](Self::complete_fire) folds its full
    /// duration into `busy_total`, so a fire that starts and finishes between two samples
    /// still lands its ms in the next sample's delta via the `busy_total` term — and a fire
    /// spanning the in-flight boundary is split across samples with no loss and no
    /// double-count. The column is still an at-a-glance activity *trend*; `Runs` remains
    /// the exact count.
    pub fn sample_activity(&mut self, now: Instant) {
        for card in &mut self.cards {
            // The total busy time accrued by `now`: the cumulative completed-fire runtime,
            // the cumulative completed non-fire service-thread work (poll / init·cleanup /
            // lifecycle), the still-in-flight fire remainder, and the still-in-flight
            // non-fire remainder (a long poll animating as it runs). Monotonically
            // non-decreasing per card — the balancing `Busy` folds the authoritative span
            // and clears `busy_since`, so no in-flight sample can exceed the final fold.
            let now_elapsed = card.busy_total
                + card.activity_total
                + card
                    .in_flight_since
                    .map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
                + card
                    .busy_since
                    .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
            // The per-interval delta is the rise since the last sample; advance the baseline.
            // The ring holds per-interval busy time in ms with a 1 ms floor on any non-zero
            // delta: a real-but-sub-ms interval (an instant `run`, a native `is_file` guard)
            // pushes `1` rather than truncating to `0` and vanishing before the renderer's own
            // magnitude floor sees it — a genuinely idle interval (zero delta) still pushes `0`.
            let delta = now_elapsed.saturating_sub(card.busy_sampled);
            let ms = delta.as_millis() as u32;
            card.ring.push(if delta.is_zero() { 0 } else { ms.max(1) });
            card.busy_sampled = now_elapsed;
        }
    }

    /// Post a **timed** transient flash, stamped at `now`. Posting always overwrites, so a
    /// new message replaces the old one and resets its expiry window (A5). Clock-free: the
    /// instant arrives as data, exactly like [`sample_activity`](Self::sample_activity).
    pub fn flash(&mut self, message: impl Into<String>, now: Instant) {
        self.flash = Some(Flash {
            message: message.into(),
            posted_at: Some(now),
        });
    }

    /// Post a **pinned** flash that never auto-expires — used only by the no-supervisor
    /// startup refusal (R5), which leaves the run stopped with nothing else to render.
    pub fn pin_flash(&mut self, message: impl Into<String>) {
        self.flash = Some(Flash {
            message: message.into(),
            posted_at: None,
        });
    }

    /// The live flash message as of `now`, or `None` if there is none or a timed one has
    /// expired. The pure expiry decision (A2): a pinned flash is always live; a timed one
    /// is live while `now` is within [`FLASH_TIMEOUT`] of its post. Read-only — an expired
    /// flash simply stops being reported, it is not mutated on read.
    pub fn flash_message(&self, now: Instant) -> Option<&str> {
        let flash = self.flash.as_ref()?;
        match flash.posted_at {
            None => Some(&flash.message),
            Some(posted_at) if now.saturating_duration_since(posted_at) < FLASH_TIMEOUT => {
                Some(&flash.message)
            }
            Some(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn model() -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "interval 30s", false)],
        )
    }

    fn card<'a>(m: &'a DashboardModel, name: &str) -> &'a CardModel {
        m.cards.iter().find(|c| c.name == name).unwrap()
    }

    // ---- ADR-0068 run-tree view -------------------------------------------------

    /// A fixed civil stamp for the run-tree fold tests.
    fn tstamp() -> afkd_engine::logclock::StampTime {
        afkd_engine::logclock::StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 0,
            millis: 0,
        }
    }

    /// Fold an `Opened` for `service`'s run tree (a `Cmd` node `id` under `parent`).
    fn topen(m: &mut DashboardModel, service: &str, id: u64, parent: Option<u64>, label: &str) {
        m.apply_trace(
            service,
            afkd_engine::trace::TraceEvent::Opened {
                node: afkd_engine::trace::TraceNode {
                    id,
                    parent,
                    kind: afkd_engine::trace::NodeKind::Cmd,
                    label: label.into(),
                    detail: String::new(),
                },
                at: tstamp(),
            },
        );
    }

    /// Fold an `Opened` for `service`'s run tree of an explicit `kind` (node `id` under
    /// `parent`) — the collapse-default tests need `Agent`/`Workflow` nodes, not the plain
    /// `Cmd` [`topen`] builds.
    fn topen_kind(
        m: &mut DashboardModel,
        service: &str,
        id: u64,
        parent: Option<u64>,
        kind: afkd_engine::trace::NodeKind,
        label: &str,
    ) {
        m.apply_trace(
            service,
            afkd_engine::trace::TraceEvent::Opened {
                node: afkd_engine::trace::TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: String::new(),
                },
                at: tstamp(),
            },
        );
    }

    /// Fold a `Closed` for `service`'s run tree node `id` with `status` (a `Cmd` leaf).
    fn tclose(
        m: &mut DashboardModel,
        service: &str,
        id: u64,
        status: afkd_engine::trace::NodeStatus,
    ) {
        m.apply_trace(
            service,
            afkd_engine::trace::TraceEvent::Closed {
                id,
                status,
                elapsed_ms: 1,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
        );
    }

    /// Push one log line for `service` tagged with trace `node` (ADR-0068), via the same
    /// `apply_log` seam the wire fold uses.
    fn tpush(m: &mut DashboardModel, service: &str, node: Option<u64>, text: &str) {
        m.apply_log(LogLine {
            service: service.into(),
            stream: afkd_engine::log::LogStream::Stdout,
            stamp: tstamp(),
            line: text.into(),
            node,
        });
    }

    #[test]
    fn e_enters_and_esc_exits_the_tree_view() {
        // `TreeOpen` enters `Tree{svc}` with the cursor on the first root; `TreeExit`
        // returns to the list.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        m.apply_intent(UiIntent::TreeOpen);
        assert!(m.is_tree_view());
        assert!(matches!(m.ui.view(), ViewMode::Tree { service } if service == "svc"));
        assert_eq!(m.ui.tree_cursor, Some(1), "cursor lands on the first root");
        m.apply_intent(UiIntent::TreeExit);
        assert!(!m.is_tree_view());
        assert!(matches!(m.ui.view(), ViewMode::List));
    }

    #[test]
    fn tree_open_is_a_noop_without_a_selected_service() {
        // Mirrors `toggle_log_view`: no service to open a tree for → no view change.
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        m.apply_intent(UiIntent::TreeOpen);
        assert!(!m.is_tree_view());
    }

    #[test]
    fn a_collapsed_subtree_is_one_row_and_the_clamp_matches_the_render() {
        // Collapsing a subtree folds it to one row, and the count the scroll clamp
        // reads (`tree_rows().len()`) equals the count the renderer produces (one walk).
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        topen(&mut m, "svc", 3, Some(2), "grandchild");
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(m.tree_rows().len(), 3, "fully expanded: three rows");
        // The cursor sits on the root; collapse it.
        m.apply_intent(UiIntent::TreeToggleCollapse);
        assert_eq!(m.tree_rows().len(), 1, "the whole subtree folds to one row");
        // The clamp source and the render source are the one flatten — counts are equal.
        let render = crate::treeview::flatten(
            &card(&m, "svc").trace,
            &m.ui.tree_overrides,
            m.ui.tree_cursor,
        );
        assert_eq!(
            m.tree_rows().len(),
            render.len(),
            "the clamp count equals the render count"
        );
    }

    #[test]
    fn collapse_survives_new_children_arriving() {
        // A node opening under a collapsed parent does not force it open.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeToggleCollapse); // collapse the root
        assert_eq!(m.tree_rows().len(), 1);
        // A fresh child folds in under the collapsed root while the view is open.
        topen(&mut m, "svc", 3, Some(1), "late-child");
        assert_eq!(
            m.ui.tree_overrides.get(&1),
            Some(&true),
            "the node stays collapsed"
        );
        assert_eq!(m.tree_rows().len(), 1, "the new child stays hidden");
    }

    #[test]
    fn cursor_stays_on_the_same_node_when_rows_insert_above() {
        // The cursor tracks the node id, not the row index — a burst of children under
        // an earlier root inserts rows above the cursor, and it stays put on its node.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "fire-one");
        topen(&mut m, "svc", 2, None, "fire-two");
        m.apply_intent(UiIntent::TreeOpen); // cursor on root 1
        m.apply_intent(UiIntent::TreeCursorDown); // → root 2 (row 1)
        assert_eq!(m.ui.tree_cursor, Some(2));
        // Children open under the first root — rows insert above the cursor.
        topen(&mut m, "svc", 3, Some(1), "a");
        topen(&mut m, "svc", 4, Some(1), "b");
        assert_eq!(m.ui.tree_cursor, Some(2), "the cursor is the same node id");
        let rows = m.tree_node_rows();
        let idx = rows.iter().position(|r| r.selected).unwrap();
        assert_eq!(rows[idx].id, 2);
        assert!(
            idx > 1,
            "the cursor's row moved down as rows inserted above it"
        );
    }

    #[test]
    fn h_and_l_collapse_expand_and_step_through_the_tree() {
        // `l` on an expanded parent steps to its first child; `h`
        // on a leaf steps to its parent; `h`/`l` on a parent collapse/expand it in place.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        m.apply_intent(UiIntent::TreeOpen); // cursor root 1, expanded
        m.apply_intent(UiIntent::TreeExpand);
        assert_eq!(
            m.ui.tree_cursor,
            Some(2),
            "l on an expanded parent → first child"
        );
        m.apply_intent(UiIntent::TreeCollapse);
        assert_eq!(m.ui.tree_cursor, Some(1), "h on a leaf → parent");
        m.apply_intent(UiIntent::TreeCollapse);
        assert_eq!(
            m.ui.tree_overrides.get(&1),
            Some(&true),
            "h on the expanded parent collapses it"
        );
        assert_eq!(
            m.ui.tree_cursor,
            Some(1),
            "the cursor stays on the collapsed node"
        );
        m.apply_intent(UiIntent::TreeExpand);
        assert_eq!(
            m.ui.tree_overrides.get(&1),
            Some(&false),
            "l on the collapsed parent expands it"
        );
    }

    #[test]
    fn expand_all_and_collapse_all_fold_the_whole_tree() {
        // Collapse-all folds every parent (only the root row survives),
        // expand-all clears the set, and a hidden cursor re-settles onto the first row.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        topen(&mut m, "svc", 3, Some(2), "grandchild");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCollapseAll);
        assert_eq!(m.ui.tree_overrides.get(&1), Some(&true));
        assert_eq!(m.ui.tree_overrides.get(&2), Some(&true));
        assert_eq!(m.tree_rows().len(), 1, "collapse-all shows only the root");
        m.apply_intent(UiIntent::TreeExpandAll);
        // `E` records explicit expanded overrides (not a clear), so every row is back.
        assert_eq!(m.ui.tree_overrides.get(&1), Some(&false));
        assert_eq!(m.tree_rows().len(), 3, "expand-all restores every row");
        // A deep cursor hidden by a collapse-all falls back to the first visible row.
        m.ui.tree_cursor = Some(3);
        m.apply_intent(UiIntent::TreeCollapseAll);
        assert_eq!(
            m.ui.tree_cursor,
            Some(1),
            "a hidden cursor re-settles onto the first visible row"
        );
    }

    #[test]
    fn tree_cursor_moves_clamp_at_the_ends() {
        // The cursor steps between rows and clamps at both ends;
        // `g` jumps to the first, `G` (frontier) to the last running node — here node 3,
        // the deepest still-running row, which is also the last row.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "a");
        topen(&mut m, "svc", 3, Some(1), "b");
        m.apply_intent(UiIntent::TreeOpen); // rows: 1, 2, 3; cursor on 1
        m.apply_intent(UiIntent::TreeCursorUp);
        assert_eq!(m.ui.tree_cursor, Some(1), "up clamps at the top");
        m.apply_intent(UiIntent::TreeFollowFrontier);
        assert_eq!(
            m.ui.tree_cursor,
            Some(3),
            "G lands on the frontier (last row)"
        );
        assert!(m.ui.tree_scroll().is_following(), "G engages follow");
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.ui.tree_cursor, Some(3), "down clamps at the bottom");
        assert!(
            !m.ui.tree_scroll().is_following(),
            "a manual move disengages follow"
        );
        m.apply_intent(UiIntent::TreeFirst);
        assert_eq!(m.ui.tree_cursor, Some(1), "g jumps to the first row");
    }

    /// Count the body (non-node) rows in a service's visible walk.
    fn body_rows(m: &DashboardModel) -> Vec<treeview::BodyRow> {
        m.tree_rows()
            .into_iter()
            .filter_map(|r| match r {
                treeview::TreeVisibleRow::Body(b) => Some(b),
                treeview::TreeVisibleRow::Node(_) => None,
            })
            .collect()
    }

    #[test]
    fn expanding_a_leaf_shows_its_first_five_lines_and_an_elision_row() {
        // A `Cmd` leaf with 8 tagged output lines, when its body is toggled, shows 5
        // `Line` rows then one `More(3)` row — the count is right and the elision names the
        // remainder.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx"); // a Cmd leaf
        for i in 0..8 {
            tpush(&mut m, "svc", Some(2), &format!("out {i}"));
        }
        // A sibling node's line must never leak under leaf 2.
        tpush(&mut m, "svc", Some(1), "container line");
        m.apply_intent(UiIntent::TreeOpen);
        // No body until toggled (leaf 2 is Running, not failed).
        assert!(body_rows(&m).is_empty(), "no body before expand");
        // Cursor to leaf 2 and toggle its body.
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.ui.tree_cursor, Some(2));
        m.apply_intent(UiIntent::TreeToggleCollapse);
        let bodies = body_rows(&m);
        assert_eq!(bodies.len(), 6, "5 lines + one elision row");
        for (i, b) in bodies.iter().take(5).enumerate() {
            assert_eq!(b.node, 2);
            assert_eq!(b.kind, treeview::BodyKind::Line(format!("out {i}")));
        }
        assert_eq!(
            bodies[5].kind,
            treeview::BodyKind::More(3),
            "the tail names the 3 elided lines"
        );
    }

    #[test]
    fn a_failed_leaf_auto_expands_its_body() {
        // A `Failed` leaf shows its body with NO entry in the body-expanded set — the
        // line you opened the view for is there unasked.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        tpush(&mut m, "svc", Some(2), "panicked at ConnectionRefused");
        tclose(&mut m, "svc", 2, afkd_engine::trace::NodeStatus::Failed);
        m.apply_intent(UiIntent::TreeOpen);
        assert!(
            m.ui.tree_body_expanded.is_empty(),
            "nothing was toggled — the body is automatic"
        );
        let bodies = body_rows(&m);
        assert_eq!(bodies.len(), 1);
        assert_eq!(
            bodies[0].kind,
            treeview::BodyKind::Line("panicked at ConnectionRefused".into())
        );
    }

    #[test]
    fn the_clamp_count_equals_the_render_count_with_a_body_expanded() {
        // With a leaf's body expanded, the scroll-clamp source (`tree_rows().len()`) is
        // the very walk the renderer draws — so a body that expands cannot desync the clamp.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        for i in 0..3 {
            tpush(&mut m, "svc", Some(2), &format!("line {i}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::TreeToggleCollapse); // expand leaf 2's body
                                                      // 2 node rows + 3 body rows = 5 visible rows; the shell renders this same walk.
        assert_eq!(m.tree_rows().len(), 5, "nodes + body rows are one count");
        // Under a viewport of 10 the tree_view renders exactly the same rows.
        let view = crate::treeview::tree_view(&m, 10, tstamp(), 80).unwrap();
        assert_eq!(view.rows.len(), m.tree_rows().len());
    }

    /// The row a node id lands on in the full visible walk (nodes + interleaved bodies) — the
    /// space the scroll `top` indexes.
    fn node_row(m: &DashboardModel, id: u64) -> usize {
        m.tree_rows()
            .iter()
            .position(|r| matches!(r, treeview::TreeVisibleRow::Node(n) if n.id == id))
            .unwrap()
    }

    #[test]
    fn following_reveals_a_new_frontier_node() {
        // With follow engaged (the fresh-open default), a new node opening below the
        // viewport auto-scrolls so the new frontier is visible — no keypress.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=6 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        assert!(
            m.ui.tree_scroll().is_following(),
            "a fresh tree opens following"
        );
        // A new child opens at the frontier (a fresh id, the deepest running node).
        topen(&mut m, "svc", 7, Some(1), "child-7");
        let row = node_row(&m, 7);
        let (top, vp) = (m.tree_scroll_top(), 4);
        assert!(
            row >= top && row < top + vp,
            "the new frontier node (row {row}) is inside the window [{top}, {})",
            top + vp
        );
    }

    #[test]
    fn a_manual_move_disengages_follow_and_freezes_the_viewport() {
        // A manual `j`/`k`/`g` disengages follow; a subsequent new node does not move
        // the frozen viewport.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=6 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        // `j` (down) once: follow disengages, the cursor sits near the top.
        m.apply_intent(UiIntent::TreeCursorDown);
        assert!(!m.ui.tree_scroll().is_following(), "j disengages follow");
        let frozen = m.tree_scroll_top();
        // A new frontier node opens below the viewport — the frozen window must not move.
        topen(&mut m, "svc", 7, Some(1), "child-7");
        assert_eq!(
            m.tree_scroll_top(),
            frozen,
            "a frozen viewport does not chase a new node"
        );
        // `k` and `g` disengage too (re-engage between each with `G`).
        m.apply_intent(UiIntent::TreeFollowFrontier);
        assert!(m.ui.tree_scroll().is_following());
        m.apply_intent(UiIntent::TreeCursorUp);
        assert!(!m.ui.tree_scroll().is_following(), "k disengages follow");
        m.apply_intent(UiIntent::TreeFollowFrontier);
        m.apply_intent(UiIntent::TreeFirst);
        assert!(!m.ui.tree_scroll().is_following(), "g disengages follow");
    }

    #[test]
    fn g_re_engages_follow_on_the_frontier() {
        // From a frozen state, `G` jumps the cursor to the frontier and engages follow.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=6 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        m.apply_intent(UiIntent::TreeFirst); // a manual move → frozen
        assert!(!m.ui.tree_scroll().is_following());
        m.apply_intent(UiIntent::TreeFollowFrontier);
        assert!(m.ui.tree_scroll().is_following(), "G engages follow");
        assert_eq!(
            m.ui.tree_cursor,
            Some(6),
            "G lands the cursor on the frontier (the deepest running node)"
        );
        // The resolved anchor reveals the frontier row.
        let row = node_row(&m, 6);
        let (top, vp) = (m.tree_scroll_top(), 4);
        assert!(
            row >= top && row < top + vp,
            "the frontier row {row} is inside the window [{top}, {})",
            top + vp
        );
    }

    #[test]
    fn a_completed_run_opens_following_but_static_at_the_bottom() {
        // A completed tree (no running node) opens Following but anchored **static** at
        // the bottom (its tail/outcome) — the frontier degrades to the last row, so it never
        // thrashes: no new node ever arrives to move it.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=9 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        // Close every node Ok (deepest id first, so a parent closes after its children) —
        // nothing is left running.
        for id in (1..=9).rev() {
            tclose(&mut m, "svc", id, afkd_engine::trace::NodeStatus::Ok);
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        assert!(
            m.ui.tree_scroll().is_following(),
            "a completed run still opens following"
        );
        let rows = m.tree_rows().len();
        assert_eq!(rows, 9, "root + eight children, all completed");
        assert_eq!(
            m.tree_scroll_top(),
            rows - 4,
            "anchored static at the bottom, not the top"
        );
        // Reading it twice + an unrelated log line does not move it (no frontier to chase).
        let anchor = m.tree_scroll_top();
        assert_eq!(m.tree_scroll_top(), anchor);
        tpush(&mut m, "svc", None, "an unrelated log line");
        assert_eq!(
            m.tree_scroll_top(),
            anchor,
            "a static completed tree never thrashes"
        );
    }

    #[test]
    fn f_toggles_follow_and_freezes_where_it_looks() {
        // `f` disengages by freezing the current resolved anchor (no jump),
        // pinning the cursor to the frontier; a second `f` re-engages.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=6 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        let looked_at = m.tree_scroll_top(); // the resolved following anchor
        m.apply_intent(UiIntent::TreeFollowToggle);
        assert!(!m.ui.tree_scroll().is_following(), "f disengages follow");
        assert_eq!(
            m.tree_scroll_top(),
            looked_at,
            "f freezes exactly where the view was looking — no jump"
        );
        assert_eq!(
            m.ui.tree_cursor,
            Some(6),
            "f pins the cursor to the frontier"
        );
        m.apply_intent(UiIntent::TreeFollowToggle);
        assert!(m.ui.tree_scroll().is_following(), "a second f re-engages");
    }

    #[test]
    fn expanding_an_overflowing_node_shows_the_node_and_first_children() {
        // Expanding a node whose children overflow the viewport anchors the node line to
        // the top so it + as many children as fit are visible below it.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=9 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        // Fold the root to one row, then expand it — the cursor sits on the root throughout.
        m.apply_intent(UiIntent::TreeToggleCollapse);
        assert_eq!(m.tree_rows().len(), 1, "collapsed to the root row");
        m.apply_intent(UiIntent::TreeToggleCollapse);
        assert_eq!(m.tree_rows().len(), 9, "root + eight children");
        assert_eq!(
            m.tree_scroll_top(),
            node_row(&m, 1),
            "the expanded root is anchored to the viewport top"
        );
        assert_eq!(
            m.tree_scroll_top(),
            0,
            "and that row is the top of the tree"
        );
        // The window shows the root then its first children (viewport 4 → root + three).
        let vp = 4;
        for child in 2..=4 {
            let r = node_row(&m, child);
            assert!(
                r >= m.tree_scroll_top() && r < m.tree_scroll_top() + vp,
                "child {child} (row {r}) is within the window"
            );
        }
    }

    #[test]
    fn expanding_a_node_near_the_bottom_reveals_its_children() {
        // A collapsible node sitting at the bottom of the viewport, expanded, still
        // reveals its children — the case the plain cursor-clamp fails today.
        let mut m = model();
        for leaf in 1..=3 {
            topen(&mut m, "svc", leaf, None, &format!("leaf-{leaf}"));
        }
        topen(&mut m, "svc", 4, None, "parent");
        for c in 5..=7 {
            topen(&mut m, "svc", c, Some(4), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        // Step the cursor to the parent and collapse it, so its children are off-screen and
        // the parent sits at the bottom row of the viewport (rows: leaf-1, leaf-2, leaf-3,
        // parent).
        for _ in 0..3 {
            m.apply_intent(UiIntent::TreeCursorDown);
        }
        assert_eq!(m.ui.tree_cursor, Some(4), "cursor on the parent");
        m.apply_intent(UiIntent::TreeToggleCollapse); // collapse — children hidden
        assert_eq!(
            m.tree_rows().len(),
            4,
            "three leaves + the collapsed parent"
        );
        let before = m.tree_scroll_top();
        m.apply_intent(UiIntent::TreeToggleCollapse); // expand — children revealed
        assert!(
            m.tree_scroll_top() > before,
            "the viewport scrolled down to reveal the children"
        );
        assert_eq!(
            m.tree_scroll_top(),
            node_row(&m, 4),
            "the parent is anchored to the top"
        );
        let vp = 4;
        assert!(
            (5..=7).any(|c| {
                let r = node_row(&m, c);
                r >= m.tree_scroll_top() && r < m.tree_scroll_top() + vp
            }),
            "at least one child is now within the window"
        );
    }

    #[test]
    fn collapsing_keeps_the_node_visible_with_the_cursor_on_it() {
        // Collapsing a node keeps it on screen with the cursor on it — no jump.
        let mut m = model();
        for leaf in 1..=5 {
            topen(&mut m, "svc", leaf, None, &format!("leaf-{leaf}"));
        }
        topen(&mut m, "svc", 6, None, "parent");
        for c in 7..=9 {
            topen(&mut m, "svc", c, Some(6), &format!("child-{c}"));
        }
        m.apply_intent(UiIntent::TreeOpen);
        m.set_tree_viewport(4);
        // Scroll the parent down into a low viewport row (five leaves above it).
        for _ in 0..5 {
            m.apply_intent(UiIntent::TreeCursorDown);
        }
        assert_eq!(m.ui.tree_cursor, Some(6), "cursor on the parent");
        m.apply_intent(UiIntent::TreeToggleCollapse); // collapse it
        assert_eq!(m.ui.tree_cursor, Some(6), "the cursor stays on the node");
        let vp = 4;
        let r = node_row(&m, 6);
        assert!(
            r >= m.tree_scroll_top() && r < m.tree_scroll_top() + vp,
            "the collapsed node (row {r}) stays within the window [{}, {})",
            m.tree_scroll_top(),
            m.tree_scroll_top() + vp,
        );
    }

    #[test]
    fn an_evicted_node_shows_no_body() {
        // Node A's lines age out of a tiny ring; expanding A shows ZERO body rows — never
        // node B's lines (the filtered walk cannot surface stale lines).
        let mut m = model();
        m.cards[0].log = crate::logring::LogRing::new(2);
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "node-a");
        topen(&mut m, "svc", 3, Some(1), "node-b");
        // A's two lines, then B's two — A's are evicted from the capacity-2 ring.
        tpush(&mut m, "svc", Some(2), "a-one");
        tpush(&mut m, "svc", Some(2), "a-two");
        tpush(&mut m, "svc", Some(3), "b-one");
        tpush(&mut m, "svc", Some(3), "b-two");
        m.apply_intent(UiIntent::TreeOpen);
        // Expand node A's body (cursor 1 → 2).
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.ui.tree_cursor, Some(2));
        m.apply_intent(UiIntent::TreeToggleCollapse);
        let bodies = body_rows(&m);
        assert!(
            bodies.iter().all(|b| b.node == 2),
            "no other node's rows appear"
        );
        assert!(
            bodies.is_empty(),
            "A's lines evicted → no body, not B's lines: {bodies:?}"
        );
    }

    #[test]
    fn o_opens_the_log_anchored_at_the_cursor_nodes_first_line() {
        // `o` on a node jumps to the log view frozen at that node's first output line —
        // not at the tail. Node 2's first line sits below the head marker + node 1's line.
        let mut m = model();
        m.set_log_content_width(80);
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        tpush(&mut m, "svc", Some(1), "container line");
        tpush(&mut m, "svc", Some(2), "the failing line");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCursorDown); // cursor on node 2
        m.apply_intent(UiIntent::TreeOpenLogAtNode);
        assert!(
            matches!(m.ui.view(), ViewMode::Log { service } if service == "svc"),
            "o switched to the log view"
        );
        // Frozen (not following) at node 2's first physical row: head marker (0) +
        // container line (1) → node 2's line at row 2.
        assert_eq!(*m.ui.log_scroll(), LogScroll::Frozen { top: 2 });
        assert!(!m.ui.log_scroll().is_following(), "anchored, not tailing");
    }

    #[test]
    fn drill_from_the_list_lands_in_the_tree_not_the_log() {
        // Opening a service's detail from the list lands in the run **tree** — the
        // flat log is never the default landing, only reached by the explicit tree `o`.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        m.apply_intent(UiIntent::TreeOpen);
        assert!(
            matches!(m.ui.view(), ViewMode::Tree { service } if service == "svc"),
            "the list drill lands in the tree, not the log",
        );
        assert!(
            !m.ui.view().is_log(),
            "the flat log is not the default landing"
        );
        // The flat log is only reached by the explicit tree `o` (a drill-down).
        m.apply_intent(UiIntent::TreeOpenLogAtNode);
        assert!(
            matches!(m.ui.view(), ViewMode::Log { service } if service == "svc"),
            "the tree `o` reaches the log",
        );
        assert!(
            m.ui.log_from_tree(),
            "the log knows it was drilled from the tree"
        );
    }

    #[test]
    fn log_from_a_tree_node_pops_back_to_the_tree_with_the_cursor_intact() {
        // `o` on node 2 opens that node's log; `Esc`/`o` returns to the tree with the
        // cursor exactly where it was (the tree cursor/overrides are never cleared by the
        // drill).
        let mut m = model();
        m.set_log_content_width(80);
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCursorDown); // cursor on node 2
        assert_eq!(m.ui.tree_cursor, Some(2));
        m.apply_intent(UiIntent::TreeOpenLogAtNode);
        assert!(matches!(m.ui.view(), ViewMode::Log { service } if service == "svc"));
        assert!(m.ui.log_from_tree(), "drilled from the tree");
        // `Esc` pops back to the tree it came from — not the list — cursor preserved.
        m.apply_intent(UiIntent::LogExit);
        assert!(
            matches!(m.ui.view(), ViewMode::Tree { service } if service == "svc"),
            "Esc returns to the tree, not the list",
        );
        assert_eq!(m.ui.tree_cursor, Some(2), "the cursor is where it was left");
        // `o` (the toggle) pops the same way.
        m.apply_intent(UiIntent::TreeOpenLogAtNode);
        m.apply_intent(UiIntent::LogToggle);
        assert!(matches!(m.ui.view(), ViewMode::Tree { service } if service == "svc"));
        assert_eq!(m.ui.tree_cursor, Some(2));
    }

    #[test]
    fn an_empty_tree_still_reaches_the_flat_log_and_pops_back() {
        // A service with no trace opens an empty tree (no cursor); `o` still reaches the
        // whole-service flat log (following the tail) — no dead-end — and `Esc` pops back to
        // the (empty) tree, never stranding the reader.
        let mut m = model();
        m.apply_intent(UiIntent::TreeOpen);
        assert!(
            matches!(m.ui.view(), ViewMode::Tree { service } if service == "svc"),
            "an empty trace still opens the tree",
        );
        assert_eq!(m.ui.tree_cursor, None, "an empty tree has no cursor");
        m.apply_intent(UiIntent::TreeOpenLogAtNode);
        assert!(
            matches!(m.ui.view(), ViewMode::Log { service } if service == "svc"),
            "the empty-tree `o` escapes to the whole-service log",
        );
        assert!(
            m.ui.log_scroll().is_following(),
            "the whole-service log follows the tail",
        );
        assert!(m.ui.log_from_tree(), "still a tree drill-down");
        m.apply_intent(UiIntent::LogExit);
        assert!(
            matches!(m.ui.view(), ViewMode::Tree { service } if service == "svc"),
            "Esc pops back to the tree — no dead-end",
        );
    }

    #[test]
    fn a_whole_service_log_exit_returns_to_the_list() {
        // Decision 4's `false` branch is reachable, not dead: the `LogToggle` intent opens a
        // whole-service log straight from the list (`log_from_tree` false), so `LogExit`
        // returns to the **list**, not a tree.
        let mut m = model();
        m.apply_intent(UiIntent::LogToggle);
        assert!(matches!(m.ui.view(), ViewMode::Log { service } if service == "svc"));
        assert!(
            !m.ui.log_from_tree(),
            "a whole-service open is not from the tree"
        );
        m.apply_intent(UiIntent::LogExit);
        assert!(
            matches!(m.ui.view(), ViewMode::List),
            "Esc returns to the list"
        );
    }

    #[test]
    fn entering_the_tree_view_clears_a_prior_collapse_set() {
        // The collapse set is node-id-keyed and per-service; re-entering the tree clears it
        // so one service's ids never bleed onto another's tree.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeToggleCollapse);
        assert!(m.ui.tree_overrides.contains_key(&1));
        m.apply_intent(UiIntent::TreeExit);
        m.apply_intent(UiIntent::TreeOpen);
        assert!(
            m.ui.tree_overrides.is_empty(),
            "re-entering resets the collapse overrides"
        );
    }

    /// The visible **node** row ids of a service's tree, in order.
    fn node_ids(m: &DashboardModel) -> Vec<u64> {
        m.tree_node_rows().iter().map(|r| r.id).collect()
    }

    #[test]
    fn an_agent_lands_collapsed_and_expands_on_demand() {
        // A `Workflow ▸ Agent ▸ Tool·Tool` tree opens with the agent collapsed —
        // no tool rows — and expanding the agent reveals them.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        topen_kind(&mut m, "svc", 4, Some(2), NodeKind::Tool, "Edit");
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(
            node_ids(&m),
            vec![1, 2],
            "workflow + collapsed agent, no tools"
        );
        // Step onto the agent and expand it.
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.ui.tree_cursor, Some(2));
        m.apply_intent(UiIntent::TreeExpand);
        assert_eq!(node_ids(&m), vec![1, 2, 3, 4], "the tools appear on expand");
    }

    #[test]
    fn a_streaming_agent_arrives_collapsed() {
        // An agent opened *after* the view is up arrives collapsed by default too — no
        // per-frame seeding, the default falls out of the kind.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "agent-1");
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(node_ids(&m), vec![1, 2]);
        // A fresh agent (and its tool) stream in under the workflow.
        topen_kind(&mut m, "svc", 3, Some(1), NodeKind::Agent, "agent-2");
        topen_kind(&mut m, "svc", 4, Some(3), NodeKind::Tool, "Bash");
        assert_eq!(
            node_ids(&m),
            vec![1, 2, 3],
            "the new agent is collapsed, its tool hidden"
        );
        assert!(
            m.ui.tree_overrides.is_empty(),
            "no override was seeded — the default did the work"
        );
    }

    #[test]
    fn user_intent_persists_across_streaming_frames() {
        // An agent the user expanded stays expanded when a further frame streams in; and
        // a workflow the user collapsed stays collapsed across a frame too.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCursorDown); // onto the agent
        m.apply_intent(UiIntent::TreeExpand); // open it
        assert_eq!(m.ui.tree_overrides.get(&2), Some(&false));
        // A further tool streams under the open agent — it must not re-collapse.
        topen_kind(&mut m, "svc", 4, Some(2), NodeKind::Tool, "Edit");
        assert_eq!(
            m.ui.tree_overrides.get(&2),
            Some(&false),
            "the agent stays open"
        );
        assert_eq!(node_ids(&m), vec![1, 2, 3, 4], "its tools stay shown");

        // Twin: a workflow the user manually collapsed stays collapsed across a frame.
        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Sandbox, "sandbox");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Agent, "agent");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCursorDown); // onto the workflow
        m.apply_intent(UiIntent::TreeCollapse); // collapse it
        assert_eq!(m.ui.tree_overrides.get(&2), Some(&true));
        topen_kind(&mut m, "svc", 4, Some(2), NodeKind::Agent, "agent-2");
        assert_eq!(
            m.ui.tree_overrides.get(&2),
            Some(&true),
            "the workflow stays collapsed"
        );
        assert_eq!(node_ids(&m), vec![1, 2], "the streamed agent stays hidden");
    }

    #[test]
    fn expand_all_and_collapse_all_override_the_agent_default() {
        // `E` reveals a default-collapsed agent's tools (overrides the default), and `A`
        // folds every parent to the root row.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(
            node_ids(&m),
            vec![1, 2],
            "the agent is collapsed by default"
        );
        m.apply_intent(UiIntent::TreeExpandAll);
        assert_eq!(
            node_ids(&m),
            vec![1, 2, 3],
            "E overrides the agent default and reveals the tool"
        );
        m.apply_intent(UiIntent::TreeCollapseAll);
        assert_eq!(node_ids(&m), vec![1], "A folds every parent to the root");
    }

    #[test]
    fn the_clamp_count_equals_the_render_count_with_an_agent_expanded() {
        // With a default-collapsed agent opened, the scroll-clamp source
        // (`tree_rows().len()`) is the very walk the renderer draws — the single walk holds.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::TreeExpand); // open the agent
        assert_eq!(m.tree_rows().len(), 3, "workflow + agent + tool");
        let view = crate::treeview::tree_view(&m, 10, tstamp(), 80).unwrap();
        assert_eq!(view.rows.len(), m.tree_rows().len());
    }

    #[test]
    fn agent_finished_accumulates_usage_per_service_and_totals_across_services() {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("a", "interval 30s", false),
                CardModel::seed("b", "interval 30s", false),
            ],
        );
        let t = m.started;
        // Two agent runs on `a` (a multi-agent fire folds one event each), one on `b`.
        m.apply(
            ServiceEvent::AgentFinished {
                service: "a".into(),
                turns: Some(2),
                tokens: Some(1_000),
                cost: Some(0.05),
            },
            t,
        );
        m.apply(
            ServiceEvent::AgentFinished {
                service: "a".into(),
                turns: Some(3),
                tokens: Some(500),
                cost: Some(0.02),
            },
            t,
        );
        m.apply(
            ServiceEvent::AgentFinished {
                service: "b".into(),
                turns: Some(1),
                tokens: Some(250),
                cost: Some(0.01),
            },
            t,
        );
        // Per service: `a` summed its two runs; `b` carries its one.
        assert_eq!(card(&m, "a").tokens_total, 1_500);
        assert_eq!(card(&m, "a").turns_total, 5);
        assert!((card(&m, "a").cost_total - 0.07).abs() < 1e-9);
        assert_eq!(card(&m, "b").tokens_total, 250);
        // Session totals sum across every service.
        assert_eq!(m.total_tokens(), 1_750);
        assert!((m.total_cost() - 0.08).abs() < 1e-9);
    }

    #[test]
    fn agent_finished_adds_only_envelope_confirmed_fields() {
        // An unconfirmed field (`None`) adds nothing — never a fabricated 0 — so a run
        // that reported only a cost leaves tokens/turns untouched.
        let mut m = model();
        m.apply(
            ServiceEvent::AgentFinished {
                service: "svc".into(),
                turns: None,
                tokens: None,
                cost: Some(0.03),
            },
            m.started,
        );
        assert_eq!(card(&m, "svc").tokens_total, 0);
        assert_eq!(card(&m, "svc").turns_total, 0);
        assert!((card(&m, "svc").cost_total - 0.03).abs() < 1e-9);
    }

    #[test]
    fn a_card_begins_starting_until_armed() {
        let m = model();
        // A freshly seeded card is `starting` (arming) until `service_armed` lands it idle.
        assert_eq!(card(&m, "svc").badge, Badge::Starting);
    }

    #[test]
    fn armed_lifts_starting_to_idle() {
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Idle);
    }

    #[test]
    fn fire_started_sets_busy_and_in_flight() {
        let mut m = model();
        let t = Instant::now();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t,
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Busy);
        assert_eq!(c.in_flight_since, Some(t));
    }

    #[test]
    fn step_entered_updates_the_breadcrumb() {
        let mut m = model();
        m.apply(
            ServiceEvent::StepEntered {
                service: "svc".into(),
                breadcrumb: "▶ coder".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").breadcrumb, "▶ coder");
    }

    #[test]
    fn fire_ok_increments_counts_and_returns_to_idle() {
        let mut m = model();
        let start = Instant::now();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            start,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::ZERO,
            },
            start + Duration::from_millis(50),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Idle);
        assert_eq!((c.fires, c.fail), (1, 0));
        // Completing a fire clears the in-flight marker but no longer pushes a per-fire
        // duration: the sparkline is now fed by `sample_activity` on a steady cadence,
        // so the ring stays empty until a sample is taken.
        assert_eq!(c.in_flight_since, None);
        assert_eq!(c.ring.len(), 0);
    }

    #[test]
    fn fire_failed_counts_the_failure_and_returns_to_idle() {
        // A transient fire fault does NOT change service state (ADR-0030): the service
        // stays armed and returns to `idle`; only the fail count + breadcrumb record it.
        let mut m = model();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::FireFailed {
                service: "svc".into(),
                reason: "boom".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Idle);
        assert_eq!((c.fires, c.fail), (1, 1));
        assert_eq!(c.breadcrumb, "boom");
    }

    #[test]
    fn service_error_counts_an_error_without_changing_state_or_counting_a_fail() {
        // A swallowed trigger diagnostic (not a fire, not a crash): it bumps `errors` and
        // the breadcrumb but leaves the service **state** untouched — `fires`/`fail` stay
        // 0 and the badge does not change (the card was `starting`).
        let mut m = model();
        m.apply(
            ServiceEvent::Errored {
                service: "svc".into(),
                reason: "afkd: board unreachable".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Starting);
        assert_eq!(c.errors, 1);
        assert_eq!((c.fires, c.fail), (0, 0));
        assert_eq!(c.breadcrumb, "afkd: board unreachable");
    }

    #[test]
    fn service_error_does_not_clobber_an_in_flight_fire() {
        // A diagnostic raised mid-fire (e.g. an attempt-comment post failure) bumps
        // `errors` and the breadcrumb but leaves the busy badge intact.
        let mut m = model();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Errored {
                service: "svc".into(),
                reason: "afkd: post failed".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Busy);
        assert_eq!(c.errors, 1);
    }

    #[test]
    fn a_crash_sets_the_terminal_badge_and_can_restart() {
        // An involuntary exit (an `init` fault) lands the service in the terminal
        // `crashed` alarm: distinct from a transient fault, it DOES change state, bumps
        // the Errors count + records the reason, and is startable (`s` recovers it).
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "init failed: boom".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Crashed);
        assert!(c.badge.can_start());
        assert_eq!(c.errors, 1);
        assert_eq!((c.fires, c.fail), (0, 0));
        assert_eq!(c.last_error.as_deref(), Some("init failed: boom"));
    }

    #[test]
    fn stop_sends_stopping_then_paused_confirms_stopped() {
        // The optimistic transitional flow (ADR-0026): a `Stopping` edge (the dashboard
        // sent a `Stop`) shows `stopping`, and the engine's `Paused(true)` confirmation
        // settles the terminal `stopped`.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        m.apply(
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: true,
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopped);
    }

    #[test]
    fn a_paused_true_seed_renders_stopped_and_startable() {
        // ADR-0043 (view half): a freshly seeded card is `Starting`; an
        // `autostart false` service announces `service_paused(true)` at boot, which the
        // existing fold settles to `Stopped` — and `s` (can_start) is enabled — with no
        // TUI change. This is the boot-time counterpart of the control-Stop confirmation.
        let mut m = model();
        assert_eq!(card(&m, "svc").badge, Badge::Starting);
        m.apply(
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: true,
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(
            c.badge,
            Badge::Stopped,
            "a boot-parked seed renders Stopped"
        );
        assert!(c.badge.can_start(), "a parked card is startable via `s`");
    }

    #[test]
    fn an_in_flight_fire_completing_does_not_unstick_a_stopping_card() {
        // If a `Stop` lands while a fire is in flight, the fire's own ok/fail completion
        // must NOT flip the draining card back to idle — it stays `stopping` until the
        // engine confirms `stopped`.
        let mut m = model();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
    }

    #[test]
    fn draining_event_folds_to_stopping_and_settles() {
        // The engine's graceful-drain transcription (`ServiceEvent::Draining`)
        // folds a busy card to a genuine `Badge::Stopping` in the model, and a later
        // `Paused(true)` settles it `Stopped` with no self-driven `Busy → Stopped`. This is
        // the direct model-level proof of the regression fix.
        let mut m = model();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Busy);
        // The engine drains it (a `q`): the transcription lands a real `Stopping`.
        m.begin_quitting();
        m.apply(
            ServiceEvent::Draining {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        // The joiner settles it, exactly as the engine parks the drained stop.
        m.apply(
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: true,
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopped);
    }

    #[test]
    fn sample_activity_advances_every_ring_uniformly() {
        // Two cards: one busy (a fire in flight), one idle. Each `sample_activity` call
        // pushes exactly one magnitude onto EVERY ring (uniform cadence), so the rings
        // grow together; the busy ring's samples rise (> 0) while the idle ring's are all
        // 0 (flat baseline).
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("busy_svc", "manual", false),
                CardModel::seed("idle_svc", "manual", false),
            ],
        );
        let start = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "busy_svc".into(),
            },
            start,
        );
        // Sample N times at increasing instants.
        let n = 5;
        for i in 1..=n {
            m.sample_activity(start + Duration::from_secs(i));
        }
        let busy = card(&m, "busy_svc");
        let idle = card(&m, "idle_svc");
        // Both rings advanced by N (uniform cadence).
        assert_eq!(busy.ring.len(), n as usize);
        assert_eq!(idle.ring.len(), n as usize);
        // The busy ring is a FLAT PLATEAU bounded to one cadence: with 1 s spacing and a
        // fire started at `m.started`, each per-interval delta is exactly 1000 ms — no
        // cumulative push, so the sequence is not the old monotonically rising staircase.
        let busy_vals: Vec<u32> = busy.ring.iter().copied().collect();
        assert!(
            busy_vals.iter().all(|&v| v == 1000),
            "busy samples are a one-cadence plateau: {busy_vals:?}"
        );
        assert!(
            !busy_vals.windows(2).all(|w| w[1] > w[0]),
            "busy samples are NOT a rising staircase: {busy_vals:?}"
        );
        // The idle ring reads a flat 0 baseline.
        let idle_vals: Vec<u32> = idle.ring.iter().copied().collect();
        assert!(
            idle_vals.iter().all(|&v| v == 0),
            "idle samples are flat 0: {idle_vals:?}"
        );
    }

    #[test]
    fn seeded_card_ring_starts_at_the_floor() {
        // A freshly seeded model's card rings start at the minimum window (the floor a
        // narrow terminal keeps).
        let m = model();
        assert_eq!(card(&m, "svc").ring.capacity(), RING_CAPACITY_FLOOR);
        assert_eq!(m.ring_capacity, RING_CAPACITY_FLOOR);
    }

    #[test]
    fn set_ring_capacity_grows_every_card_and_preserves_samples() {
        // A wider Activity column deepens EVERY card's ring uniformly, retaining the
        // samples each ring already holds.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("a", "manual", false),
                CardModel::seed("b", "manual", false),
            ],
        );
        let start = m.started;
        for i in 1..=3 {
            m.sample_activity(start + Duration::from_secs(i));
        }
        let before: Vec<Vec<u32>> = m
            .cards
            .iter()
            .map(|c| c.ring.iter().copied().collect())
            .collect();
        let bigger = RING_CAPACITY_FLOOR + 1024;
        m.set_ring_capacity(bigger);
        for (card, samples) in m.cards.iter().zip(&before) {
            assert_eq!(card.ring.capacity(), bigger, "every ring grows uniformly");
            let after: Vec<u32> = card.ring.iter().copied().collect();
            assert_eq!(&after, samples, "retained samples are unchanged");
        }
    }

    #[test]
    fn set_ring_capacity_keeps_high_water_on_shrink() {
        // The high-water never shrinks: a narrower terminal draws fewer cells from the same
        // deeper ring, so the retained history survives.
        let mut m = model();
        m.set_ring_capacity(2048);
        m.set_ring_capacity(300);
        assert_eq!(m.ring_capacity, 2048);
        for card in &m.cards {
            assert_eq!(
                card.ring.capacity(),
                2048,
                "the ring stays at the high-water"
            );
        }
    }

    #[test]
    fn added_card_adopts_current_high_water_capacity() {
        // A card added after a resize adopts the high-water depth, not the stale floor, so
        // it is a comparable time series with its peers.
        let mut m = model();
        let high_water = RING_CAPACITY_FLOOR + 1024;
        m.set_ring_capacity(high_water);
        m.apply(
            ServiceEvent::Added {
                service: "late".into(),
                trigger_label: "none".into(),
                trigger_detail: "none".into(),
                confined: false,
                group: String::new(),
                icon: String::new(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "late").ring.capacity(), high_water);
    }

    #[test]
    fn changed_overwrites_metadata_in_place_and_leaves_live_state_alone() {
        // A reconcile `Changed` overwrites only the config-derived metadata (trigger
        // label/detail, sandbox flag, group) of an existing card, moving it to its new
        // group — while its live badge, in-flight marker, and ring are untouched. This is
        // the client half of the reload-metadata fix (the daemon half is host.rs's merge).
        let mut m = model();
        let t = m.started;
        // Drive `svc` mid-fire so it carries live state a metadata update must not disturb.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t,
        );
        assert_eq!(card(&m, "svc").badge, Badge::Busy);
        let in_flight = card(&m, "svc").in_flight_since;

        m.apply(
            ServiceEvent::Changed {
                service: "svc".into(),
                trigger_label: "interval 2h".into(),
                trigger_detail: "interval · every 2h".into(),
                confined: true,
                group: "new".into(),
                icon: "🚀".into(),
            },
            t + Duration::from_secs(1),
        );

        let c = card(&m, "svc");
        assert_eq!(c.group, "new", "the card moved to its new group");
        assert_eq!(c.icon, "🚀", "the recolour overwrote the icon in place");
        assert_eq!(c.trigger_label, "interval 2h", "the fresh label landed");
        assert_eq!(c.trigger_detail, "interval · every 2h");
        assert!(c.confined, "the fresh sandbox flag landed");
        assert_eq!(c.badge, Badge::Busy, "the live badge is untouched");
        assert_eq!(
            c.in_flight_since, in_flight,
            "the in-flight marker is untouched"
        );
    }

    #[test]
    fn changed_for_an_unknown_service_is_a_noop() {
        // A `Changed` for a service this client never seeded folds to nothing (mirrors the
        // `Orphaned`/`Adopted` absent-card guard) — no panic, no phantom card.
        let mut m = model();
        m.apply(
            ServiceEvent::Changed {
                service: "ghost".into(),
                trigger_label: "interval 2h".into(),
                trigger_detail: "interval · every 2h".into(),
                confined: true,
                group: "new".into(),
                icon: "🚀".into(),
            },
            m.started,
        );
        assert_eq!(m.cards.len(), 1, "no phantom card was created");
        assert!(m.cards.iter().all(|c| c.name != "ghost"));
    }

    #[test]
    fn busy_to_idle_transition_drops_to_zero() {
        // A busy→idle transition must make the chart move. Under the accumulator the first
        // post-completion sample captures the residual busy *tail* (the busy time between
        // the previous sample and the `FireOk`, folded into `busy_total`), so it is > 0 —
        // the old immediate-drop bug is fixed. Only a *fully idle* interval afterwards
        // reads 0, so the window holds both the residual tail and a true 0.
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
        m.sample_activity(start + Duration::from_secs(1));
        m.sample_activity(start + Duration::from_secs(2));
        // Complete the fire mid-interval, then sample: this bin captures the residual tail
        // (+2..+2.5 s = 500 ms) via `busy_total`, not an immediate 0. The carried
        // `elapsed` (2500 ms) matches the observed span, so the fold is behaviour-neutral.
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(2500),
            },
            start + Duration::from_millis(2500),
        );
        m.sample_activity(start + Duration::from_secs(3));
        // A subsequent fully-idle interval reads a true 0.
        m.sample_activity(start + Duration::from_secs(4));
        let vals: Vec<u32> = card(&m, "svc").ring.iter().copied().collect();
        assert_eq!(
            vals.last(),
            Some(&0),
            "the fully-idle sample reads 0: {vals:?}"
        );
        assert_eq!(
            vals[vals.len() - 2],
            500,
            "the residual-tail bin is the in-interval busy, not an immediate 0: {vals:?}"
        );
        assert!(
            vals.iter().any(|&v| v > 0) && vals.contains(&0),
            "window holds both non-zero and 0: {vals:?}"
        );
    }

    #[test]
    fn idle_to_busy_transition_is_nonzero() {
        // An idle→busy transition must make the chart move: once a fire starts, the next
        // sample reads non-zero, so the window holds both a 0 and a non-zero.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let start = m.started;
        m.sample_activity(start + Duration::from_secs(1)); // idle: 0
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            start + Duration::from_millis(1500),
        );
        m.sample_activity(start + Duration::from_secs(2)); // busy: > 0
        let vals: Vec<u32> = card(&m, "svc").ring.iter().copied().collect();
        assert!(
            vals.last().is_some_and(|&v| v > 0),
            "post-start sample is non-zero: {vals:?}"
        );
        assert!(
            vals.iter().any(|&v| v > 0) && vals.contains(&0),
            "window holds both 0 and non-zero: {vals:?}"
        );
    }

    #[test]
    fn a_service_busy_span_bumps_the_sparkline_like_a_fire_does() {
        // The acceptance proof: a `Busy` span (a poll / init·cleanup / lifecycle action)
        // lands on the ring identically to a `run{}` fire's `FireOk` of the same duration.
        // Two sibling changes, one fed each event, sample together — the newest bins match.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("busy", "interval 30s", false),
                CardModel::seed("fire", "interval 30s", false),
            ],
        );
        let t = m.started;
        let span = Duration::from_millis(1234);
        // The non-fire work lands as a lump (arrival ignored), exactly like a sub-cadence
        // fire lands via `complete_fire`. The fire spans start→ok inside one interval.
        m.apply(
            ServiceEvent::Busy {
                service: "busy".into(),
                elapsed: span,
            },
            t,
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "fire".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "fire".into(),
                elapsed: span,
            },
            t + span,
        );
        m.sample_activity(t + Duration::from_secs(1));
        let busy = card(&m, "busy").ring.iter().last().copied();
        let fire = card(&m, "fire").ring.iter().last().copied();
        assert_eq!(busy, Some(1234), "the Busy span lands its ms on the ring");
        assert_eq!(
            busy, fire,
            "a Busy span bumps the sparkline the same way a fire does"
        );
    }

    #[test]
    fn a_busy_started_span_feeds_the_sparkline_while_in_flight() {
        // Each sample tick pushes the in-flight remainder, and the badge stays `Idle`
        // throughout (this marker is orthogonal to `Badge::Busy`).
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "trello", false)],
        );
        let t = m.started;
        // Arm the service so it reads `Idle`, then open a non-fire span (the claim).
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::BusyStarted {
                service: "svc".into(),
            },
            t,
        );
        // Sample across the in-flight window with NO completion — each delta ≈ one cadence.
        m.sample_activity(t + Duration::from_secs(1));
        m.sample_activity(t + Duration::from_secs(2));
        m.sample_activity(t + Duration::from_secs(3));
        let vals: Vec<u32> = card(&m, "svc").ring.iter().copied().collect();
        let tail = &vals[vals.len() - 3..];
        assert!(
            tail.iter().all(|&v| v > 0),
            "the in-flight claim animates the sparkline as it runs: {tail:?}"
        );
        assert_eq!(
            card(&m, "svc").busy_since,
            Some(t),
            "the span stays in flight (uncompleted)"
        );
        assert_eq!(
            card(&m, "svc").badge,
            Badge::Idle,
            "a claim in flight still reads Idle — the marker feeds only the sparkline"
        );
    }

    #[test]
    fn a_busy_started_then_completion_folds_without_double_count() {
        // The in-flight animation must not double-count: after the balancing `Busy` folds
        // the authoritative 10s span, the summed ring pushes equal exactly 10s (not the
        // ~19s an animated-then-refolded span would give), and `busy_since` clears.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "trello", false)],
        );
        let t = m.started;
        m.apply(
            ServiceEvent::BusyStarted {
                service: "svc".into(),
            },
            t,
        );
        // Sample through the settle window (t+1..t+9) while the span is in flight.
        for s in 1..=9 {
            m.sample_activity(t + Duration::from_secs(s));
        }
        // The poll completes carrying the engine-measured 10s span; then one more sample.
        m.apply(
            ServiceEvent::Busy {
                service: "svc".into(),
                elapsed: Duration::from_secs(10),
            },
            t + Duration::from_secs(10),
        );
        m.sample_activity(t + Duration::from_secs(10));
        assert_eq!(
            card(&m, "svc").activity_total,
            Duration::from_secs(10),
            "the completion folds the authoritative span exactly once"
        );
        assert_eq!(
            card(&m, "svc").busy_since,
            None,
            "the completion clears the in-flight marker"
        );
        let sum: u64 = card(&m, "svc").ring.iter().map(|&v| u64::from(v)).sum();
        assert_eq!(
            sum, 10_000,
            "the summed ring pushes equal the 10s span — animated, but no double-count"
        );
    }

    #[test]
    fn service_busy_folds_additively_and_leaves_busy_total_untouched() {
        // Two `Busy` spans before one sample fold additively onto the ring; and a `Busy`
        // interleaved around a fire never disturbs `busy_total` (the info-view total run
        // time is fire-only), so there is no double-count.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "interval 30s", false)],
        );
        let t = m.started;
        // A poll span, then a fire, then a terminal-lifecycle span — the serial trigger
        // loop's real order. The fire's 500 ms is the ONLY thing that reaches `busy_total`.
        m.apply(
            ServiceEvent::Busy {
                service: "svc".into(),
                elapsed: Duration::from_millis(200),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(500),
            },
            t + Duration::from_millis(500),
        );
        m.apply(
            ServiceEvent::Busy {
                service: "svc".into(),
                elapsed: Duration::from_millis(300),
            },
            t,
        );
        m.sample_activity(t + Duration::from_secs(1));
        // The ring's bin sums all three disjoint spans: 200 + 500 + 300 = 1000 ms.
        assert_eq!(
            card(&m, "svc").ring.iter().last().copied(),
            Some(1000),
            "the two Busy spans and the fire fold additively onto the sparkline",
        );
        // But `busy_total` (the fire-only info-view number) carries the fire's 500 ms only.
        assert_eq!(
            card(&m, "svc").busy_total,
            Duration::from_millis(500),
            "non-fire Busy work never inflates the fire-only total run time",
        );
        assert_eq!(
            card(&m, "svc").activity_total,
            Duration::from_millis(500),
            "the two non-fire spans accumulate in the separate activity_total",
        );
    }

    #[test]
    fn first_busy_sample_is_bounded_to_one_interval() {
        // The opening delta is bounded to ≈ one interval: `busy_sampled` starts at `ZERO`
        // and the first `busy_elapsed` only counts from `in_flight_since`, so the delta is
        // the in-interval busy portion — never the whole elapsed-since-start.
        // (a) Session opening: a fire in flight since attach, first sample at +1 s ⇒ 1000,
        // one interval, not a multiple of uptime.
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
        m.sample_activity(start + Duration::from_secs(1));
        assert_eq!(
            card(&m, "svc").ring.iter().last().copied(),
            Some(1000),
            "opening sample is bounded to one interval"
        );

        // (b) Mid-interval fire start: advance `busy_sampled` (it stays at `ZERO` across
        // five idle samples), start a fire at +5.5 s, sample at +6 s ⇒ 500 — only the
        // in-interval busy portion.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let start = m.started;
        for i in 1..=5 {
            m.sample_activity(start + Duration::from_secs(i));
        }
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            start + Duration::from_millis(5500),
        );
        m.sample_activity(start + Duration::from_secs(6));
        assert_eq!(
            card(&m, "svc").ring.iter().last().copied(),
            Some(500),
            "mid-interval start contributes only its in-interval portion"
        );
    }

    #[test]
    fn sub_tick_fire_is_not_dropped() {
        // A fire that both starts and finishes strictly between two samples must not
        // vanish. The old `max(in_flight_since, last_sample)` clamp pushed 0 (the fire was
        // already over by the next sample); the accumulator captures its full duration via
        // `busy_total` at the next sample.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        );
        let start = m.started;
        // Establish a baseline at +1 s (idle ⇒ 0).
        m.sample_activity(start + Duration::from_secs(1));
        // A 400 ms fire entirely inside the +1..+2 interval.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            start + Duration::from_millis(1200),
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(400),
            },
            start + Duration::from_millis(1600),
        );
        m.sample_activity(start + Duration::from_secs(2));
        assert_eq!(
            card(&m, "svc").ring.iter().last().copied(),
            Some(400),
            "the sub-tick fire's 400 ms lands in exactly one bin, not 0"
        );
    }

    #[test]
    fn busy_spanning_a_boundary_splits_without_loss() {
        // A fire spanning several sample boundaries is split across bins with no loss
        // and no double-count. A 2000 ms fire (+0.5..+2.5 s) sampled at +1, +2, +3 yields
        // deltas 500, 1000, 500 — the last bin is the residual tail captured via
        // `busy_total` after `FireOk` clears `in_flight_since`.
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
            start + Duration::from_millis(500),
        );
        m.sample_activity(start + Duration::from_secs(1));
        m.sample_activity(start + Duration::from_secs(2));
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(2000),
            },
            start + Duration::from_millis(2500),
        );
        m.sample_activity(start + Duration::from_secs(3));
        let vals: Vec<u32> = card(&m, "svc").ring.iter().copied().collect();
        assert_eq!(
            vals,
            vec![500, 1000, 500],
            "split into three bins: {vals:?}"
        );
        assert_eq!(
            vals.iter().sum::<u32>(),
            2000,
            "the deltas sum to the true busy with no loss or double-count: {vals:?}"
        );
        // No bin exceeds the true busy accrued in its interval ([0.5,1]=500, [1,2]=1000,
        // [2,3]=500, the fire ending at +2.5).
        assert!(
            vals[0] <= 500 && vals[1] <= 1000 && vals[2] <= 500,
            "{vals:?}"
        );
    }

    /// A single-card model for the carried-duration sparkline tests.
    fn one(name: &str) -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![CardModel::seed(name, "manual", false)],
        )
    }

    #[test]
    fn short_fire_same_drain_window_is_visible() {
        // A 29 ms fire whose `FireStarted` and `FireOk` land in
        // the SAME drain window (no sample between, arrival gap ≈ 0) must still be visible.
        // Today's `at - in_flight_since` fold would yield 0 here (the bug); folding the
        // engine-measured `elapsed` lands the real 29 ms in the next sample's bin.
        let mut m = one("svc");
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(29),
            },
            t, // same instant: the arrival gap carries nothing — only `elapsed` does
        );
        m.sample_activity(t + Duration::from_secs(1));
        assert_eq!(
            card(&m, "svc").ring.iter().last().copied(),
            Some(29),
            "the same-window fire's 29 ms lands in the bin, not 0"
        );
        // And it renders above the alive baseline (a flat-idle bin renders the floor only).
        let busy =
            crate::sparkline::sparkline(&[29], crate::sparkline::SparkStyle::Braille, 1, true);
        let baseline =
            crate::sparkline::sparkline(&[0], crate::sparkline::SparkStyle::Braille, 1, true);
        assert_ne!(
            busy, baseline,
            "the 29 ms bin renders above the alive baseline"
        );
    }

    #[test]
    fn same_carried_duration_yields_same_busy_total_regardless_of_arrival_gap() {
        // The fold is over the carried duration, not a subtraction of arrival instants.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("prompt", "manual", false),
                CardModel::seed("laggy", "manual", false),
            ],
        );
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "prompt".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "prompt".into(),
                elapsed: Duration::from_millis(40),
            },
            t, // instant arrival
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "laggy".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "laggy".into(),
                elapsed: Duration::from_millis(40),
            },
            t + Duration::from_secs(5), // a 5 s arrival gap the fold must ignore
        );
        assert_eq!(card(&m, "prompt").busy_total, Duration::from_millis(40));
        assert_eq!(
            card(&m, "laggy").busy_total,
            Duration::from_millis(40),
            "the arrival gap does not inflate the busy total — only the carried duration counts"
        );
    }

    #[test]
    fn single_short_fire_renders_above_baseline() {
        // An idle baseline, then a 29 ms fire fully
        // inside one interval, sampled at the interval's end. The bin reads 29 and its alive
        // Braille render sits above the baseline the idle bins render.
        let mut m = one("svc");
        let t = m.started;
        m.sample_activity(t + Duration::from_secs(1)); // idle baseline ⇒ 0
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t + Duration::from_millis(1200),
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(29),
            },
            t + Duration::from_millis(1300),
        );
        m.sample_activity(t + Duration::from_secs(2));
        let vals: Vec<u32> = card(&m, "svc").ring.iter().copied().collect();
        assert_eq!(
            vals,
            vec![0, 29],
            "an idle bin then the 29 ms fire bin: {vals:?}"
        );
        // The alive render of the real ring differs from a flat-idle ring of the same length:
        // the busy bin is ≥ 1 notch above the continuous baseline floor.
        let rendered =
            crate::sparkline::sparkline(&vals, crate::sparkline::SparkStyle::Braille, 8, true);
        let flat =
            crate::sparkline::sparkline(&[0, 0], crate::sparkline::SparkStyle::Braille, 8, true);
        assert_ne!(
            rendered, flat,
            "the short fire lifts the chart above baseline"
        );
    }

    #[test]
    fn printouts_short_fire_lights_the_block_cell() {
        // The engine-measured 8 ms lands in the ring, and the Block render sits above the
        // idle glyph `▁` (before the ramp floor it read the same glyph as idle — the bug).
        let mut m = one("printouts");
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "printouts".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "printouts".into(),
                elapsed: Duration::from_millis(8),
            },
            t, // start + complete in one window, as `[t]` force-fires a pgrep
        );
        m.sample_activity(t + Duration::from_secs(1));
        assert_eq!(
            card(&m, "printouts").ring.iter().last().copied(),
            Some(8),
            "the 8 ms fire lands in the bin"
        );
        assert_ne!(
            crate::sparkline::sparkline(&[8], crate::sparkline::SparkStyle::Block, 1, false),
            "▁",
            "the 8 ms fire renders above the idle Block glyph"
        );
    }

    #[test]
    fn sub_millisecond_fire_still_registers() {
        // A genuinely instant fire (500 µs, under the ring's 1 ms resolution) still
        // registers — `sample_activity` floors a non-zero delta to 1 ms rather than truncating
        // it to 0, and the Block render then floors that 1 above idle.
        let mut m = one("instant");
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "instant".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "instant".into(),
                elapsed: Duration::from_micros(500),
            },
            t,
        );
        m.sample_activity(t + Duration::from_secs(1));
        let last = card(&m, "instant").ring.iter().last().copied();
        assert_eq!(
            last,
            Some(1),
            "a sub-ms fire floors to 1 on the ring, not 0"
        );
        assert_ne!(
            crate::sparkline::sparkline(
                &[last.unwrap()],
                crate::sparkline::SparkStyle::Block,
                1,
                false
            ),
            "▁",
            "the sub-ms fire renders above the idle Block glyph"
        );
    }

    #[test]
    fn spanning_fire_folds_exactly_the_carried_duration() {
        // A fire spanning two sample boundaries whose carried `elapsed` (2100 ms) is the
        // authoritative total — deliberately a touch longer than the naive `at - since`
        // (2000 ms wall span). The provisional in-flight bins plus the residual-tail bin sum
        // to exactly the carried duration, with no negative or dropped delta.
        let mut m = one("svc");
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t + Duration::from_millis(500),
        );
        m.sample_activity(t + Duration::from_secs(1)); // provisional: 500
        m.sample_activity(t + Duration::from_secs(2)); // provisional: 1000
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(2100), // authoritative, ≠ the 2000 ms span
            },
            t + Duration::from_millis(2500),
        );
        m.sample_activity(t + Duration::from_secs(3)); // residual tail: 2100 - 1500 = 600
        let vals: Vec<u32> = card(&m, "svc").ring.iter().copied().collect();
        assert_eq!(
            vals,
            vec![500, 1000, 600],
            "split into three bins: {vals:?}"
        );
        assert_eq!(
            vals.iter().sum::<u32>(),
            2100,
            "the bins sum to exactly the carried duration, not the wall span: {vals:?}"
        );
        assert!(
            vals.iter().all(|&v| v <= 2100),
            "no bin and no delta is negative or over-large: {vals:?}"
        );
    }

    #[test]
    fn repeated_short_fires_show_periodic_bumps() {
        // A card firing a short 29 ms fire each cycle, with
        // a busy sample then an idle sample per cycle, draws periodic bumps — alternating
        // non-zero and zero bins — while an idle card stays flat 0.
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("tick", "manual", false),
                CardModel::seed("idle", "manual", false),
            ],
        );
        let start = m.started;
        for i in 0..3 {
            let base = start + Duration::from_secs(2 * i);
            m.apply(
                ServiceEvent::FireStarted {
                    service: "tick".into(),
                },
                base,
            );
            m.apply(
                ServiceEvent::FireOk {
                    service: "tick".into(),
                    elapsed: Duration::from_millis(29),
                },
                base, // start + complete in one window
            );
            m.sample_activity(base + Duration::from_secs(1)); // captures the 29 ms fire
            m.sample_activity(base + Duration::from_secs(2)); // an idle window ⇒ 0
        }
        let tick: Vec<u32> = card(&m, "tick").ring.iter().copied().collect();
        assert_eq!(
            tick,
            vec![29, 0, 29, 0, 29, 0],
            "each fired interval bumps the chart, idle intervals drop to 0: {tick:?}"
        );
        let distinct: std::collections::HashSet<u32> = tick.iter().copied().collect();
        assert!(
            distinct.len() >= 2 && tick.iter().any(|&v| v > 0),
            "the ring is not flat — it has a bump per fired interval: {tick:?}"
        );
        // The contrast: a never-fired card's ring is a flat 0 baseline.
        let idle: Vec<u32> = card(&m, "idle").ring.iter().copied().collect();
        assert!(
            idle.iter().all(|&v| v == 0),
            "the idle card stays flat 0: {idle:?}"
        );
    }

    #[test]
    fn badge_is_alive_gates_the_baseline() {
        // The single predicate `layout.rs` feeds to `sparkline`. The four
        // live/transitional states render a baseline; the terminal / not-running states
        // may render blank.
        for badge in [Badge::Starting, Badge::Idle, Badge::Busy, Badge::Stopping] {
            assert!(badge.is_alive(), "{badge:?} is alive");
        }
        for badge in [Badge::Stopped, Badge::Crashed] {
            assert!(!badge.is_alive(), "{badge:?} is not alive");
        }
    }

    #[test]
    fn badge_can_fire_only_when_idle() {
        // The shared predicate the `[t] trigger` footer hint and `fire_selected` both
        // read: a fire is live only on an armed, waiting (`Idle`) manual service. Every
        // other state — transitional, busy, or terminal — cannot fire.
        assert!(Badge::Idle.can_fire(), "an armed idle service can fire");
        for badge in [
            Badge::Starting,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            assert!(!badge.can_fire(), "{badge:?} cannot fire");
        }
    }

    #[test]
    fn an_init_fault_crashes_rather_than_staying_idle() {
        // An init fault now emits `service_crashed` (no `armed`, no fire): the card lands
        // in the terminal `crashed` alarm — visibly distinct from a healthy idle service.
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "init failed, skipping its work: boom".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Crashed);
        assert_ne!(c.badge, Badge::Idle);
    }

    fn five() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "manual", false),
                CardModel::seed("nightly_docs", "interval·1h", false),
                CardModel::seed("poll_inbox", "hourly·:15", false),
                CardModel::seed("standup_prep", "daily·09:00", false),
                CardModel::seed("rebuild_docs", "fswatch·docs/", false),
            ],
        );
        // Stamp a real group so the seed renders as one `📜 afkd.conf` header over its five
        // members (the shape the selection/filter suite indexes over). A bare
        // `CardModel::seed` leaves `group` empty, which now means the top level (`group
        // none`) — a top-level row has no header, so leaving it empty would drop the row-0
        // header this suite's index math assumes. Production cards always carry a group; an
        // unstamped seed is a test artifact.
        for card in &mut m.cards {
            card.group = "afkd.conf".to_string();
        }
        // Groups default to collapsed (ADR-0066); this legacy suite indexes over the five
        // visible members, so expand the group and pin the selection to row 1 (the first
        // member). Production boot lands on the row-0 header instead — proven by
        // `boot_selection_lands_on_the_first_group_header`, not here.
        m.ui.set_collapsed("afkd.conf".to_string(), false);
        m.ui.selected = 1;
        m
    }

    /// Three services across two groups, seeded **out** of group order — `s1`/`s2` in
    /// `web.conf`, `s3` in `workers.conf`, config order `s1, s3, s2` — so the bucketing's
    /// first-member ordering is actually exercised (ADR-0066).
    fn grouped() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("s1", "manual", false),
                CardModel::seed("s3", "manual", false),
                CardModel::seed("s2", "manual", false),
            ],
        );
        m.cards[0].group = "web.conf".to_string();
        m.cards[1].group = "workers.conf".to_string();
        m.cards[2].group = "web.conf".to_string();
        // Groups default to collapsed (ADR-0066); the bucketing/rollup/collapse suite reads
        // members and drives explicit collapses from an expanded start, so expand both here.
        // Collapse-default behaviour is covered by its own fresh seeds.
        m.ui.set_collapsed("web.conf".to_string(), false);
        m.ui.set_collapsed("workers.conf".to_string(), false);
        m
    }

    #[test]
    fn visible_rows_bucket_groups_in_first_member_order_with_last_flags() {
        // Groups appear in first-member config order (web before workers), members keep
        // config order within a group, and the final visible member carries `last`.
        let m = grouped();
        let rows = m.visible_rows();
        match rows.as_slice() {
            [VisibleRow::Group {
                name: "web.conf",
                members: 2,
                collapsed: false,
            }, VisibleRow::Service {
                card: s1,
                last: false,
                top_level: false,
            }, VisibleRow::Service {
                card: s2,
                last: true,
                top_level: false,
            }, VisibleRow::Group {
                name: "workers.conf",
                members: 1,
                collapsed: false,
            }, VisibleRow::Service {
                card: s3,
                last: true,
                top_level: false,
            }] => {
                assert_eq!(s1.name, "s1");
                assert_eq!(s2.name, "s2");
                assert_eq!(s3.name, "s3");
            }
            other => panic!("unexpected tree shape: {other:?}"),
        }
    }

    #[test]
    fn empty_group_cards_render_as_top_level_rows() {
        // ADR-0066 amendment: a card with an empty group (`group none`) is a top-level peer
        // row — a bare `VisibleRow::Service { top_level: true }` with NO header above it, and
        // no synthetic `(ungrouped)` group anywhere in the tree.
        let mut m = grouped();
        m.cards.push(CardModel::seed("loose", "manual", false)); // group == "" (top level)
        let rows = m.visible_rows();
        match rows.last() {
            Some(VisibleRow::Service {
                card,
                top_level: true,
                ..
            }) => assert_eq!(card.name, "loose"),
            other => panic!("the top-level card is not last: {other:?}"),
        }
        // Only the two real groups appear as headers; no empty-keyed bucket survives.
        let groups: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                VisibleRow::Group { name, .. } => Some(*name),
                VisibleRow::Service { .. } => None,
            })
            .collect();
        assert_eq!(groups, ["web.conf", "workers.conf"]);
    }

    #[test]
    fn top_level_row_sits_between_two_group_headers_in_config_order() {
        // ADR-0066 amendment: a `group none` service takes its own first-appearance slot, so
        // one written BETWEEN two grouped services lands between their headers — not hoisted
        // to the top or sunk to the bottom.
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("a", "manual", false),
                CardModel::seed("loose", "manual", false),
                CardModel::seed("b", "manual", false),
            ],
        );
        m.cards[0].group = "A".to_string();
        m.cards[1].group = String::new(); // top level, written second
        m.cards[2].group = "B".to_string();
        // Expand both groups so members render (groups default collapsed — ADR-0066).
        m.ui.set_collapsed("A".to_string(), false);
        m.ui.set_collapsed("B".to_string(), false);
        m.select_initial();
        let rows = m.visible_rows();
        // Header A, its member a, the top-level loose, header B, its member b.
        match rows.as_slice() {
            [VisibleRow::Group { name: "A", .. }, VisibleRow::Service { card: a, .. }, VisibleRow::Service {
                card: loose,
                top_level: true,
                ..
            }, VisibleRow::Group { name: "B", .. }, VisibleRow::Service { card: b, .. }] => {
                assert_eq!(a.name, "a");
                assert_eq!(loose.name, "loose");
                assert_eq!(b.name, "b");
            }
            other => panic!("unexpected tree shape: {other:?}"),
        }
    }

    #[test]
    fn collapse_keys_are_inert_on_a_top_level_row() {
        // ADR-0066 amendment: a top-level row has no parent group to fold — `enter`/`h`/`←`
        // on it are no-ops and never touch the collapse set (nor fold the group above it).
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("a", "manual", false),
                CardModel::seed("loose", "manual", false),
            ],
        );
        m.cards[0].group = "A".to_string();
        m.cards[1].group = String::new(); // top level
                                          // Expand A so the layout is `[A, a, loose]` and the top-level row sits at row 2
                                          // (groups default collapsed — ADR-0066).
        m.ui.set_collapsed("A".to_string(), false);
        // Select the top-level row (header A row 0, member a row 1, loose row 2).
        m.ui.select_to(2);
        assert!(matches!(
            m.visible_rows()[2],
            VisibleRow::Service {
                top_level: true,
                ..
            }
        ));
        for intent in [UiIntent::ToggleCollapse, UiIntent::GroupCollapse] {
            m.apply_intent(intent);
        }
        assert!(
            !m.ui.is_collapsed("A"),
            "a top-level row's collapse keys must never fold the group above it"
        );
        // The selection stayed on the top-level row (no jump to header A).
        assert_eq!(m.selected_index(), 2);
    }

    #[test]
    fn group_rollup_any_crashed_is_independent_of_collapse() {
        // A crashed member turns `any_crashed`; an all-healthy group does not. The
        // rollup filters by group (not row visibility), so the crash survives a collapse.
        let mut m = grouped(); // s1/s2 in web.conf, s3 in workers.conf
        m.cards[0].badge = Badge::Crashed; // s1
        m.cards[2].badge = Badge::Idle; // s2
        m.cards[1].badge = Badge::Busy; // s3 (workers.conf)
        assert!(m.group_rollup("web.conf").any_crashed);
        assert!(!m.group_rollup("workers.conf").any_crashed);
        // Collapsing web.conf hides its member rows but does not change the rollup.
        m.apply_intent(UiIntent::SelectFirst); // web.conf header
        m.apply_intent(UiIntent::ToggleCollapse);
        assert!(
            m.group_rollup("web.conf").any_crashed,
            "a crash survives a collapse",
        );
    }

    #[test]
    fn group_rollup_sums_runs_and_fails_over_members() {
        let mut m = grouped();
        for c in &mut m.cards {
            c.group = "lunchbox.conf".to_string();
        }
        m.cards[0].fires = 12;
        m.cards[0].fail = 0;
        m.cards[1].fires = 142;
        m.cards[1].fail = 4;
        m.cards[2].fires = 3;
        m.cards[2].fail = 3;
        let r = m.group_rollup("lunchbox.conf");
        assert_eq!(r.runs, 157);
        assert_eq!(r.fails, 7);
    }

    #[test]
    fn group_rollup_oldest_in_flight_is_the_longest_running_member() {
        let mut m = grouped(); // s1/s2 in web.conf
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(30);
        m.cards[0].in_flight_since = Some(t1); // s1 started later
        m.cards[2].in_flight_since = Some(t0); // s2 started earlier (longest-running)
        assert_eq!(m.group_rollup("web.conf").oldest_in_flight_since, Some(t0));
        // workers.conf has no in-flight member.
        assert_eq!(m.group_rollup("workers.conf").oldest_in_flight_since, None);
    }

    #[test]
    fn selection_walks_group_rows() {
        // SelectDown steps across the whole flattened set (group→service→…); a group
        // row yields `selected_card() == None`.
        let mut m = grouped(); // [G web, s1, s2, G workers, s3]
        m.apply_intent(UiIntent::SelectFirst);
        assert_eq!(m.selected_index(), 0);
        assert!(m.selected_card().is_none(), "row 0 is the web.conf header");
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "s1");
    }

    #[test]
    fn selected_targets_is_the_card_for_a_service_and_every_member_for_a_group() {
        // ADR-0064: the operator-key target set — one card on a service row, every member
        // (by name, config order) on a group header, and empty on an empty model.
        let mut m = grouped(); // [G web, s1, s2, G workers, s3]
        m.apply_intent(UiIntent::SelectFirst);
        let names: Vec<&str> = m
            .selected_targets()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["s1", "s2"],
            "the web.conf header targets both members"
        );
        m.apply_intent(UiIntent::SelectDown); // onto s1, a service row
        let names: Vec<&str> = m
            .selected_targets()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["s1"], "a service row targets just its card");
        let empty = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        assert!(empty.selected_targets().is_empty());
    }

    #[test]
    fn group_row_log_and_info_toggles_are_inert() {
        // ADR-0064 (the `o`/`i` AC, reframed to the current bindings): with a group header
        // selected `selected_card()` is `None`, so `LogToggle`/`InfoToggle` no-op — the view
        // stays `List` rather than opening a neighbouring card's log/info.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst); // web.conf header
        assert!(m.selected_card().is_none());
        m.apply_intent(UiIntent::LogToggle);
        assert_eq!(*m.ui.view(), ViewMode::List, "o is inert on a group");
        m.apply_intent(UiIntent::InfoToggle);
        assert_eq!(*m.ui.view(), ViewMode::List, "i is inert on a group");
    }

    #[test]
    fn collapse_hides_members_but_keeps_the_group_row() {
        // Collapsing a selected group drops its service rows but keeps its own row
        // (now marked collapsed); toggling again restores the members.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst); // the web.conf header
        m.apply_intent(UiIntent::ToggleCollapse);
        let rows = m.visible_rows();
        assert!(
            matches!(
                rows.first(),
                Some(VisibleRow::Group {
                    name: "web.conf",
                    collapsed: true,
                    ..
                })
            ),
            "the header stays, now collapsed",
        );
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.group == "web.conf")),
            "web.conf's members are hidden",
        );
        // workers.conf is untouched — its member is still visible.
        assert!(rows
            .iter()
            .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "s3")));
        // Toggle back: the members return.
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(m.visible_rows().len(), 5);
    }

    #[test]
    fn toggle_collapse_is_a_no_op_on_a_service_row() {
        // Decision-3: the collapse intent only acts on a group row. Selecting a service and
        // pressing it leaves the tree unchanged.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1, a service row
        assert_eq!(m.selected_card().unwrap().name, "s1");
        let before = m.visible_rows().len();
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(m.visible_rows().len(), before, "no group toggled");
    }

    #[test]
    fn collapse_from_a_service_row_folds_the_parent_and_selects_it() {
        // AC: `h` on a service row folds its parent group and moves the selection onto the
        // group row. Select s1 (web.conf's first member), collapse → web.conf is hidden and
        // the selection now sits on the web.conf group header (`selected_card()` is `None`).
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1, a service row under web.conf
        assert_eq!(m.selected_card().unwrap().name, "s1");
        m.apply_intent(UiIntent::GroupCollapse);
        assert!(
            m.selected_card().is_none(),
            "the selection followed to the group header",
        );
        let rows = m.visible_rows();
        assert!(
            matches!(
                rows.get(m.selected_index()),
                Some(VisibleRow::Group {
                    name: "web.conf",
                    collapsed: true,
                    ..
                })
            ),
            "selection sits on the collapsed web.conf header",
        );
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.group == "web.conf")),
            "web.conf's members are hidden",
        );
    }

    #[test]
    fn expand_from_a_service_row_selects_the_parent_group() {
        // Decision-3: `l` on a service row is not a silent no-op — it moves the selection to
        // the (already-expanded) parent header and leaves it expanded.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1, a service row under web.conf
        m.apply_intent(UiIntent::GroupExpand);
        assert!(m.selected_card().is_none(), "selection is on the header");
        assert!(
            matches!(
                m.visible_rows().get(m.selected_index()),
                Some(VisibleRow::Group {
                    name: "web.conf",
                    collapsed: false,
                    ..
                })
            ),
            "web.conf stays expanded, the selection now on its header",
        );
    }

    #[test]
    fn directional_keys_on_a_group_row_collapse_and_expand() {
        // AC: `h`/`←` collapse and `l`/`→` expand a selected group row, each idempotent on
        // repeat (unlike the enter/space toggle).
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst); // web.conf header
        m.apply_intent(UiIntent::GroupCollapse);
        assert!(m.ui.is_collapsed("web.conf"), "collapsed");
        m.apply_intent(UiIntent::GroupCollapse);
        assert!(
            m.ui.is_collapsed("web.conf"),
            "still collapsed (idempotent)"
        );
        m.apply_intent(UiIntent::GroupExpand);
        assert!(!m.ui.is_collapsed("web.conf"), "expanded");
        m.apply_intent(UiIntent::GroupExpand);
        assert!(
            !m.ui.is_collapsed("web.conf"),
            "still expanded (idempotent)"
        );
    }

    #[test]
    fn collapsed_group_never_mis_resolves_the_selected_card() {
        // With a group collapsed, for EVERY selection index
        // `selected_card()` is either `None` (a group row) or exactly the card at that
        // visible row — never a neighbour shifted by the hidden members.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::ToggleCollapse); // collapse web.conf
                                                  // Snapshot the expected per-row card (owned, ending the borrow of `m`) so the loop
                                                  // can drive the raw selection.
        let expected: Vec<Option<String>> = m
            .visible_rows()
            .iter()
            .map(|r| match r {
                VisibleRow::Group { .. } => None,
                VisibleRow::Service { card, .. } => Some(card.name.clone()),
            })
            .collect();
        for (i, want) in expected.iter().enumerate() {
            m.ui.selected = i;
            assert_eq!(
                m.selected_card().map(|c| c.name.clone()),
                *want,
                "row {i} must resolve to its own card (or none for a group)",
            );
        }
    }

    /// A fresh grouped seed with the production collapse default (no fixture re-expand),
    /// so its groups render collapsed and boot lands on the leading header.
    fn collapsed_grouped() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("s1", "manual", false),
                CardModel::seed("s2", "manual", false),
                CardModel::seed("s3", "manual", false),
            ],
        );
        m.cards[0].group = "web.conf".to_string();
        m.cards[1].group = "web.conf".to_string();
        m.cards[2].group = "workers.conf".to_string();
        m.select_initial();
        m
    }

    #[test]
    fn boot_selection_lands_on_the_first_group_header() {
        // With groups collapsed by default the members are hidden, so boot lands on
        // row 0 — the leading group header — not a member. The header is actionable: a
        // group hotkey (`ToggleCollapse`) expands it and reveals its members.
        let mut m = collapsed_grouped();
        assert_eq!(m.selected_index(), 0);
        assert!(
            matches!(m.visible_rows()[0], VisibleRow::Group { .. }),
            "row 0 is a group header",
        );
        assert!(
            m.selected_card().is_none(),
            "a group header resolves to no card",
        );
        // The header is actionable — a group hotkey expands it and its members appear.
        m.apply_intent(UiIntent::ToggleCollapse);
        assert!(!m.ui.is_collapsed("web.conf"), "the header expanded");
        assert!(
            m.visible_rows()
                .iter()
                .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "s1")),
            "its members now render",
        );
    }

    #[test]
    fn groups_open_collapsed_by_default() {
        // A freshly seeded dashboard renders every group collapsed — only the group
        // headers (and any top-level `group none` row) appear, no grouped member. Drift 1:
        // there is no synthetic ungrouped bucket; a `group none` service is a visible
        // top-level row.
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("s1", "manual", false),
                CardModel::seed("s2", "manual", false),
                CardModel::seed("loose", "manual", false),
                CardModel::seed("s3", "manual", false),
            ],
        );
        m.cards[0].group = "web.conf".to_string();
        m.cards[1].group = "web.conf".to_string();
        m.cards[2].group = String::new(); // group none — a top-level row
        m.cards[3].group = "workers.conf".to_string();
        m.select_initial();
        let rows = m.visible_rows();
        match rows.as_slice() {
            [VisibleRow::Group {
                name: "web.conf",
                collapsed: true,
                ..
            }, VisibleRow::Service {
                card,
                top_level: true,
                ..
            }, VisibleRow::Group {
                name: "workers.conf",
                collapsed: true,
                ..
            }] => assert_eq!(card.name, "loose"),
            other => panic!("expected two collapsed headers around a top-level row: {other:?}"),
        }
    }

    #[test]
    fn an_expanded_group_survives_a_reload() {
        // A group the user expanded stays expanded across a reload
        // fold (an `Added`, not a reconnect reseed — a reseed builds a fresh `UiState` and
        // is out of this change's model-only scope). Expand web.conf, fold a new service in a
        // new group, and assert web.conf is still expanded with its member visible.
        let mut m = collapsed_grouped();
        m.apply_intent(UiIntent::SelectFirst); // web.conf header
        m.apply_intent(UiIntent::ToggleCollapse); // expand it
        assert!(m
            .visible_rows()
            .iter()
            .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "s1")));
        m.apply(
            ServiceEvent::Added {
                service: "s4".into(),
                trigger_label: "manual".into(),
                trigger_detail: String::new(),
                confined: false,
                group: "new.conf".into(),
                icon: String::new(),
            },
            Instant::now(),
        );
        assert!(
            !m.ui.is_collapsed("web.conf"),
            "the expand survived the fold"
        );
        assert!(
            m.visible_rows()
                .iter()
                .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "s1")),
            "web.conf's member is still visible",
        );
    }

    #[test]
    fn a_reload_added_group_is_collapsed() {
        // A reload that adds a service in a brand-new group leaves that group
        // collapsed — it is simply absent from the expanded set, so no fold-time handling
        // is needed.
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("s1", "manual", false)],
        );
        m.cards[0].group = "web.conf".to_string();
        m.select_initial();
        m.apply(
            ServiceEvent::Added {
                service: "s2".into(),
                trigger_label: "manual".into(),
                trigger_detail: String::new(),
                confined: false,
                group: "new.conf".into(),
                icon: String::new(),
            },
            Instant::now(),
        );
        let rows = m.visible_rows();
        assert!(
            rows.iter().any(|r| matches!(
                r,
                VisibleRow::Group {
                    name: "new.conf",
                    collapsed: true,
                    ..
                }
            )),
            "the reload-added group renders collapsed",
        );
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, VisibleRow::Service { card, .. } if card.name == "s2")),
            "its member is hidden",
        );
    }

    #[test]
    fn down_moves_and_clamps_at_the_bottom() {
        let mut m = five();
        for _ in 0..4 {
            m.apply_intent(UiIntent::SelectDown);
        }
        assert_eq!(m.selected_card().unwrap().name, "rebuild_docs");
        // One more is a no-op (no wrap).
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "rebuild_docs");
    }

    #[test]
    fn up_moves_and_clamps_at_the_top() {
        let mut m = five();
        m.apply_intent(UiIntent::SelectDown);
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "poll_inbox");
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_card().unwrap().name, "nightly_docs");
        // Up past the first service lands on the leading group header (row 0), then stays
        // there (no wrap) — a group row, so `selected_card()` is `None`.
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_card().unwrap().name, "deploy_stage");
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_index(), 0);
        assert!(m.selected_card().is_none(), "row 0 is the group header");
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_index(), 0);
    }

    #[test]
    fn selection_clamps_when_the_set_shrinks_and_survives_growth() {
        let mut m = five();
        m.apply_intent(UiIntent::SelectLast); // rebuild_docs, the last row
        assert_eq!(m.selected_card().unwrap().name, "rebuild_docs");
        // Shrink: drop to two cards → three rows (header + two services); selection clamps
        // to the last visible row (idx 2).
        m.cards.truncate(2);
        assert_eq!(m.selected_index(), 2);
        assert_eq!(m.selected_card().unwrap().name, "nightly_docs");
        // The raw index is preserved, so re-growing restores the deeper selection.
        let restored = five();
        m.cards = restored.cards;
        assert_eq!(m.selected_card().unwrap().name, "rebuild_docs");
    }

    #[test]
    fn selection_survives_an_event_fold() {
        let mut m = five();
        m.apply_intent(UiIntent::SelectLast); // rebuild_docs (row 5)
        m.apply_intent(UiIntent::SelectUp); // standup_prep (row 4)
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        // Folding an event does not disturb the selection.
        assert_eq!(m.selected_card().unwrap().name, "standup_prep");
    }

    #[test]
    fn filter_substring_match_is_case_insensitive() {
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "DOC".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        let names: Vec<_> = m.visible_cards().map(|c| c.name.clone()).collect();
        assert_eq!(names, vec!["nightly_docs", "rebuild_docs"]);
    }

    #[test]
    fn filter_renumbers_and_clamps_the_selection() {
        let mut m = five();
        m.apply_intent(UiIntent::SelectLast); // rebuild_docs in the full list
        m.apply_intent(UiIntent::FilterBegin);
        for c in "poll".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        // Only one match remains → selection clamps onto it.
        assert_eq!(m.visible_cards().count(), 1);
        let names: Vec<_> = m.visible_cards().map(|c| c.name.clone()).collect();
        assert_eq!(names, vec!["poll_inbox"]);
        assert_eq!(m.selected_card().unwrap().name, "poll_inbox");
        // The one visible service sits at row 1, under the `afkd.conf` header.
        assert_eq!(m.selected_index(), 1);
    }

    #[test]
    fn esc_clears_the_filter() {
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert_eq!(m.visible_cards().count(), 2);
        m.apply_intent(UiIntent::FilterClear);
        assert_eq!(m.ui.filter(), &Filter::Off);
        assert_eq!(m.visible_cards().count(), 5);
    }

    #[test]
    fn confirm_keeps_filtering_but_leaves_typing() {
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert!(m.is_filter_typing());
        m.apply_intent(UiIntent::FilterConfirm);
        // Still filtered (Active), but no longer typing.
        assert!(!m.is_filter_typing());
        assert_eq!(m.ui.filter(), &Filter::Active("doc".to_string()));
        assert_eq!(m.visible_cards().count(), 2);
    }

    #[test]
    fn confirm_an_empty_needle_turns_the_filter_off() {
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        m.apply_intent(UiIntent::FilterConfirm);
        assert_eq!(m.ui.filter(), &Filter::Off);
        assert_eq!(m.visible_cards().count(), 5);
    }

    #[test]
    fn confirm_is_a_no_op_when_not_typing() {
        // Confirm only transitions a `Typing` filter; from `Off` or `Active` it is inert
        // (the shell only routes a confirm while typing, but the state machine stays total).
        let mut m = five();
        m.apply_intent(UiIntent::FilterConfirm);
        assert_eq!(m.ui.filter(), &Filter::Off, "confirm from Off stays Off");
        m.apply_intent(UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm); // Typing → Active
        m.apply_intent(UiIntent::FilterConfirm); // Active → (no-op) Active
        assert_eq!(m.ui.filter(), &Filter::Active("doc".to_string()));
    }

    #[test]
    fn selection_ops_clamp_to_zero_on_an_empty_visible_set() {
        // A filter matching nothing leaves zero visible rows; every select op must clamp to
        // `0` without panicking or indexing out of range (the empty-set boundary arms of
        // `clamped_selected` and `select_down`).
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        assert_eq!(m.visible_count(), 0, "nothing matches the needle");
        m.apply_intent(UiIntent::SelectDown);
        m.apply_intent(UiIntent::SelectUp);
        m.apply_intent(UiIntent::SelectLast);
        assert_eq!(
            m.selected_index(),
            0,
            "selection clamps to 0 on an empty set"
        );
        assert!(m.selected_card().is_none(), "no card is selectable");
    }

    #[test]
    fn selected_exposes_the_raw_unclamped_index() {
        // The raw `selected()` accessor tracks the moves directly (the render-safe read is
        // `selected_index`, which clamps to the visible set). Boot selects the first service
        // row (row 1, after the leading `afkd.conf` header, ADR-0066), so two downs land
        // on row 3.
        let mut m = five();
        m.apply_intent(UiIntent::SelectDown);
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.ui.selected(), 3);
    }

    #[test]
    fn push_and_pop_are_inert_when_not_typing() {
        let mut m = five();
        // Active (not typing): push/pop must not edit the needle.
        m.apply_intent(UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        m.apply_intent(UiIntent::FilterPush('x'));
        m.apply_intent(UiIntent::FilterPop);
        assert_eq!(m.ui.filter(), &Filter::Active("doc".to_string()));
    }

    #[test]
    fn backspace_edits_the_filter() {
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "docs".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert_eq!(m.visible_cards().count(), 2);
        m.apply_intent(UiIntent::FilterPop); // "doc" still matches both
        assert_eq!(m.ui.filter(), &Filter::Typing("doc".to_string()));
        assert_eq!(m.visible_cards().count(), 2);
    }

    #[test]
    fn begin_filter_sets_an_empty_filter_showing_everything() {
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        assert_eq!(m.ui.filter(), &Filter::Typing(String::new()));
        assert!(m.is_filter_typing());
        assert_eq!(m.visible_cards().count(), 5);
    }

    #[test]
    fn reopening_the_filter_after_clear_yields_the_identical_visible_set() {
        // The pure invariant behind "the filter shown with `/` is empty on first open": a
        // first open and an open-after-clear present the SAME visible set. There is no
        // hidden first-run state a later open would populate differently.
        let mut m = five();
        let full: Vec<_> = m.visible_cards().map(|c| c.name.clone()).collect();

        // First open: an empty needle shows everything.
        m.apply_intent(UiIntent::FilterBegin);
        let first_count = m.visible_cards().count();
        let first_names: Vec<_> = m.visible_cards().map(|c| c.name.clone()).collect();
        assert_eq!(first_count, 5);
        assert_eq!(first_names, full);

        // Esc then reopen: the snapshots are unchanged and still the full set.
        m.apply_intent(UiIntent::FilterClear);
        m.apply_intent(UiIntent::FilterBegin);
        assert_eq!(m.visible_cards().count(), first_count);
        assert_eq!(
            m.visible_cards()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>(),
            first_names
        );
    }

    #[test]
    fn reopening_after_a_nonmatching_filter_shows_everything_again() {
        // The `Esc`-workaround edge: after typing a needle that matches nothing, `Esc`
        // clears the filter and reopening with `/` shows the full set again (empty needle),
        // not a stale empty list.
        let mut m = five();
        let full: Vec<_> = m.visible_cards().map(|c| c.name.clone()).collect();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        // Nothing matches → no service rows and no group header either, so zero rows.
        assert_eq!(m.visible_count(), 0);
        m.apply_intent(UiIntent::FilterClear);
        m.apply_intent(UiIntent::FilterBegin);
        assert_eq!(m.visible_cards().count(), 5);
        assert_eq!(
            m.visible_cards()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>(),
            full
        );
    }

    #[test]
    fn visible_count_counts_rows_group_headers_included() {
        // `visible_count()` is the selection domain — the flattened tree rows, not the
        // service count (ADR-0066). The `five()` seed stamps one `afkd.conf` group, so it
        // renders one leading header: five services + one header = six rows.
        let mut m = five();
        assert_eq!(m.visible_count(), m.visible_rows().len());
        assert_eq!(m.visible_count(), m.visible_cards().count() + 1);
        assert_eq!(m.visible_count(), 6);
        m.apply_intent(UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        // Two matches under the header → three rows.
        assert_eq!(m.visible_count(), m.visible_rows().len());
        assert_eq!(m.visible_count(), 3);
    }

    /// Drive a needle into `m` by beginning a filter and pushing each char (the shell's
    /// keystroke path). Leaves the filter `Typing(needle)`.
    fn type_needle(m: &mut DashboardModel, needle: &str) {
        m.apply_intent(UiIntent::FilterBegin);
        for c in needle.chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
    }

    #[test]
    fn filter_on_group_name_shows_all_members() {
        // ADR-0064 decision 1: a group-name match ("web" hits `web.conf`, not any service
        // name) shows the group header and every member; the other group is gone.
        let mut m = grouped();
        type_needle(&mut m, "web");
        match m.visible_rows().as_slice() {
            [VisibleRow::Group {
                name: "web.conf",
                members: 2,
                collapsed: false,
            }, VisibleRow::Service { card: s1, .. }, VisibleRow::Service { card: s2, .. }] => {
                assert_eq!(s1.name, "s1");
                assert_eq!(s2.name, "s2");
            }
            other => panic!("unexpected tree shape: {other:?}"),
        }
    }

    #[test]
    fn filter_on_service_name_keeps_its_group_header() {
        // ADR-0064 decision 2: a service-name match ("s3") shows that service under its own
        // group header — never an orphaned indented row — with the other group gone.
        let mut m = grouped();
        type_needle(&mut m, "s3");
        match m.visible_rows().as_slice() {
            [VisibleRow::Group {
                name: "workers.conf",
                members: 1,
                collapsed: false,
            }, VisibleRow::Service {
                card,
                last: true,
                top_level: false,
            }] => {
                assert_eq!(card.name, "s3");
            }
            other => panic!("unexpected tree shape: {other:?}"),
        }
    }

    #[test]
    fn filter_force_expands_a_collapsed_group() {
        // ADR-0064 decision 3: a match inside a collapsed group force-expands it for display,
        // showing only the matching member (`s1`, not `s2`); the header reads `collapsed:
        // false` and the persistent collapse set is untouched.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst); // web.conf header
        m.apply_intent(UiIntent::ToggleCollapse); // collapse web.conf
        assert!(m.ui.is_collapsed("web.conf"));
        type_needle(&mut m, "s1");
        match m.visible_rows().as_slice() {
            [VisibleRow::Group {
                name: "web.conf",
                members: 1,
                collapsed: false,
            }, VisibleRow::Service {
                card,
                last: true,
                top_level: false,
            }] => {
                assert_eq!(card.name, "s1");
            }
            other => panic!("unexpected tree shape: {other:?}"),
        }
        // The override is display-only: the collapse set still holds web.conf.
        assert!(m.ui.is_collapsed("web.conf"), "collapse set is not mutated");
    }

    #[test]
    fn clearing_the_filter_restores_the_collapse_state() {
        // ADR-0064 decision 3: clearing a filter that force-expanded a group returns it to
        // collapsed — the filter was a transient overlay, it did not rewrite the tree.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::ToggleCollapse); // collapse web.conf
        type_needle(&mut m, "s1"); // force-expands web.conf for display
        assert!(matches!(
            m.visible_rows().first(),
            Some(VisibleRow::Group {
                name: "web.conf",
                collapsed: false,
                ..
            })
        ));
        m.apply_intent(UiIntent::FilterClear);
        assert!(m.ui.is_collapsed("web.conf"), "still collapsed after clear");
        // The header is back, its member hidden.
        match m.visible_rows().as_slice() {
            [VisibleRow::Group {
                name: "web.conf",
                members: 2,
                collapsed: true,
            }, VisibleRow::Group {
                name: "workers.conf",
                ..
            }, VisibleRow::Service { .. }] => {}
            other => panic!("unexpected tree shape: {other:?}"),
        }
    }

    #[test]
    fn empty_needle_respects_the_collapse_state() {
        // The empty-needle decision: pressing `/` (empty `Typing("")`) is "not searching
        // yet", not a match — it must not force-expand a collapsed group.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::ToggleCollapse); // collapse web.conf
        m.apply_intent(UiIntent::FilterBegin); // empty needle
        assert!(m.ui.is_collapsed("web.conf"));
        assert!(
            matches!(
                m.visible_rows().first(),
                Some(VisibleRow::Group {
                    name: "web.conf",
                    collapsed: true,
                    ..
                })
            ),
            "an empty needle leaves web.conf collapsed",
        );
    }

    #[test]
    fn filter_matching_nothing_yields_no_rows() {
        // ADR-0064 decision 5: a needle matching neither a service nor a group name drops
        // every row, header included.
        let mut m = grouped();
        type_needle(&mut m, "zzz");
        assert_eq!(m.visible_count(), 0);
        assert!(m.visible_rows().is_empty());
    }

    #[test]
    fn filter_shrink_never_selects_a_phantom_row() {
        // The selection invariant under a tree: a needle that removes the rows below the
        // cursor clamps `selected_index` back into the visible set and `selected_card`
        // resolves to a currently-visible card, never a stale/phantom row.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectLast); // s3 (workers.conf), the last row
        assert_eq!(m.selected_card().unwrap().name, "s3");
        type_needle(&mut m, "web"); // 3 rows: web.conf header, s1, s2
        assert!(m.selected_index() < m.visible_count());
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("s2".to_string()),
            "the clamp lands on a visible card, not the vanished s3",
        );
    }

    #[test]
    fn group_and_member_match_lists_the_member_once() {
        // ADR-0064 decision 4: a group whose name AND a member both match the needle lists
        // that member exactly once (the `OR` predicate cannot double-count).
        let mut m = grouped();
        m.cards[0].name = "webby".to_string(); // s1 → "webby", now matches "web" by name too
        type_needle(&mut m, "web");
        let webby = m.visible_cards().filter(|c| c.name == "webby").count();
        assert_eq!(webby, 1, "the doubly-matching member appears once");
    }

    #[test]
    fn selected_index_clamps_to_the_visible_set() {
        let mut m = five();
        m.apply_intent(UiIntent::SelectLast); // rebuild_docs → row 5 (row 0 is the header)
        assert_eq!(m.selected_index(), 5);
        // Filter to a single match → two rows (header + poll_inbox); the clamp pins
        // selected_index onto the service row.
        m.apply_intent(UiIntent::FilterBegin);
        for c in "poll".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert_eq!(m.visible_cards().count(), 1);
        assert_eq!(m.selected_index(), 1);
        assert_eq!(m.selected_card().unwrap().name, "poll_inbox");
    }

    // ---- ADR-0027 log view: view-mode toggle + scroll/follow -----------------

    use crate::logsink::LogLine;
    use afkd_engine::log::LogStream;
    use afkd_engine::logclock::StampTime;

    /// A fixed capture time — the scroll/eviction tests are date-agnostic (same-day,
    /// so no synthesized marker perturbs the physical-row count), so one instant serves
    /// every test line.
    fn stamp() -> StampTime {
        StampTime {
            year: 2026,
            month: 6,
            day: 26,
            hour: 12,
            minute: 0,
            second: 0,
            millis: 0,
        }
    }

    /// A stdout [`LogLine`] carrying `text` for `service` at the fixed [`stamp`].
    fn log_line(service: &str, text: &str) -> LogLine {
        LogLine {
            service: service.into(),
            stream: LogStream::Stdout,
            stamp: stamp(),
            line: text.into(),
            node: None,
        }
    }

    /// A model with `n` log lines pushed to the selected service, then the log opened
    /// with a stamped viewport and a wide content width (so each line is one unwrapped
    /// physical row, keeping the scroll math one-row-per-line for these tests).
    fn opened_log(lines: usize, viewport: usize) -> DashboardModel {
        let mut m = five();
        for i in 0..lines {
            m.apply_log(log_line("deploy_stage", &format!("line {i}")));
        }
        m.set_log_viewport(viewport);
        m.set_log_content_width(80);
        m.apply_intent(UiIntent::LogToggle);
        m
    }

    #[test]
    fn o_toggles_into_and_out_of_the_log_view_for_the_selected_service() {
        // ADR-0066 moved the log key off `l` onto `o`; the intent is key-agnostic, so this
        // drives `LogToggle` directly.
        let mut m = five(); // selection on row 0 = deploy_stage
        assert!(!m.is_log_view());
        m.apply_intent(UiIntent::LogToggle);
        assert!(m.is_log_view());
        assert_eq!(m.ui.view().log_service(), Some("deploy_stage"));
        // `o` again toggles back to the list.
        m.apply_intent(UiIntent::LogToggle);
        assert!(!m.is_log_view());
    }

    #[test]
    fn esc_exits_the_log_view() {
        let mut m = five();
        m.apply_intent(UiIntent::LogToggle);
        assert!(m.is_log_view());
        m.apply_intent(UiIntent::LogExit);
        assert!(!m.is_log_view());
    }

    #[test]
    fn opening_a_log_starts_following_at_the_bottom() {
        let m = opened_log(50, 10);
        assert!(m.ui.log_scroll().is_following());
        // Following pins the top to the last page: 50 - 10 = 40.
        assert_eq!(m.ui.log_scroll().top_line(50, 10), 40);
    }

    #[test]
    fn scrolling_up_disengages_follow_and_clamps_at_the_top() {
        let mut m = opened_log(50, 10);
        m.apply_intent(UiIntent::LogScrollUp);
        assert!(
            !m.ui.log_scroll().is_following(),
            "scroll-up disengages follow"
        );
        // Many ups clamp at the very top (offset 0).
        for _ in 0..100 {
            m.apply_intent(UiIntent::LogScrollUp);
        }
        assert_eq!(m.ui.log_scroll().top_line(50, 10), 0);
    }

    #[test]
    fn scrolling_down_to_the_bottom_reengages_follow() {
        let mut m = opened_log(50, 10);
        m.apply_intent(UiIntent::LogTop); // top, follow off
        assert!(!m.ui.log_scroll().is_following());
        for _ in 0..100 {
            m.apply_intent(UiIntent::LogScrollDown);
        }
        // Reaching the bottom re-engages tailing and clamps at max_top (40).
        assert!(m.ui.log_scroll().is_following());
        assert_eq!(m.ui.log_scroll().top_line(50, 10), 40);
    }

    #[test]
    fn on_evict_decrements_frozen_saturating_and_ignores_following() {
        // The frozen anchor follows the ring down one line per front-eviction so it keeps
        // naming the same content (ADR-0027).
        let mut s = LogScroll::Frozen { top: 5 };
        s.on_evict(2);
        assert_eq!(s, LogScroll::Frozen { top: 3 });
        // Past the front the anchor content is gone: saturate at 0 (the oldest surviving
        // line), never wrap.
        s.on_evict(10);
        assert_eq!(s, LogScroll::Frozen { top: 0 });
        // Following derives its top from the live count, so eviction must not touch it.
        let mut f = LogScroll::Following;
        f.on_evict(3);
        assert_eq!(f, LogScroll::Following);
    }

    #[test]
    fn eviction_on_a_background_service_leaves_the_anchor() {
        // The anchor is a single UI-level state fed by the *viewed* ring; a background
        // service evicting its own ring must never move it.
        let mut m = five(); // selection = deploy_stage (row 0)
                            // Small rings so a push evicts cheaply; fill both to capacity.
        m.cards[0].log = LogRing::new(8); // deploy_stage — the viewed service
        m.cards[1].log = LogRing::new(8); // nightly_docs — a background service
        for i in 0..8 {
            m.apply_log(log_line("deploy_stage", &format!("a{i}")));
            m.apply_log(log_line("nightly_docs", &format!("b{i}")));
        }
        m.set_log_viewport(4);
        // A wide content width so each same-day line is one unwrapped physical row — an
        // evicting push then follows the anchor down by exactly one row (ADR-0042).
        m.set_log_content_width(80);
        m.apply_intent(UiIntent::LogToggle); // view deploy_stage
        m.ui.log_scroll = LogScroll::Frozen { top: 3 };
        // An evicting push on a *different* service must not move the anchor.
        m.apply_log(log_line("nightly_docs", "b8"));
        assert_eq!(m.ui.log_scroll, LogScroll::Frozen { top: 3 });
        // Control: an evicting push on the *viewed* service does follow it down by one.
        m.apply_log(log_line("deploy_stage", "a8"));
        assert_eq!(m.ui.log_scroll, LogScroll::Frozen { top: 2 });
    }

    #[test]
    fn g_and_shift_g_jump_to_top_and_bottom() {
        let mut m = opened_log(50, 10);
        m.apply_intent(UiIntent::LogTop);
        assert!(!m.ui.log_scroll().is_following());
        assert_eq!(m.ui.log_scroll().top_line(50, 10), 0);
        m.apply_intent(UiIntent::LogBottom);
        assert!(m.ui.log_scroll().is_following());
        assert_eq!(m.ui.log_scroll().top_line(50, 10), 40);
    }

    #[test]
    fn f_toggles_follow_freezing_the_view_on_disengage() {
        let mut m = opened_log(50, 10);
        assert!(m.ui.log_scroll().is_following());
        m.apply_intent(UiIntent::LogFollowToggle);
        assert!(!m.ui.log_scroll().is_following());
        // Disengaging froze the effective top at the bottom (40), not 0.
        assert_eq!(m.ui.log_scroll().top_line(50, 10), 40);
        m.apply_intent(UiIntent::LogFollowToggle);
        assert!(m.ui.log_scroll().is_following());
    }

    #[test]
    fn log_intents_are_inert_in_the_list_view() {
        let mut m = five();
        // Not in the log view: scroll/follow intents do nothing (no panic, no state).
        let before = m.ui.log_scroll().clone();
        m.apply_intent(UiIntent::LogScrollUp);
        m.apply_intent(UiIntent::LogFollowToggle);
        m.apply_intent(UiIntent::LogExit); // a no-op in the list
        assert_eq!(m.ui.log_scroll(), &before);
        assert!(!m.is_log_view());
    }

    #[test]
    fn apply_log_routes_lines_to_the_named_service_ring_drop_oldest() {
        let mut m = five();
        for i in 0..3 {
            m.apply_log(log_line("poll_inbox", &format!("l{i}")));
        }
        let card = m.cards.iter().find(|c| c.name == "poll_inbox").unwrap();
        assert_eq!(
            card.log.iter().map(|e| e.text.clone()).collect::<Vec<_>>(),
            vec!["l0", "l1", "l2"]
        );
        // An unknown service's line is ignored (no panic, no stray card).
        m.apply_log(log_line("ghost", "x"));
    }

    #[test]
    fn begin_quitting_sets_the_flag_and_is_idempotent() {
        // `q` enters quitting mode (ADR-0026); a second `q` is a no-op here — the force
        // path is the confirm modal's `y`, not a distinct key. The stored badges are
        // untouched — the quit frame reads them, it never folds a distinct quit state
        // into a card.
        let mut m = five();
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert!(!m.is_quitting());
        m.begin_quitting();
        assert!(m.is_quitting());
        assert_eq!(m.run_state, RunState::Quitting);
        // Idempotent.
        m.begin_quitting();
        assert!(m.is_quitting());
        // The fold is unchanged: deploy_stage is still busy under the overlay.
        assert_eq!(card(&m, "deploy_stage").badge, Badge::Busy);
        // Every stored badge is one the normal fold can actually set — the quit frame only
        // reads badges, it never substitutes a distinct quit state into a card.
        assert!(m.cards.iter().all(|c| matches!(
            c.badge,
            Badge::Starting
                | Badge::Idle
                | Badge::Busy
                | Badge::Stopping
                | Badge::Stopped
                | Badge::Crashed
        )));
    }

    #[test]
    fn quit_requested_enters_quitting() {
        // ADR-0049 §4: applying `QuitRequested` (the `afkd_quit` breadcrumb) moves
        // `run_state` to `Quitting` — the daemon-wide quit intent folds onto the same
        // drain `q` uses. No restart flavour: it is a plain quit.
        let mut m = five();
        assert!(!m.is_quitting());
        m.apply(
            ServiceEvent::QuitRequested {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert_eq!(m.run_state, RunState::Quitting);
        assert!(m.is_quitting());

        // A second QuitRequested is idempotent (via begin_quitting's idempotence).
        m.apply(
            ServiceEvent::QuitRequested {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert_eq!(m.run_state, RunState::Quitting);
        assert!(m.is_quitting());
    }

    #[test]
    fn quitting_returns_to_the_list_view_so_the_drain_frame_shows() {
        // If `q` is pressed inside the log view, quitting drops back to the list so the
        // ADR-0026 drain-progress frame is visible.
        let mut m = five();
        m.apply_intent(UiIntent::LogToggle); // open a service's log
        assert!(m.is_log_view());
        m.begin_quitting();
        assert!(!m.is_log_view(), "quitting returns to the list view");
        assert!(m.is_quitting());
    }

    #[test]
    fn quitting_clears_active_filter_typing_so_the_drain_frame_is_reachable() {
        // P0-A: if `q` (Ctrl-C) is pressed while typing a filter, quitting must clear the
        // filter so `is_filter_typing()` is false — otherwise the shell keeps routing keys
        // into the filter, so the drain-progress frame never takes the surface.
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "dep".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert!(m.is_filter_typing(), "typing a filter before quitting");
        m.begin_quitting();
        assert!(m.is_quitting());
        // The filter is cleared, so the shell no longer swallows keys into it.
        assert!(
            !m.is_filter_typing(),
            "quitting clears filter typing (P0-A)"
        );
        assert_eq!(m.ui.filter(), &Filter::Off);
    }

    #[test]
    fn select_first_last_move_the_selection() {
        // `g`/`G` jump the selection to the first/last visible row.
        let mut m = five();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown);
        m.apply_intent(UiIntent::SelectDown);
        m.apply_intent(UiIntent::SelectDown); // poll_inbox (row 3)
        assert_eq!(m.selected_card().unwrap().name, "poll_inbox");
        m.apply_intent(UiIntent::SelectLast);
        assert_eq!(m.selected_card().unwrap().name, "rebuild_docs");
        // `g` jumps to the very first row — the leading group header (ADR-0066), so
        // `selected_card()` is `None` there.
        m.apply_intent(UiIntent::SelectFirst);
        assert_eq!(m.selected_index(), 0);
        assert!(m.selected_card().is_none());
    }

    #[test]
    fn half_and_full_page_scroll_steps() {
        // The paging intents step by viewport/2 (half) and viewport (full), clamped, off
        // the followed bottom. With 100 lines + 1 head day marker = 101 physical rows
        // (ADR-0042), viewport 10, max_top is 91.
        let mut m = opened_log(100, 10);
        assert!(m.ui.log_scroll().is_following());
        // Half-page up from the bottom: 91 - 5 = 86.
        m.apply_intent(UiIntent::LogHalfPageUp);
        assert!(!m.ui.log_scroll().is_following());
        assert_eq!(m.ui.log_scroll().top_line(101, 10), 86);
        // Full-page up: 86 - 10 = 76.
        m.apply_intent(UiIntent::LogPageUp);
        assert_eq!(m.ui.log_scroll().top_line(101, 10), 76);
        // Half-page down: 76 + 5 = 81.
        m.apply_intent(UiIntent::LogHalfPageDown);
        assert_eq!(m.ui.log_scroll().top_line(101, 10), 81);
        // Full-page down reaches the bottom and re-engages follow (81 + 10 = 91 = max_top).
        m.apply_intent(UiIntent::LogPageDown);
        assert!(m.ui.log_scroll().is_following());
        assert_eq!(m.ui.log_scroll().top_line(101, 10), 91);
        // The paging intents are inert outside the log view.
        let mut list = five();
        let before = list.ui.log_scroll().clone();
        list.apply_intent(UiIntent::LogHalfPageUp);
        list.apply_intent(UiIntent::LogPageDown);
        assert_eq!(list.ui.log_scroll(), &before);
    }

    #[test]
    fn in_flight_services_names_the_busy_cards() {
        // The drain source: the names of every busy (in-flight) service, in config
        // order — the work a forced shutdown would interrupt.
        let mut m = five();
        m.apply(
            ServiceEvent::FireStarted {
                service: "poll_inbox".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        let names: Vec<_> = m.in_flight_services().collect();
        assert_eq!(names, vec!["deploy_stage", "poll_inbox"]);
    }

    #[test]
    fn stopping_with_live_fire_counts_as_in_flight() {
        // A service stopped mid-fire wears `Badge::Stopping` but keeps its `in_flight_since`
        // stamp — a forced shutdown would still interrupt its running agent, so it counts.
        let mut m = model();
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        assert_eq!(m.in_flight_count(), 1);
        let names: Vec<_> = m.in_flight_services().collect();
        assert_eq!(names, vec!["svc"]);
    }

    #[test]
    fn stopping_without_a_fire_does_not_count() {
        // An idle/armed service stopped without ever firing also passes through
        // `Badge::Stopping`, but `in_flight_since == None` — no agent for a forced shutdown
        // to interrupt, so it must not inflate the count (pins A1 vs "every Stopping").
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        assert!(card(&m, "svc").in_flight_since.is_none());
        assert_eq!(m.in_flight_count(), 0);
        assert_eq!(m.in_flight_services().count(), 0);
    }

    #[test]
    fn stopping_badge_always_settles_to_stopped() {
        // The TUI half of the strand fix: the optimistic `Stopping` badge (applied the
        // instant a Stop control is sent) is cleared ONLY by `Paused { paused: true }`.
        // The engine now guarantees exactly one such event for every accepted Stop — even
        // when it resolves `NoOp` (already-stopped / unknown) — so once it arrives the card
        // must fold to `Stopped` and never sit wedged at `Stopping`.
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        // The guaranteed settle event lands: the badge reaches `Stopped`.
        m.apply(
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: true,
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopped);
    }

    #[test]
    fn toggle_help_opens_and_closes() {
        // The `?` help overlay flag: toggle opens then closes; `close_help` is an explicit
        // close; `begin_quitting` drops an open help overlay.
        let mut m = five();
        assert!(!m.is_help_open());
        m.apply_intent(UiIntent::HelpToggle);
        assert!(m.is_help_open());
        m.apply_intent(UiIntent::HelpToggle);
        assert!(!m.is_help_open());
        // HelpClose is idempotent and an explicit close.
        m.apply_intent(UiIntent::HelpToggle);
        m.apply_intent(UiIntent::HelpClose);
        assert!(!m.is_help_open());
        // Quitting clears an open help overlay.
        m.apply_intent(UiIntent::HelpToggle);
        assert!(m.is_help_open());
        m.begin_quitting();
        assert!(!m.is_help_open(), "quitting drops the help overlay");
    }

    #[test]
    fn disconnected_defaults_false_and_marks() {
        // The disconnected flag (ADR-0060): a fresh model is connected; `mark_disconnected`
        // raises it. A successful re-attach reseeds the model wholesale (a fresh
        // `UiState::default()`), so the flag is cleared by construction — proven by the
        // top.rs seed test — not by an explicit clear method here.
        let mut m = five();
        assert!(!m.is_disconnected(), "a fresh model is connected");
        m.mark_disconnected();
        assert!(m.is_disconnected(), "mark_disconnected raises the flag");
    }

    #[test]
    fn an_unknown_service_event_is_ignored() {
        let mut m = model();
        m.apply(
            ServiceEvent::FireOk {
                service: "ghost".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        // The known card is untouched; no panic on the unknown one.
        assert_eq!(card(&m, "svc").fires, 0);
    }

    // ---- ADR-0030 info view: detail toggle + busy_total / last_error fold -----

    #[test]
    fn i_opens_the_info_view_for_the_selected_service() {
        let mut m = five(); // selection on row 0 = deploy_stage
        assert!(!m.is_info_view());
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view());
        assert_eq!(m.ui.view().info_service(), Some("deploy_stage"));
        assert_eq!(m.info_card().unwrap().name, "deploy_stage");
    }

    #[test]
    fn i_toggles_back_to_the_list() {
        let mut m = five();
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view());
        m.apply_intent(UiIntent::InfoToggle);
        assert!(!m.is_info_view());
    }

    #[test]
    fn esc_exits_the_info_view() {
        let mut m = five();
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view());
        m.apply_intent(UiIntent::InfoExit);
        assert!(!m.is_info_view());
    }

    #[test]
    fn info_toggle_is_a_no_op_with_nothing_selected() {
        // A filter matching nothing → no selected card → `i` is inert (stays in the list).
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert_eq!(m.visible_count(), 0);
        m.apply_intent(UiIntent::InfoToggle);
        assert!(
            !m.is_info_view(),
            "info toggle is a no-op with nothing selected"
        );
    }

    #[test]
    fn info_and_log_views_are_independent() {
        // Opening the info view does not enter the log view, and vice-versa; the two
        // view states are mutually exclusive (the second toggle replaces the first).
        let mut m = five();
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view() && !m.is_log_view());
        // Exit info, then open the log: info is gone.
        m.apply_intent(UiIntent::InfoExit);
        m.apply_intent(UiIntent::LogToggle);
        assert!(m.is_log_view() && !m.is_info_view());
    }

    #[test]
    fn quitting_drops_the_info_view() {
        // `begin_quitting` forces the list view, so an open info view is dropped onto the
        // ADR-0026 drain frame (the existing reset covers the new variant).
        let mut m = five();
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view());
        m.begin_quitting();
        assert!(!m.is_info_view(), "quitting returns to the list view");
        assert!(m.is_quitting());
    }

    #[test]
    fn busy_total_accumulates_completed_fire_durations() {
        let mut m = model();
        let t = Instant::now();
        // First fire: 50ms.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(50),
            },
            t + Duration::from_millis(50),
        );
        assert_eq!(card(&m, "svc").busy_total, Duration::from_millis(50));
        // Second fire: +30ms (a failed fire still counts its wall time).
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t + Duration::from_millis(100),
        );
        m.apply(
            ServiceEvent::FireFailed {
                service: "svc".into(),
                reason: "boom".into(),
                elapsed: Duration::from_millis(30),
            },
            t + Duration::from_millis(130),
        );
        assert_eq!(card(&m, "svc").busy_total, Duration::from_millis(80));
        // An in-flight (not-yet-completed) fire does not count toward the total.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t + Duration::from_millis(200),
        );
        assert_eq!(
            card(&m, "svc").busy_total,
            Duration::from_millis(80),
            "in-flight time is excluded until the fire completes"
        );
    }

    #[test]
    fn last_error_is_set_by_fire_failed_and_errored_and_none_before() {
        let mut m = model();
        assert_eq!(card(&m, "svc").last_error, None);
        m.apply(
            ServiceEvent::FireFailed {
                service: "svc".into(),
                reason: "fire boom".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").last_error.as_deref(), Some("fire boom"));
        // A later swallowed diagnostic overwrites it with the fresher reason.
        m.apply(
            ServiceEvent::Errored {
                service: "svc".into(),
                reason: "afkd: board unreachable".into(),
            },
            Instant::now(),
        );
        assert_eq!(
            card(&m, "svc").last_error.as_deref(),
            Some("afkd: board unreachable")
        );
    }

    // ---- ADR-0034 info-view timing: started_at / state_entered_at / last_fire ----

    #[test]
    fn started_at_is_seeded_and_reanchored_on_a_restart() {
        // Seed stamps `started_at` to the launch instant; a `Starting` (re)start re-anchors
        // it to the start edge (ADR-0034).
        let m = model();
        assert_eq!(card(&m, "svc").started_at, Some(m.started));
        let mut m = m;
        let restart = m.started + Duration::from_secs(60);
        m.apply(
            ServiceEvent::Starting {
                service: "svc".into(),
            },
            restart,
        );
        assert_eq!(card(&m, "svc").started_at, Some(restart));
    }

    #[test]
    fn state_entered_at_advances_on_a_real_change_but_not_on_a_no_op() {
        // `state_entered_at` is re-stamped only when the badge actually changes, so the
        // info view's "duration in state" does not reset on a no-op transition (ADR-0034).
        let mut m = model();
        let t = m.started;
        // Starting → Idle: a real change re-anchors.
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            t + Duration::from_secs(1),
        );
        assert_eq!(
            card(&m, "svc").state_entered_at,
            Some(t + Duration::from_secs(1))
        );
        // Idle → Busy → Idle: each real change re-anchors.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t + Duration::from_secs(2),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Busy);
        assert_eq!(
            card(&m, "svc").state_entered_at,
            Some(t + Duration::from_secs(2))
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::ZERO,
            },
            t + Duration::from_secs(3),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Idle);
        assert_eq!(
            card(&m, "svc").state_entered_at,
            Some(t + Duration::from_secs(3))
        );
        // A second `Armed` (Idle → Idle) is a no-op: the anchor must NOT move.
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            t + Duration::from_secs(9),
        );
        assert_eq!(
            card(&m, "svc").state_entered_at,
            Some(t + Duration::from_secs(3)),
            "a no-op badge write does not reset the state-entered anchor"
        );
    }

    #[test]
    fn last_fire_records_outcome_and_duration_on_ok_and_failed() {
        let mut m = model();
        let t = m.started;
        assert_eq!(card(&m, "svc").last_fire, None);
        // An ok fire of 4s.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "svc".into(),
                elapsed: Duration::from_secs(4),
            },
            t + Duration::from_secs(4),
        );
        let fire = card(&m, "svc").last_fire.expect("a completed fire");
        assert_eq!(fire.outcome, FireOutcome::Ok);
        assert_eq!(fire.duration, Duration::from_secs(4));
        assert_eq!(fire.at, t + Duration::from_secs(4));
        // A later failed fire overwrites it with the fresher outcome + duration.
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            t + Duration::from_secs(10),
        );
        m.apply(
            ServiceEvent::FireFailed {
                service: "svc".into(),
                reason: "boom".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(13),
        );
        let fire = card(&m, "svc").last_fire.expect("a completed fire");
        assert_eq!(fire.outcome, FireOutcome::Failed);
        assert_eq!(fire.duration, Duration::from_secs(3));
    }

    // ---- ADR-0028 cold reload: orphan flag + reconcile fold ------------------

    #[test]
    fn added_event_appends_a_stopped_card_that_can_start() {
        // A reload "added" service appends a card seeded `Stopped` (renders `stopped`),
        // not auto-started — and `s` (can_start) applies so it can be started.
        let mut m = model();
        m.apply(
            ServiceEvent::Added {
                service: "fresh".into(),
                trigger_label: "interval 5s".into(),
                trigger_detail: "interval · every 5s".into(),
                confined: true,
                group: "grp".into(),
                icon: "📁".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "fresh");
        assert_eq!(
            c.badge,
            Badge::Stopped,
            "added card is Stopped, not autostarted"
        );
        assert_eq!(c.trigger_label, "interval 5s");
        assert_eq!(c.trigger_detail, "interval · every 5s");
        assert!(c.confined);
        // The reducer stamps the config-derived group/icon post-seed (parity with
        // `Changed`), so a reload-added card renders under its declared group.
        assert_eq!(c.group, "grp");
        assert_eq!(c.icon, "📁");
        assert!(
            c.badge.can_start(),
            "an added (stopped) card can be started"
        );
        assert!(!c.orphan);
    }

    #[test]
    fn orphaned_sets_the_flag_and_keeps_the_running_badge() {
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Orphaned {
                service: "svc".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert!(c.orphan, "orphaned sets the flag");
        assert_eq!(c.badge, Badge::Busy, "the orphan keeps its running badge");
    }

    #[test]
    fn adopted_clears_orphan() {
        let mut m = model();
        m.apply(
            ServiceEvent::Orphaned {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert!(card(&m, "svc").orphan);
        m.apply(
            ServiceEvent::Adopted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert!(!card(&m, "svc").orphan, "adopted re-binds → orphan cleared");
    }

    #[test]
    fn dropped_removes_the_card_and_an_absent_name_is_a_noop() {
        let mut m = model();
        assert_eq!(m.cards.len(), 1);
        // A `Dropped` for an absent name folds to nothing (mirrors Orphaned/Changed).
        m.apply(
            ServiceEvent::Dropped {
                service: "nobody".into(),
            },
            Instant::now(),
        );
        assert_eq!(m.cards.len(), 1, "an absent drop is a no-op");
        // The dropped service's card is pulled entirely.
        m.apply(
            ServiceEvent::Dropped {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert!(
            !m.cards.iter().any(|c| c.name == "svc"),
            "dropped pulls the card"
        );
    }

    #[test]
    fn flash_posts_resets_timer_and_expires() {
        let mut m = model();
        let t0 = Instant::now();
        m.flash("Config unchanged", t0);
        // Live for the whole window, gone at the boundary (R1: boundary behaviour, not a
        // hard-coded duration literal).
        assert_eq!(m.flash_message(t0), Some("Config unchanged"));
        assert_eq!(
            m.flash_message(t0 + FLASH_TIMEOUT - Duration::from_millis(1)),
            Some("Config unchanged")
        );
        assert_eq!(m.flash_message(t0 + FLASH_TIMEOUT), None);

        // Posting again resets the window: a flash at t0+2s is still live well past the
        // first post's expiry (A5).
        let t1 = t0 + Duration::from_secs(2);
        m.flash("Config reloaded: no changes", t1);
        assert_eq!(
            m.flash_message(t0 + FLASH_TIMEOUT),
            Some("Config reloaded: no changes")
        );
        assert_eq!(m.flash_message(t1 + FLASH_TIMEOUT), None);
    }

    #[test]
    fn pin_flash_never_expires() {
        let mut m = model();
        m.pin_flash("no supervisor configured");
        let t0 = Instant::now();
        assert_eq!(m.flash_message(t0), Some("no supervisor configured"));
        // Arbitrarily far ahead a pinned flash is still live (R5).
        assert_eq!(
            m.flash_message(t0 + FLASH_TIMEOUT * 1000),
            Some("no supervisor configured")
        );
    }
}
