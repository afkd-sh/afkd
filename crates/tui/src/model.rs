//! The **pure** dashboard view-model and its event reducer (ADR-0024).
//!
//! No TTY and no clock: timestamps arrive as data (the shell stamps each event
//! with its arrival [`Instant`] and passes it to [`DashboardModel::apply`]), so
//! the whole model is a deterministic fold over [`ServiceEvent`]s and is
//! unit-tested without a terminal.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use afkd_engine::logclock::StampTime;

use crate::event::ServiceEvent;
use crate::family::{self, Family, FamilyCount};
use crate::logring::{LogEntry, LogRing, LogSeam};
use crate::logsink::LogLine;
use crate::logview::{civil_date, wrap_rows_of};
use crate::notice::{Notice, Refusal, Verb};
use crate::ring::Ring;
use crate::tracetree::TraceTree;
use crate::treeview::{self, TreeRow};

/// A service's current lifecycle state badge.
///
/// The eight service states form a total machine: a service begins
/// [`Starting`](Badge::Starting) (arming — its `init` is running), lifts to
/// [`Idle`](Badge::Idle) on `service_armed`, and a run moves it to
/// [`Busy`](Badge::Busy) and back to `Idle`. A control stop drives it
/// [`Stopping`](Badge::Stopping) → [`Stopped`](Badge::Stopped); a `Start` re-arms it
/// `Stopped`/`Crashed` → `Starting`. An **involuntary** exit (an `init` fault,
/// [`ServiceEvent::Crashed`]) lands it [`Crashed`](Badge::Crashed) — the terminal
/// alarm, distinct from a voluntary `Stopped`.
///
/// [`Queued`](Badge::Queued) and [`Checking`](Badge::Checking) are the detour on that
/// machine, the pre-run window a poller's beat spends awake and working: it parks at its
/// `queue NAME` lane's door, then looks at its board, so the row runs
/// `Idle → Queued → Checking → Busy` — or `→ Idle` again, since a check that finds nothing
/// starts no run at all. Each reads as what it is instead of wearing `Busy`'s accent while
/// it burns nothing, or `Idle`'s while it works. Both can only ever displace `Idle` — a
/// run executes only from an armed service and a service has at most one run in flight — so
/// they need no "what did I displace" bookkeeping. A **lifecycle** wait is not
/// one of these states, for two reasons: the lane does not cover `init`/`cleanup` at all
/// (they run the moment the service thread reaches them, held lane or not), and a service
/// that has been *asked* to stop is `Stopping` from the request whatever its drain is
/// doing.
///
/// `Starting` and `Stopping` are the two **transitional** states. They are sourced
/// front-end side: the dashboard owns the control channel, so it sets them
/// optimistically (at launch / when it sends a `Start`/`Stop`), and the engine's
/// existing `service_armed` / `service_paused(true)` events confirm the terminal
/// `Idle` / `Stopped`.
///
/// A **transient** run fault no longer changes state (it bumps the Errors column and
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
    /// Armed and waiting for the next run.
    Idle,
    /// Parked at a `queue NAME` lane's door, waiting for a lane-mate to finish. Nothing has
    /// run yet, so the run clock has not started — the elapsed beside this badge is the
    /// dwell in the wait, and `Busy`'s re-anchors when the work actually begins. The badge
    /// promises a turn, not a run: a poller's beat takes the lane *before* it looks at its
    /// board (so a waiter never holds a claim it cannot start working on), and it may then
    /// find nothing and go back to `Idle` without ever running.
    Queued,
    /// Looking at the board: a poller's beat holds its lane (or needed none) and is asking
    /// its vendor whether it has any work — the identity resolve, the stale-claim reap and
    /// the poll+claim, all remote, tens of seconds for a board read a comment at a time.
    /// Like [`Queued`](Badge::Queued) it burns no run clock, so the elapsed beside it is
    /// the dwell in the check; a claim moves it to `Busy` and an empty board takes it back
    /// to `Idle` with a fresh countdown.
    Checking,
    /// A run is in flight.
    Busy,
    /// A control stop is in flight: its drain has begun, not yet confirmed `Stopped`. A
    /// **transitional** state, set optimistically when the dashboard sends the `Stop`.
    Stopping,
    /// Voluntarily stopped (a control `Stop`, or a reconcile-added service not yet
    /// started). Terminal until a `Start` re-arms it.
    Stopped,
    /// Exited **involuntarily** — its `init` faulted ([`ServiceEvent::Crashed`]). The
    /// terminal alarm state; a `Start` recovers it. Distinct from a transient run
    /// fault, which leaves the service `Idle`.
    Crashed,
}

impl Badge {
    /// The label rendered in the list's `state` cell: the full state word
    /// (`Starting` / `Idle` / `Queued` / `Checking` / `Busy` / `Stopping` / `Stopped` /
    /// `Crashed`).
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
    /// `Queued` — not `Waiting` — because [`Idle`](Badge::Idle) is already documented as
    /// "armed and waiting for the next run", so the two side by side would need a decoder
    /// ring; `Queued` names the mechanism with the DSL's own noun. `Checking` — not
    /// `Preparing` — because most checks find nothing, so `Preparing` would promise a run
    /// that never starts; *check* is also already the board's own word for it (ADR-0070 §1's
    /// next-**check** countdown). At 8 characters it ties the widest label, so the `State`
    /// column's reserve is untouched.
    ///
    /// [`Column::label`]: crate::layout::Column::label
    pub fn label(self) -> &'static str {
        match self {
            Badge::Starting => "Starting",
            Badge::Idle => "Idle",
            Badge::Queued => "Queued",
            Badge::Checking => "Checking",
            Badge::Busy => "Busy",
            Badge::Stopping => "Stopping",
            Badge::Stopped => "Stopped",
            Badge::Crashed => "Crashed",
        }
    }

    /// How urgent this state is for an operator watching a **multi-copy** service — the lower,
    /// the more it needs eyes. A family row wears its most urgent copy's badge (ADR-0047 #8, as
    /// amended 2026-10-20), so a crash is never hidden behind a busy sibling and a busy copy
    /// never behind idle ones; the info view's breakdown lists states in the same order. The
    /// one home of that order.
    pub fn urgency(self) -> u8 {
        match self {
            Badge::Crashed => 0,
            Badge::Busy => 1,
            Badge::Queued => 2,
            Badge::Checking => 3,
            Badge::Starting => 4,
            Badge::Stopping => 5,
            Badge::Idle => 6,
            Badge::Stopped => 7,
        }
    }

    /// Whether `s` (start) applies to a service in this state (ADR-0026 §key gating):
    /// only a **stopped** or **crashed** (terminal) service can be started — never a
    /// transitional `starting`/`stopping` or an already-live one.
    pub fn can_start(self) -> bool {
        matches!(self, Badge::Stopped | Badge::Crashed)
    }

    /// Whether `x` (stop) applies to a service in this state (ADR-0026 §key gating):
    /// only a live **starting**, **idle**, **queued**, **checking** or **busy** service can
    /// be stopped — not one already `stopping`/`stopped` or terminal. A `queued` service is
    /// stoppable for the same reason an idle one is (it is live and nothing is mid-flight),
    /// and the stop is exactly what the lane's stop-aware acquire abandons its wait on; a
    /// `checking` one cuts the same way, its in-flight vendor call bounding the drain. A
    /// `starting` one is stoppable because `rearm` spawns the thread with a live `StopToken`
    /// **before** `init` runs, so the supervisor's `Stop`/`Running` arm takes the stop and
    /// drains the `init` — a service wedged in a slow `init` is exactly the one an operator
    /// most needs `[x]` for.
    pub fn can_stop(self) -> bool {
        matches!(
            self,
            Badge::Starting | Badge::Idle | Badge::Queued | Badge::Checking | Badge::Busy
        )
    }

    /// Whether `t` (trigger) applies to a service in this state: the single source of
    /// truth for "is a run live", read by **both** the `[t] trigger` footer hint
    /// (`layout.rs`) and the client's run-command dispatch (`afkd top`) so the advertised
    /// key and the acted-on key can never drift. A run forces one run of any idle service
    /// whatever its trigger kind; only **idle** (armed and waiting) qualifies — a
    /// stopped/crashed/transitional/busy service cannot run, and neither can a `queued`
    /// or `checking` one: its beat is already awake, waiting only on the lane or on the
    /// board's answer.
    pub fn can_run(self) -> bool {
        matches!(self, Badge::Idle)
    }

    /// Whether the service is **alive**: the six live/transitional states
    /// (`Starting`/`Idle`/`Queued`/`Checking`/`Busy`/`Stopping`) count toward the header's
    /// `up N/total` tally, while the terminal / not-running states (`Stopped`/`Crashed`) do
    /// not. The single source of the alive ⟹ up split `layout.rs` reads.
    pub(crate) fn is_alive(self) -> bool {
        matches!(
            self,
            Badge::Starting
                | Badge::Idle
                | Badge::Queued
                | Badge::Checking
                | Badge::Busy
                | Badge::Stopping
        )
    }

    /// Whether a command **of the service's own** is in flight: its `init` (`Starting`),
    /// its run (`Busy`) or its `cleanup`/drain (`Stopping`). The overview's busy lens
    /// (`b`) is these three plus the one alarm below — *keep only what is running
    /// something*.
    ///
    /// [`Queued`](Badge::Queued) and [`Checking`](Badge::Checking) are the two deliberate
    /// exclusions, and are not to be "fixed" back in: a queued beat is parked at its
    /// `queue NAME` lane's door and promises a turn, not a run (it may take the lane, look
    /// at its board, find nothing and go straight back to `Idle`), and a checking one is
    /// asking its *vendor* for work, which is not the service's own. Both burn no run
    /// clock, and a board of pollers spends most of its wall time in them — a lens that
    /// kept them would separate nothing.
    ///
    /// `Crashed` is not `is_working` either (nothing is running), but the lens keeps it
    /// anyway, at the [`visible_cards`](DashboardModel::visible_cards) funnel where the
    /// exception is visible: it is the board's alarm state, and a lens that can hide an
    /// alarm is a trap.
    ///
    /// Deliberately **not** `!is_alive`, which answers a different question — "does this
    /// count toward the header's `up N`". As the lens's keep-predicate it would part from
    /// `is_working || Crashed` on **four** variants, both ways round: it would keep every
    /// `Idle`, `Queued` and `Checking` — the very rows the lens exists to get out of the
    /// way — and hide the `Crashed` alarm. Two predicates, one job each.
    pub(crate) fn is_working(self) -> bool {
        matches!(self, Badge::Starting | Badge::Busy | Badge::Stopping)
    }

    /// The leading status glyph for the `state` cell: `◌` starting (dotted circle =
    /// forming/not-yet-armed), `●` idle (full circle = armed), `▷` queued, `◎` checking
    /// (hollow-target circle = looking), `▶` busy, `■` stopping (filled square = actively
    /// draining), `□` stopped (hollow square = emptied/terminal), `✕` crashed. Circles arm,
    /// squares tear down — a beat looking at its board is still in the arming half, so
    /// `Checking` takes a circle — and hollow-vs-filled is that same shape-as-meaning axis
    /// one step further: `▷` is `▶`'s hollow twin, the work exists but is not running.
    ///
    /// Alignment matters, but this set is **not** uniformly East Asian Width *Narrow*:
    /// `▶` (U+25B6) is EAW *Ambiguous* with emoji-presentation, and `▷` (U+25B7),
    /// `■` (U+25A0),
    /// `□` (U+25A1), `◎` (U+25CE) and the pre-existing `●` (U+25CF) are EAW *Ambiguous* too
    /// — an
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
            Badge::Queued => '▷',
            Badge::Checking => '◎',
            Badge::Busy => '▶',
            Badge::Stopping => '■',
            Badge::Stopped => '□',
            Badge::Crashed => '✕',
        }
    }
}

/// The run's lifecycle state for the dashboard header (slice 5). A **single** total
/// state replaces the old `running: bool` + `quitting: bool` pair, which encoded four
/// combinations for the two legal states. The header renders via a total `match` over
/// this, so no illegal pair can reach the screen.
///
/// The transitions are a two-node DAG: the client seeds [`Running`](RunState::Running)
/// from the daemon snapshot it attached to, and `q` moves it to
/// [`Quitting`](RunState::Quitting) via [`begin_quitting`](DashboardModel::begin_quitting).
/// There is no "never started" state: a daemon that refused its build is not running to
/// attach to.
///
/// Each state carries the anchor the header's elapsed is measured from, so the state word
/// and the number beside it can never disagree: `Running` measures
/// [`up_since`](DashboardModel::up_since), `Quitting` measures its own
/// [`since`](RunState::Quitting::since). The header has one duration slot, so an operator
/// watching a drain loses the daemon's uptime from it — accepted: the drain age is the
/// number that moves and the one being waited on, and `afkd status` still reports uptime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// The supervisor is live; services are armed and running.
    Running,
    /// `q` was pressed: the graceful drain is in flight (ADR-0026). The dashboard keeps
    /// rendering the drain until the supervisor finishes.
    Quitting {
        /// When the drain began — the anchor the header's `Quitting <elapsed>` measures
        /// from. Held *inside* the state rather than in a sibling `Option<Instant>` so a
        /// drain with no start is unrepresentable and the render path needs no fallback.
        /// Under `afkd top` this is back-dated to the *daemon's* drain edge (the snapshot
        /// carries its age as a duration), so a late-attaching client reads the drain's
        /// true age, not the age of its own connection.
        since: Instant,
    },
}

/// The outcome of a **completed** run (ADR-0034): the compact word the info view's
/// `Last run` row shows inside its parenthetical (`(ok, 4s)` / `(failed, …)`). A
/// terse value, not a status state word — the casing system (ADR-0032) reserves the
/// capital lead for status *states*, so this stays lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastRunOutcome {
    /// The run finished cleanly ([`ServiceEvent::RunOk`]).
    Ok,
    /// The run faulted ([`ServiceEvent::RunFailed`]).
    Failed,
}

impl LastRunOutcome {
    /// The lowercase outcome word for the info view's `Last run` parenthetical
    /// (`ok`/`failed`).
    pub fn word(self) -> &'static str {
        match self {
            LastRunOutcome::Ok => "ok",
            LastRunOutcome::Failed => "failed",
        }
    }
}

/// A **completed** run's record (ADR-0034), the source of the info view's `Last run`
/// row: when it finished, whether it succeeded, and how long it ran. Recorded by
/// [`complete_run`](DashboardModel::complete_run) on each `RunOk`/`RunFailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastRun {
    /// The completion instant (the arrival `at` of the `RunOk`/`RunFailed`).
    pub at: Instant,
    /// Whether the run finished cleanly or faulted.
    pub outcome: LastRunOutcome,
    /// The engine-measured run duration carried on the completion event.
    pub duration: Duration,
}

/// How many recent activity lines a service's **peek** (the service-tree third expand level)
/// shows inline beneath it: the newest ~5 trace/narration nodes, oldest→newest. A named
/// constant, not a magic literal — the cap by construction (there is no `… N more` row; the
/// `o` log and `e` run tree are the overflow path).
pub(crate) const PEEK_LINES: usize = 5;

/// The single dim-italic placeholder row a peeked service with **no** captured activity shows,
/// so an expanded service reads as a deliberate absence rather than a broken empty gap. The
/// word is deliberately **not** `idle` — that would collide with the [`Badge::Idle`] state, so a
/// busy service the client hasn't yet captured activity for (e.g. right after attach) would read
/// as a lifecycle state. The italic (set at the style seam, not here) reinforces "nothing to
/// show", not "a status word".
pub(crate) const PEEK_EMPTY: &str = "empty";

/// The lone recovery sentence for a **poisoned** (force-abandoned) `Crashed` service: why
/// `[s]` and `[r]` are both gated off, and what lifts the gate — the abandoned thread's own
/// finish, at which point the daemon parks the service `Stopped` and un-poisons it (no
/// daemon restart). A single source of truth for the two surfaces that surface it — the info
/// view's `Recovery` row (`infoview.rs`) and the selected-service footer note (`layout.rs`) —
/// so the wording can't drift between them (and they stay aligned with the force-abandon
/// confirm modal in `shell.rs`).
pub(crate) const POISON_RECOVERY: &str = "force-abandoned; its thread has not finished yet";

/// The card fields one **optimistic** transitional edge overwrote (ADR-0026), kept so a
/// daemon `NoOp` can put them back — the losing branch of the bet `[s]`/`[x]`/`[r]` makes
/// when it mints `Starting`/`Stopping` locally and waits for the daemon to confirm.
#[derive(Debug, Clone, Copy)]
struct OptimisticEdge {
    /// The optimistic badge that was applied. The revert is inert unless the card *still*
    /// carries it: a real daemon edge that landed first wins, whatever order the two
    /// seams (the event broadcast and the per-client outcome frame) deliver in.
    applied: Badge,
    /// The badge the card held before the edge — its last daemon-known state.
    badge: Badge,
    /// The pre-edge value of [`CardModel::state_entered_at`], so a reverted card reports
    /// the duration it has *really* been in this state, not the age of the keypress.
    state_entered_at: Option<Instant>,
    /// The pre-edge value of [`CardModel::started_at`] — the `Starting` edge re-anchors
    /// it, so a no-op'd `[s]` must not leave the info view's `Started` row claiming a
    /// restart that never happened.
    started_at: Option<Instant>,
    /// The pre-edge value of [`CardModel::next_run_at`], which [`CardModel::enter`]
    /// cleared: a no-op'd command must not cost a parked card its `Next` countdown.
    next_run_at: Option<Instant>,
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
    /// The **structured** trigger config for the info view's `Trigger` block (ADR-0034):
    /// the same per-kind settings [`trigger_detail`](Self::trigger_detail) folds, kept as
    /// ordered `(key, value)` sub-fields so the detail page lays each key on its own row.
    /// Empty until stamped by `seed_from_snapshot` / an `Added`/`Changed` fold — and empty
    /// for a kind outside the expansion set (or an older daemon), where the info view falls
    /// back to the flat `trigger_detail` line.
    pub trigger_fields: Vec<(String, String)>,
    /// Whether the service applies an `in_sandbox`/`in_worktree` scope, seeded from
    /// config (ADR-0024 §0.5) — the sandbox/net indicator source, never probed.
    // retained for ADR-0026 sandbox/net indicator (control seam slice consumes it)
    pub confined: bool,
    /// The service's dashboard group — its namespace (ADR-0072), seeded from the
    /// snapshot. Empty for a bare, non-namespaced service, which the collapsible tree
    /// view renders at the top level; a namespaced service buckets under it.
    pub group: String,
    /// The service's icon (ADR none — the service `icon` key), rendered `<icon> <name>`
    /// in the service cell. Empty until stamped by `seed_from_snapshot` or a `Changed`;
    /// the layout falls back to 🔹 at the render point for an empty value.
    pub icon: String,
    /// The service's own sentence (the service `description` key) — what the info view's
    /// `About` band renders. Empty until stamped by `seed_from_snapshot` or an
    /// `Added`/`Changed` fold, and empty for a service naming no description, which is why
    /// the band is conditional rather than a placeholder: an empty value draws no band and
    /// spends no row, the same posture [`Self::queue`] takes for the `Queue` row.
    pub description: String,
    /// The service's `queue NAME` mutual-exclusion lane, resolved to its canonical name by
    /// the daemon and seeded from the snapshot. Empty for a service naming no lane, which
    /// is why the info view's `Queue` row is conditional rather than a `none` placeholder.
    pub queue: String,
    /// The level this service waits at on that lane, spelled with the config word
    /// (`low`/`normal`/`high`), seeded from the snapshot and re-stamped by an
    /// `Added`/`Changed` fold. Empty ⇒ the `Queue` row renders the bare lane: the daemon
    /// sent no level (wire skew), or the card learned its lane from a live `Queued` event
    /// and never saw config metadata.
    pub queue_priority: String,
    /// How many runs this card's [`queue`](Self::queue) lane admits at once — the daemon's
    /// **live** width, seeded from the snapshot, re-stamped by an `Added`/`Changed` fold, and
    /// moved by a [`ServiceEvent::QueueParallelism`] frame on **every** card sharing the lane.
    /// The `+`/`-` keys compute their absolute target from it. `None` ⇒ the daemon sent none
    /// (wire skew, or a card that learned its lane from a live `Queued` event and has no live
    /// slot behind it), and the `Queue` row renders the bare lane with no suffix; `Some(0)` is
    /// a width like any other and reads `· parallelism 0`.
    pub queue_parallelism: Option<u32>,
    /// The current state badge.
    pub badge: Badge,
    /// The most recent breadcrumb (the step last entered / last failure reason).
    // folded from `StepEntered` / faults; kept as model state — no TUI view renders it today
    pub breadcrumb: String,
    /// Total runs observed (ok + fail).
    pub runs: u64,
    /// Runs that faulted.
    pub fail: u64,
    /// The per-arm health signal behind the warning diamond (`layout::card_icon`): set on a
    /// faulted run, cleared on the next arm, so the icon reverts to 🔹 on service restart.
    /// Kept **separate** from the cumulative [`fail`](Self::fail) — which the info view reports
    /// as `Failures`/`Stats` over the since-seed window — so the icon can reset on restart
    /// without rewriting that history. Do not "deduplicate" the two: they answer different
    /// questions (the resettable per-arm signal vs. the durable session total).
    pub faulted_since_arm: bool,
    /// Whether the **current** crash alarm has already been counted in [`errors`](Self::errors).
    /// The engine announces one init crash *twice*: once the instant the `init` faults, and
    /// again when the supervisor has joined the crashed thread and parked the service — the
    /// settle edge that folds a racing `Start`'s optimistic `Starting` badge back to the
    /// startable `Crashed`. Both name the same alarm, so only the first bumps the Errors
    /// column. Cleared on the (re-)arm edges — `Armed` and the `Paused(false)` a re-arm
    /// emits — not on any badge change, so a crash that repeats after a restart counts
    /// again even when its reason is identical, while the operator's optimistic `Starting`
    /// in between does not re-open the count.
    pub crash_counted: bool,
    /// afkd's own swallowed trigger/service diagnostics ([`ServiceEvent::Errored`]):
    /// poll/claim/lifecycle/scratch faults that are **not** runs, counted separately so
    /// a swallowed trigger error reads as a visible non-idle signal without inflating the
    /// per-run `fail` count.
    pub errors: u64,
    /// When the in-flight run started (cleared on completion).
    pub in_flight_since: Option<Instant>,
    /// The reason of the most recent fault, if any — set from a faulted run
    /// ([`ServiceEvent::RunFailed`]) or a swallowed trigger/service diagnostic
    /// ([`ServiceEvent::Errored`]), `None` until the first fault. The `i` info view
    /// surfaces it as the "last error" line (ADR-0030). Distinct from `breadcrumb`,
    /// which is overloaded (last step entered *or* last failure reason) and so cannot
    /// honestly stand in for a fault-only record.
    pub last_error: Option<String>,
    /// Cumulative wall time of **completed** runs, both verdicts (ADR-0030): seeded from the
    /// daemon's own run history at attach (`top::seed_from_snapshot`, so a fresh client reads
    /// the whole history on its first frame rather than a zero) and extended live by the
    /// engine-measured `elapsed` each completion event carries
    /// ([`complete_run`](DashboardModel::complete_run)).
    /// This is the persistent fold; a still-in-flight run's elapsed time is *not* stored
    /// here (it folds in only on completion). The `i` info view adds the live in-flight
    /// remainder (`now - in_flight_since`) at render time so its "total run time" line is
    /// honest for a busy service (see [`crate::infoview::info_view`]).
    pub busy_total: Duration,
    /// The **successful** half of [`busy_total`](Self::busy_total): the cumulative wall time of
    /// the runs that did *not* fault, seeded and extended the same two ways. It is the
    /// numerator of the info view's `Avg run time`, whose denominator is
    /// [`runs`](Self::runs) − [`fail`](Self::fail) — a failed run's wall time still counts as
    /// time the service really spent running, but must not drag "how long a run usually takes".
    ///
    /// Inherits `busy_total`'s guard asymmetry: [`runs`](Self::runs)/[`fail`](Self::fail) bump
    /// *outside* the `in_flight_since.is_some()` guard while both cumulative durations fold
    /// *inside* it, so a stray completion with no recorded start moves the denominator and not
    /// the numerator. Pre-existing, recorded here because this field inherits it.
    pub ok_busy_total: Duration,
    /// The service's bounded scrollback of recent log lines (ADR-0027): the `o` log
    /// view reads this. Fed one line per captured prefixed output / fault line,
    /// drop-oldest.
    pub log: LogRing,
    /// The ring's idempotent key across the on-attach backfill→live seam (see [`LogSeam`]).
    /// Armed by [`arm_log_seam`](DashboardModel::arm_log_seam) with the tail a **busy**
    /// service's backfill just pushed, so the daemon's live replay of that same in-progress
    /// run's trailing lines folds once, not twice. [`LogSeam::Disarmed`] at every other moment
    /// — a not-busy service's `run.log` is final and can never re-stream.
    pub log_seam: LogSeam,
    /// The **served** log backfill's transient seam-arm accumulator (ADR-0068 decision 5's
    /// remote *log* amendment). A remote client folds the daemon's served `run.log` tail one
    /// served-log frame at a time across separate `apply_frame` calls, so the texts
    /// a busy service's seam must be armed with are gathered here as each frame is folded
    /// ([`apply_served_log`](DashboardModel::apply_served_log)) and drained by the `last` frame —
    /// the wire twin of the local path's explicit `texts` vector. Empty at every other moment;
    /// meaningful only during the ~ms attach burst, beside the equally attach-scoped `log_seam`.
    pub served_log_backfill: Vec<String>,
    /// The service's bounded run tree (ADR-0068): folded from the `trace` frame stream
    /// the daemon fans over the wire (`DashboardModel::apply_trace`). Empty until the
    /// first trace event; refills forward on a reconnect (live-only attach). The
    /// renderer reads it.
    pub trace: TraceTree,
    /// The heartbeat-throttled snapshot of this service's most-recent activity, shown inline
    /// when the service's **peek** is expanded (the service-tree third expand level): the run's
    /// **active branch** — the ancestor path down to the innermost active container, then that
    /// container's newest [`PEEK_LINES`] children as the rolling leaf level — as
    /// [`PeekLine`](treeview::PeekLine)s ([`treeview::active_branch_peek`]). Each carries the
    /// untruncated `<kind-glyph> <label> <detail>` label plus the run tree's OUT/TOOK/ST rail
    /// facts (result/duration/output/cost) and the guides/connector that nest it, so the layout
    /// renders the same metadata rail and box-drawing the `o` tree shows (the rail is
    /// width-budgeted and the ticking TOOK read at render, ADR-0068/ADR-0070). Written **only** by
    /// [`refresh_peek`](DashboardModel::refresh_peek) (once per second off the client
    /// heartbeat, and once on toggle-open), never by the per-line `apply_trace`/`apply_log`
    /// folds — so a busy service does not repaint the tree on every activity event. Empty for a
    /// service whose peek is closed, or whose trace holds nothing (the layout then emits the
    /// single dim-italic [`PEEK_EMPTY`] row).
    pub peek: Vec<treeview::PeekLine>,
    /// Whether the service was removed from the config but is still running (ADR-0028):
    /// a 🪦 marker beside the status diamond. A **flag**, not a [`Badge`], so the
    /// orphan keeps its running badge; cleared when a returning id re-adopts it.
    pub orphan: bool,
    /// Whether the service's definition drifted across a reload while still running
    /// (ADR-0028): a 🕸️ marker beside the status diamond. A cold reload never bounces a running instance,
    /// so — like [`orphan`](Self::orphan) — this is a **flag**, not a [`Badge`]: the service
    /// keeps its running badge on the old recipe, and the flag clears on the next re-arm
    /// (`Armed`) once the operator's `r` adopts the staged recipe.
    pub stale: bool,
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
    /// The last **completed** run (ADR-0034) for the info view's `Last run` row, or
    /// `None` before the first run.
    pub last_run: Option<LastRun>,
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
    /// The client's local **next-run deadline** (ADR-0070): when this parked service is expected
    /// to run (a scheduler) or next check (a poller). Converted from the wire's remaining
    /// `next_ms` to a local [`Instant`] at the seed point, so the `Next` cell counts down
    /// against the client's own monotonic clock — re-anchored on each (re)attach, skew-free by
    /// construction (the sibling of [`in_flight_since`](Self::in_flight_since)).
    pub next_run_at: Option<Instant>,
    /// Whether this service's trigger is a **poller** (ADR-0070 §4b), mirroring the wire
    /// bit. **Render-unused**: the `~` sigil it once gated on the `Next` cell was dropped
    /// (visual noise) — a poller now renders the bare countdown, identical to a scheduler.
    /// Retained on the card (a plain bool, no trigger-kind knowledge in the render layer)
    /// for a possible future poller/scheduler view.
    pub is_poller: bool,
    /// Whether this service was **force-abandoned** into a poisoned terminal (Decision 1/2):
    /// a `Crashed` card carrying this flag is **non-re-armable** (its leaked thread may still
    /// hold the trigger's claim). A **flag**, not a distinct [`Badge`], so the fold stays
    /// single-pathed on `Crashed`; read at the sites that gate `[s]`/`[r]` — the footer
    /// legend (`layout.rs`) and the client's `command_for_card` dispatch (`top.rs`). Set by
    /// the `Crashed { poisoned: true }` fold and re-seeded from the snapshot on reconnect, so
    /// the poison survives a disconnect (blocking #2), and **cleared** by the
    /// `Paused { paused: true }` reclaim — the daemon sends that edge for a poisoned service
    /// only once its abandoned thread has joined. A plain init-fault `Crashed` never sets it
    /// and stays re-armable.
    pub poisoned: bool,
    /// The heartbeat-ticked last-output anchor for the list `Liveness` cell (ADR-0030): when
    /// this service last emitted **observable output from a run** — a child/log line
    /// (`Frame::Log`) or a trace event (`Frame::Trace`), the liveness signal an operator
    /// watches to tell a still-chugging run from a wedged one. Stamped `Some(Instant::now())`
    /// on every [`apply_log`](DashboardModel::apply_log)/[`apply_trace`](DashboardModel::apply_trace)
    /// fold **while a run is in flight** ([`in_flight_since`](Self::in_flight_since) is
    /// `Some`) — output outside a run (the boot lifecycle's narration, `init`/`cleanup`) is
    /// not a run and does not move it, the client twin of the daemon's own gate. Otherwise
    /// seeded to the daemon's **recorded** time by the on-attach backfill
    /// ([`seed_activity`](DashboardModel::seed_activity)) so a replayed run does not read
    /// `0s`. `None` = never active → the layout renders a blank cell. A
    /// clock-free `Instant`, so the layout owns the clock (the ADR-0025 boundary), mirroring
    /// [`in_flight_since`](Self::in_flight_since).
    pub last_activity_at: Option<Instant>,
    /// How a **family** row's copies split across states — `Some` only on the row card a
    /// multi-copy service folds into (`crate::family`), `None` on every ordinary card,
    /// a copy's own included. The layout reads it for the row's ` ×N` count and its
    /// `Busy b/n` share, the info view for its state breakdown.
    pub family: Option<FamilyCount>,
    /// The snapshot the pending optimistic edge overwrote, or `None` if the card never
    /// took one. Written only by [`enter_optimistic`](Self::enter_optimistic) and read
    /// only by [`revert_optimistic`](Self::revert_optimistic) — private, because it is
    /// fold bookkeeping and no render surface reads it. A stale snapshot (the edge won)
    /// is left in place and made inert by its `applied`-badge guard, rather than cleared
    /// from every settling arm.
    optimistic: Option<OptimisticEdge>,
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
            // The seeded next-run deadline is only authoritative for the parked-`Idle`
            // state it was snapshotted in (ADR-0070): any real transition — a run
            // (Idle→Busy), a stop, a crash — invalidates it, so clear it here. A re-armed
            // Idle service then reads a blank `Next` (honest "unknown until reattach")
            // rather than a stuck `0s`; the next attach snapshot re-anchors it.
            self.next_run_at = None;
        }
    }

    /// [`enter`](Self::enter) an **optimistic** transitional badge (ADR-0026), first
    /// snapshotting every field the transition overwrites so a daemon `NoOp` can undo it
    /// ([`revert_optimistic`](Self::revert_optimistic)). Used only by the two app-side
    /// bets — the engine-transcribed `Draining` enters plainly, because it is daemon-known
    /// truth and has nothing to take back.
    fn enter_optimistic(&mut self, badge: Badge, at: Instant) {
        self.optimistic = Some(OptimisticEdge {
            applied: badge,
            badge: self.badge,
            state_entered_at: self.state_entered_at,
            started_at: self.started_at,
            next_run_at: self.next_run_at,
        });
        self.enter(badge, at);
    }

    /// Put back what the pending optimistic edge overwrote, the daemon having resolved the
    /// command that minted it a no-op. The one sanctioned badge write outside
    /// [`enter`](Self::enter): it *restores* a prior badge instead of entering a new one,
    /// which is exactly why it must not re-stamp `state_entered_at` — the card was never
    /// really in the transitional state, so its duration-in-state resumes where it left off.
    ///
    /// A no-op unless the card still wears the badge that was applied: a real daemon event
    /// that already settled the card is the truth, and a late no-op frame must not drag it
    /// back. Returns the badge it put back, `None` when it put nothing back (no pending
    /// edge, or one a real event already settled) — so the status line names a revert only
    /// when one really happened.
    fn revert_optimistic(&mut self) -> Option<Badge> {
        let edge = self.optimistic.take()?;
        if self.badge != edge.applied {
            return None;
        }
        self.badge = edge.badge;
        self.state_entered_at = edge.state_entered_at;
        self.started_at = edge.started_at;
        self.next_run_at = edge.next_run_at;
        Some(edge.badge)
    }

    /// Seed a card from config (badges/counters start empty; the service is `Starting`
    /// — arming — until `service_armed` lifts it to `idle`). The reconcile-`Added` path
    /// overrides the badge to `Stopped` for a service that is not auto-started.
    pub fn seed(name: impl Into<String>, trigger_label: impl Into<String>, confined: bool) -> Self {
        // The info-view `trigger_detail` defaults to the list label (the app's described
        // cadence, `Every 30s`); the app overwrites it with the expanded config-verbatim
        // string (ADR-0034), whose vocabulary deliberately differs.
        let trigger_label = trigger_label.into();
        Self {
            name: name.into(),
            trigger_detail: trigger_label.clone(),
            trigger_label,
            // Seeded empty; `seed_from_snapshot` / an `Added`/`Changed` fold stamps the real
            // structured sub-fields post-seed (like `trigger_detail`). Empty ⇒ the info view
            // renders the flat `trigger_detail` line.
            trigger_fields: Vec::new(),
            confined,
            // Seeded empty; `seed_from_snapshot` stamps the real group post-seed
            // (like `trigger_detail`), keeping this constructor 3-arg.
            group: String::new(),
            // Seeded empty; the render fallback covers it (🔹) until stamped.
            icon: String::new(),
            // Seeded empty; `seed_from_snapshot` / an `Added`/`Changed` fold stamps the real
            // sentence post-seed. Empty ⇒ the info view draws no `About` band.
            description: String::new(),
            // Seeded empty; `seed_from_snapshot` / an `Added`/`Changed` fold stamps the real
            // lane post-seed. Empty ⇒ the info view renders no `Queue` row.
            queue: String::new(),
            // Likewise seeded empty; the level rides the same metadata seams as the lane.
            // Empty ⇒ the `Queue` row shows the bare lane, with no parenthetical.
            queue_priority: String::new(),
            // And likewise `None` — "the daemon sent no parallelism" — which renders the
            // bare lane, exactly as an empty level does.
            queue_parallelism: None,
            badge: Badge::Starting,
            breadcrumb: String::new(),
            runs: 0,
            fail: 0,
            faulted_since_arm: false,
            crash_counted: false,
            errors: 0,
            in_flight_since: None,
            last_error: None,
            busy_total: Duration::ZERO,
            ok_busy_total: Duration::ZERO,
            log: LogRing::default(),
            // Disarmed until a busy service's backfill arms it with the tail it pushed.
            log_seam: LogSeam::default(),
            // Empty until a served-log backfill burst accumulates into it; drained by its
            // `last` frame.
            served_log_backfill: Vec::new(),
            trace: TraceTree::default(),
            // The peek snapshot is populated on demand by `refresh_peek` (heartbeat /
            // toggle-open); a bare seed holds none.
            peek: Vec::new(),
            orphan: false,
            stale: false,
            // The timing anchors are stamped to the launch/add instant by
            // `DashboardModel::seed` / the `Added` fold; a bare seed has none yet.
            started_at: None,
            state_entered_at: None,
            last_run: None,
            tokens_total: 0,
            turns_total: 0,
            cost_total: 0.0,
            // The next-run deadline and poller bit are stamped post-seed from the snapshot
            // (`seed_from_snapshot`) / the `Added`/`Changed` fold; a bare seed has neither.
            next_run_at: None,
            is_poller: false,
            // A fresh card is never poisoned; the `Crashed { poisoned }` fold and the
            // snapshot re-seed (`top.rs`) set it when a service is force-abandoned.
            poisoned: false,
            // Never active until the first in-run `apply_log`/`apply_trace` fold (live) or a
            // backfill `seed_activity` — a bare seed renders a blank `Liveness` cell.
            last_activity_at: None,
            // A card is a copy or a single service; only a family's row card carries a count.
            family: None,
            // No keypress has bet on this card yet.
            optimistic: None,
        }
    }

    /// Whether this card has a run a forced shutdown would interrupt — the card-level
    /// predicate behind [`in_flight_count`](DashboardModel::in_flight_count).
    /// A run is live iff `in_flight_since.is_some()` (set with `Badge::Busy` at
    /// `RunStarted`, cleared by `RunOk`/`RunFailed`); a card being stopped **mid-run**
    /// keeps that stamp while it wears `Badge::Stopping`, so it still counts. An
    /// idle/armed card stopped without ever running has `in_flight_since == None` and is
    /// excluded, as are `Crashed`/`Idle`/`Stopped` cards. Its second reader is
    /// [`queue_lanes`](DashboardModel::queue_lanes): a run in flight still holds its lane slot.
    fn is_in_flight(&self) -> bool {
        self.in_flight_since.is_some() && matches!(self.badge, Badge::Busy | Badge::Stopping)
    }

    /// Whether the service is **executing service-defined code right now** — its `init`
    /// (arming), a run (`run`), or its cleanup — as opposed to merely being alive. The
    /// render layer grows the default icon to the large diamond ([`card_icon`]) exactly
    /// while this holds, so the leftmost glyph strip answers "is anything running?" at a
    /// glance (deliberately redundant with the `▶ Busy` badge).
    ///
    /// The predicate is `Badge::Starting` (its `init` is arming) **or** `Badge::Stopping`
    /// (its cleanup drains) **or** `in_flight_since.is_some()` (a run is live). The run
    /// clause is byte-identical to
    /// [`liveness_cell`](crate::layout::liveness_cell)'s notion of "a run is running" (which
    /// gates its leaf-freeze) — it is set with `Badge::Busy` at `RunStarted` and cleared by
    /// `complete_run` on `RunOk`/`RunFailed` — so the icon size and the `▶ Busy {elapsed}`
    /// badge read one truth, not a third notion of busyness:
    ///
    /// - `Busy` → true: `RunStarted` sets `in_flight_since = Some` alongside the badge (the
    ///   sole `Busy` writer), so the run clause always covers it (locked by a unit test).
    /// - `Stopping` → true: its cleanup executes, twin of `Starting` — large through the
    ///   **whole** drain whether or not a run is still mid-flight. (The run clause still
    ///   separately carries any live run, e.g. a `Stopping` that interrupts a `Busy`.)
    /// - `Idle` / `Stopped` / `Crashed` → false: none carries `in_flight_since` and none is
    ///   `Starting`/`Stopping`.
    ///
    /// `Starting`/`Stopping` *extend* the run notion to the arming/cleanup phases, which have
    /// no run clock yet — a `Starting`/`Stopping` card's badge shows no `{elapsed}` while its
    /// icon is large. Reading only `badge`/`in_flight_since` (never `breadcrumb`/`StepEntered`),
    /// it cannot oscillate between workflow steps: large from run-start through run-settle,
    /// once each.
    pub(crate) fn is_executing(&self) -> bool {
        matches!(self.badge, Badge::Starting | Badge::Stopping) || self.in_flight_since.is_some()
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
    /// Jump the selection to the last visible row (`G`). The list is a **static** table, so
    /// `G` means the last row here — unlike a tail-able stream (log/tree), where `G` jumps to
    /// the live bottom and engages follow ([`LogBottom`](UiIntent::LogBottom)/
    /// [`TreeFollowFrontier`](UiIntent::TreeFollowFrontier)). `g` is uniformly first/top.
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
    /// Flip the overview's **busy lens** (`b`): keep only the services running something of
    /// their own ([`Badge::is_working`]) plus the `Crashed` alarm, or show the whole board
    /// again. A second axis beside the needle, not a replacement — it leaves the [`Filter`]
    /// exactly as it found it.
    FilterBusyToggle,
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
    /// the list view when no service is selected (mirrors [`TreeOpen`](UiIntent::TreeOpen)).
    InfoToggle,
    /// Leave the info view back to the list (`Esc` in the info view); a no-op elsewhere
    /// (mirrors [`TreeExit`](UiIntent::TreeExit)).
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
    /// Expand **every** group in the list view (`L`, the shifted twin of
    /// [`GroupExpand`](UiIntent::GroupExpand)): insert every group name into the `expanded`
    /// set, then re-settle the cursor. Acts only on the **group** `expanded` set — never on
    /// per-service run-tree state (a future service-activity peek), so bulk fold and a peek
    /// never fight. A no-op outside the list.
    GroupExpandAll,
    /// Collapse **every** group in the list view (`H`, the shifted twin of
    /// [`GroupCollapse`](UiIntent::GroupCollapse)): clear the `expanded` set (empty ⇒ all
    /// collapsed, the default), then re-settle the cursor onto the nearest visible row (a
    /// hidden member falls back to its group header). Acts only on the **group** `expanded`
    /// set — never on per-service run-tree state. A no-op outside the list.
    GroupCollapseAll,
    /// Flip the overview between the **flat** list (the boot default — every service a
    /// top-level, fully-qualified row with no group headers) and the grouped tree (`v`). The
    /// collapse set is neither read nor written by the flip, so grouped view returns exactly
    /// as it was left; the selected service survives the flip, and a selected group header
    /// (which has no flat counterpart) lands on its first member. A no-op outside the list.
    ViewToggle,
    /// Open the combined **run view** for the **selected** service (`o`, ADR-0071): enter
    /// `Run{name, focus: Tree}` from the list — a list-row header over a run-tree pane (top)
    /// and a live log pane (bottom), the tree pane focused. A no-op when no service is
    /// selected.
    TreeOpen,
    /// Leave the run view back to the list (`o`/`Esc` in the run view, ADR-0071); a no-op
    /// elsewhere.
    TreeExit,
    /// Swap which [`Pane`](crate::model::Pane) the run view **shows** (`Tab`, ADR-0076): flip
    /// between the full-screen log and the full-screen tree. A no-op outside the run view.
    RunFocusToggle,
    /// Toggle the run view's **log scope** (`s`, ADR-0071 slice C, ADR-0076): from the tree it
    /// scopes the log to the cursor's own node output **and** swaps to the log; from the log it
    /// toggles that scope off/on in place. Scoping is live off the cursor — moving the tree
    /// cursor re-scopes the log behind it. A no-op outside the run view. Either direction
    /// re-follows the log (`f`), so the new scope tails its latest output.
    RunScopeToggle,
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
    /// Jump the run-tree cursor to the first visible row (`g`, ADR-0068): also disengages
    /// follow (a manual move). A no-op outside the tree.
    TreeFirst,
    /// Toggle run-tree follow mode (`f`, ADR-0068): engage tracking of the live frontier,
    /// or freeze where the view sits. A no-op outside the tree.
    TreeFollowToggle,
    /// Jump the run-tree cursor to the frontier and engage follow (`G`, ADR-0068). A no-op
    /// outside the tree.
    TreeFollowFrontier,
    /// Expand every run-tree node (`L`, ADR-0068): clear the collapse set. A no-op outside
    /// the tree.
    TreeExpandAll,
    /// Collapse every run-tree parent (`H`, ADR-0068): collapse every node with children.
    /// A no-op outside the tree.
    TreeCollapseAll,
}

/// One row of the collapsible tree view (ADR-0066): a **group header**, a **service**
/// nested under one, that service's activity **peek**, or — beneath the whole tree — the
/// `Queues` section's header and its lane rows (ADR-0025's 2026-09-06 amendment). This is
/// the flattened sequence selection indexes over — group and lane rows are selectable (you
/// can press a key on one), but [`selected_card`] returns `None` on either. The layer that
/// renders it ([`crate::layout`]) projects each variant onto a neutral row; the pure model
/// owns the flattening so the "row *n* is row *n*" invariant lives in exactly one place.
///
/// [`selected_card`]: DashboardModel::selected_card
#[derive(Debug, Clone, Copy)]
pub enum VisibleRow<'a> {
    /// A group header: its **full path**, how deep it sits, how many services its whole
    /// subtree holds under the active filter, and whether it is collapsed. A group name is
    /// never empty — an empty-group service (bare, un-namespaced) is a
    /// [`VisibleRow::Service`] root row, not a header.
    Group {
        /// The group's **full path** (`a::b`, always non-empty) — the identity the collapse
        /// set, the rollup and the fan-out all key on. The renderer displays only its last
        /// segment; the ancestors are the indent.
        name: &'a str,
        /// How deep this header sits: `0` for a root namespace, one more per `::` segment.
        depth: usize,
        /// How many **visible** (filtered) services the whole subtree holds — transitive, so a
        /// parent's rollup, a group operator's fan-out and the blast radius the confirm modal
        /// titles (`Start 4 services?`) all describe one set. Nothing in the list spells the
        /// number: neither the header row nor the footer draws a count.
        members: usize,
        /// Whether the group is collapsed (its whole subtree hidden).
        collapsed: bool,
        /// Whether this is the last visible child of its parent, so the renderer draws a
        /// `└─` connector instead of `├─`. Moot (and `true`) at `depth == 0`.
        last: bool,
    },
    /// A service row. Usually nested under a group; `last` marks the final visible child of
    /// its parent, so the renderer draws a `└─` connector instead of `├─`. At `depth == 0`
    /// (an un-namespaced service, ADR-0066 amendment) it has no parent group, so it carries
    /// no connector — only the view-keyed lead (`layout::top_level_lead`): the group header's
    /// chevron lead-in in the grouped tree, so its icon shares the group-icon column, and
    /// nothing in the flat overview, which draws no group header. `last` is then moot.
    Service {
        /// The card this row renders.
        card: &'a CardModel,
        /// How deep this row sits: `0` for a bare (un-namespaced) service, else one more
        /// than its parent header's depth.
        depth: usize,
        /// Whether this is the last visible child of its parent. Ignored at `depth == 0`.
        last: bool,
    },
    /// A **non-selectable** activity-peek row emitted beneath an expanded service: one line of
    /// its recent trace/narration (`<kind-glyph> <label> <detail>` + the OUT/TOOK/ST rail),
    /// or the dim-italic [`PEEK_EMPTY`] placeholder when the service has no captured activity.
    /// The cursor skips these
    /// ([`is_selectable`]); [`depth`](Self::Peek::depth)/[`last`](Self::Peek::last)
    /// carry the parent service's tree position so the renderer indents the peek one level
    /// under it (blank/continuation guide + body bar).
    ///
    /// [`is_selectable`]: DashboardModel::is_selectable
    Peek {
        /// The activity line to render, borrowed from the parent card's cached
        /// [`peek`](CardModel::peek) snapshot — `Some(line)` for a real node (its label +
        /// OUT/TOOK/ST rail facts), or `None` for the [`PEEK_EMPTY`] placeholder (no captured
        /// activity). The layout width-budgets the label, appends the rail, and renders the
        /// `None` case as the dim+**italic** placeholder.
        line: Option<&'a treeview::PeekLine>,
        /// The parent service's depth. `0` (a bare, un-namespaced row — no connector) indents
        /// the peek by just the body bar, not a guide column + body bar; deeper, the peek
        /// draws one guide column per ancestor plus its parent's own.
        depth: usize,
        /// Whether the parent service is the **last** visible child of its parent — so the
        /// renderer drops the `│` continuation guide (blank) to the left of the peek's
        /// body bar. Moot when [`depth`](Self::Peek::depth) is `0`.
        last: bool,
        /// The measured display width of the parent service's rendered icon
        /// ([`card_icon`](crate::layout::card_icon)) — carried so the layout can reserve it in
        /// the peek gutter without re-deriving the card, so the peek's `▏` body bar descends from
        /// the parent **icon**'s last cell (a 2-cell diamond reserves one extra cell, a 1-cell
        /// custom icon none).
        icon_width: usize,
    },
    /// The **non-selectable** blank row separating the service tree from the `Queues`
    /// section — emitted immediately above [`QueuesHeader`](Self::QueuesHeader), and only
    /// when a service/group row precedes it (a board whose whole tree is hidden behind a `/`
    /// needle opens on the header, never on a blank line).
    ///
    /// It costs one body row on a short terminal, and that is what buys the section its edge:
    /// without it the bold `Queues` word butts against the last service and reads as one more
    /// tree row. It is a genuine row in the flattened sequence and one screen line, so both
    /// grid-escaping overpaint passes keep their `1 + (d - offset)` arithmetic
    /// (`shell::render_peek_rails`, `shell::render_queue_rows`).
    ///
    /// Non-selectable — but the `is_selectable` predicate is a `matches!` over the selectable
    /// variants, not an exhaustive match, so nothing forces a new variant to be named there.
    /// It names this one deliberately.
    Spacer,
    /// The **non-selectable** `Queues` section header, emitted once beneath the last
    /// service/group row when the board holds at least one lane, under the blank
    /// [`Spacer`](Self::Spacer) that separates it from the tree. Carries no data — the
    /// renderer spells the word.
    QueuesHeader,
    /// One **queue lane** row (the section beneath [`QueuesHeader`](Self::QueuesHeader)),
    /// folded from the cards on the lane by [`queue_lanes`]: the lane's live width plus who
    /// is on it right now. Selectable — it is what `h`/`l` move — but it is not a card, so
    /// every operator verb is inert on it.
    ///
    /// [`queue_lanes`]: DashboardModel::queue_lanes
    Queue {
        /// The lane's canonical name (`ops::gpu`), borrowed from a member card's
        /// [`queue`](CardModel::queue) — the row's identity across a reload.
        lane: &'a str,
        /// The lane's live parallelism, the `max` over its members'
        /// [`queue_parallelism`](CardModel::queue_parallelism) so one card holding `None`
        /// cannot blank the row (`Option`'s own `Ord` ranks `None` below every width).
        /// `None` ⇒ no member reported one.
        parallelism: Option<u32>,
        /// How many lane-mates hold a slot right now: those badged `Busy` **or**
        /// `Checking` (a claim-bearing forge trigger acquires the lane before it polls and
        /// holds it across its own run), **or** with a run in flight under `Stopping` (a stop
        /// that lands mid-run keeps the slot until the run settles).
        held: usize,
        /// How many lane-mates are badged `Queued` — waiting at the lane's door.
        waiting: usize,
    },
}

/// One lane of the `Queues` section: the lane and the board's live reading of it — what
/// [`queue_lanes`](DashboardModel::queue_lanes) folds and [`VisibleRow::Queue`] mirrors onto
/// a row. `Copy` borrows throughout, like the row set itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueLane<'a> {
    /// The lane's canonical name.
    pub(crate) lane: &'a str,
    /// The lane's live parallelism (the `max` over its members), `None` when no member
    /// reported one.
    pub(crate) parallelism: Option<u32>,
    /// Lane-mates holding a slot (`Busy` or `Checking`, or with a run in flight).
    pub(crate) held: usize,
    /// Lane-mates waiting at the door (`Queued`).
    pub(crate) waiting: usize,
}

/// A folded rollup of a group's **visible** members (ADR-0066/ADR-0064), the source of a
/// group header row's aggregate `Liveness` cell. **Pure** and **clock-free**: it returns the
/// oldest member `in_flight_since` as an `Instant`, never an elapsed duration, so the layout
/// owns the clock (the ADR-0025 boundary) exactly as the per-service `liveness_cell` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRollup {
    /// Whether any member is [`Crashed`](Badge::Crashed) — the **only** state a group
    /// header surfaces (its `✕ Crashed` badge). There is deliberately no busy/idle/stopped
    /// aggregate (ADR-0064): health is the exception, not the resting state, so a crash is
    /// the one thing that must survive a collapse.
    pub any_crashed: bool,
    /// The **most recent** member [`last_activity_at`](CardModel::last_activity_at) — the
    /// group `Last Activity` cell's age answers "this group was last alive X
    /// ago". The *max* instant over members (the newest last-output time), the mirror of
    /// [`oldest_in_flight_since`](Self::oldest_in_flight_since)'s *min*; `None` when no member
    /// has ever been active. Clock-free — the layout ages it against `now`.
    pub latest_activity: Option<Instant>,
    /// The **earliest** member [`in_flight_since`](CardModel::in_flight_since), i.e. the
    /// **longest-running** member. It no longer renders an elapsed (a member's run clock rides
    /// its own `▶ Busy` badge, and a header carries no badge); it now only tells the group
    /// `Last Activity` cell that *a* member is in flight, gating the leaf-freeze/blank. `None`
    /// when no member is in flight.
    pub oldest_in_flight_since: Option<Instant>,
    /// Whether **any** member has an executing command/tool leaf open right now (the OR of
    /// members' [`TraceTree::has_open_leaf`](crate::tracetree::TraceTree::has_open_leaf)) —
    /// freezes the rollup's silent-age facet, exactly as a service row freezes its own, so a
    /// group with a silently-busy member doesn't climb a spurious age.
    pub any_leaf_open: bool,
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
    pub(crate) fn is_typing(&self) -> bool {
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

/// Which **pane** of the combined run view (ADR-0071) is **shown**, full-screen, and owns the
/// keys: the run **tree** or the flat **log**. Exactly one pane is on screen at a time
/// (ADR-0076); `Tab` swaps it. The pane that is not focused is not drawn at all — though its
/// view is still built every frame, so its scroll clamp and the log's physical-row eviction
/// stay honest behind the shown pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// The run-tree pane.
    Tree,
    /// The flat-log pane.
    Log,
}

/// Which view the dashboard is showing: the service **list** (the default, ADR-0025), a
/// single service's static **info** page (ADR-0030), or the combined **run** view
/// (ADR-0071) — a pinned list-row header over one full-screen [`Pane`], the log or the
/// tree (ADR-0076). `o` opens the run view from the list; `i` opens info. Pure state —
/// the shell reads it to pick which renderable to draw and which key table to translate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// The full-height service list (ADR-0025).
    #[default]
    List,
    /// A single service's static info/detail page (ADR-0030).
    Info {
        /// The service whose detail is shown.
        service: String,
    },
    /// The combined **run** view for one service (ADR-0071): a list-row header over exactly
    /// one full-screen [`Pane`] (ADR-0076) — the flat **log** or the run **tree**
    /// ([`TraceTree`](crate::tracetree::TraceTree), navigable/collapsible). Subsumes the old
    /// standalone tree (ADR-0068) and log (ADR-0027) views into two panes of one view.
    Run {
        /// The service whose run tree + log are shown.
        service: String,
        /// Which pane is drawn and owns the scroll/nav keys (`Tab` swaps it).
        focus: Pane,
    },
}

impl ViewMode {
    /// The service being logged, if the run view is open (either pane focused) — the log
    /// pane renders regardless of focus, so this resolves for either [`Pane`].
    pub(crate) fn log_service(&self) -> Option<&str> {
        match self {
            ViewMode::Run { service, .. } => Some(service.as_str()),
            ViewMode::List | ViewMode::Info { .. } => None,
        }
    }

    /// Whether the **log pane** is focused in the run view — the pane-focus predicate the
    /// `Log*` nav guards read (retargeted from the old standalone-view predicate, ADR-0071).
    pub(crate) fn is_log(&self) -> bool {
        matches!(
            self,
            ViewMode::Run {
                focus: Pane::Log,
                ..
            }
        )
    }

    /// The service being detailed, if in the info view (ADR-0030).
    pub(crate) fn info_service(&self) -> Option<&str> {
        match self {
            ViewMode::Info { service } => Some(service.as_str()),
            ViewMode::List | ViewMode::Run { .. } => None,
        }
    }

    /// Whether the info view is active (ADR-0030).
    pub(crate) fn is_info(&self) -> bool {
        matches!(self, ViewMode::Info { .. })
    }

    /// The service whose run tree is shown, if the run view is open (either pane focused) —
    /// the tree pane renders regardless of focus, so this resolves for either [`Pane`]
    /// (intentionally diverging from [`is_tree`](Self::is_tree), which is focus-scoped).
    pub(crate) fn tree_service(&self) -> Option<&str> {
        match self {
            ViewMode::Run { service, .. } => Some(service.as_str()),
            ViewMode::List | ViewMode::Info { .. } => None,
        }
    }

    /// Whether the **tree pane** is focused in the run view — the pane-focus predicate the
    /// `Tree*` nav guards read (retargeted from the old standalone-view predicate, ADR-0071).
    pub(crate) fn is_tree(&self) -> bool {
        matches!(
            self,
            ViewMode::Run {
                focus: Pane::Tree,
                ..
            }
        )
    }

    /// Whether the combined run view is open, regardless of which [`Pane`] is focused
    /// (ADR-0071) — the draw dispatch reads this to route to the split renderer.
    pub(crate) fn is_run(&self) -> bool {
        matches!(self, ViewMode::Run { .. })
    }

    /// The focused [`Pane`] when the run view is open, else `None` (ADR-0071).
    pub(crate) fn run_focus(&self) -> Option<Pane> {
        match self {
            ViewMode::Run { focus, .. } => Some(*focus),
            ViewMode::List | ViewMode::Info { .. } => None,
        }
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
pub(crate) enum LogScroll {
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
    pub(crate) fn is_following(&self) -> bool {
        matches!(self, LogScroll::Following)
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
    pub(crate) fn top_line(&self, lines: usize, viewport: usize) -> usize {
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
/// newest-opened node — greatest id — tracked as it opens; no stored offset to go stale) or
/// [`Frozen`](TreeScroll::Frozen) at a specific top row. The old `{top, follow}` pair
/// could encode a meaningless "following with a stale top"; this cannot. The frontier
/// resolution + clamp math live on the model (they read the flattened walk), so this
/// carries only the discriminant plus the frozen offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TreeScroll {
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
    pub(crate) fn is_following(&self) -> bool {
        matches!(self, TreeScroll::Following)
    }
}

/// Where the service `name` sorts under the daemon's post-reload **config order**
/// `order` — its position in the list, or `usize::MAX` for a name the config no longer
/// names (an orphan: removed from config but still running). Paired with a **stable** sort
/// that gives the one rule both order-normalizing surfaces share: configured services in
/// config order, unconfigured ones last in their existing relative order. An orphan has no
/// config position and ADR-0066 orders by config, so it cannot be placed among the
/// configured names; sorting it last is the one statement of that both surfaces make.
///
/// Shared by the client's [`DashboardModel::apply_config_order`] (the live fold) and the
/// daemon's attach-snapshot registry, so a reconnect after a reload-add cannot render an
/// order the live view does not.
pub fn config_order_rank(order: &[String], name: &str) -> usize {
    order.iter().position(|n| n == name).unwrap_or(usize::MAX)
}

/// The half-page scroll step (`Ctrl-U`/`Ctrl-D`) for a `viewport` of rows: half the
/// viewport, at least one line so a zero/one-row viewport still moves.
fn half_page(viewport: usize) -> usize {
    (viewport / 2).max(1)
}

/// How many **physical rows** an evicting push drops from the *front* of the (optionally
/// scoped) log view (ADR-0042 physical-row accounting; ADR-0071 slice C scope). The ring is
/// at capacity, so the front line `L0` is about to drop.
///
/// - **Unscoped** (`scope == None`): `L0`'s `wrap_rows`, plus `1` when the surviving front
///   (`L1`, or the incoming line for a capacity-1 ring) begins a new civil day — the
///   between-marker before it collapses into the persistent leading marker (which itself
///   cancels, re-synthesized at the new head). Same-day unwrapped lines give `1`, the
///   pre-scope behaviour.
/// - **Scoped** to `s`: if `L0` is *not* that node's line it is invisible to the scoped view,
///   so the scoped front is unchanged → `0`. Otherwise the same formula over the **scoped**
///   subsequence: `L0`'s rows plus the marker delta against the next *in-scope* survivor (the
///   next in-scope ring entry, else the incoming line when it is in scope, else `L0`'s own
///   date so the delta cancels).
fn front_evicted_rows(
    ring: &LogRing,
    incoming: &LogEntry,
    width: usize,
    scope: Option<u64>,
) -> usize {
    // A capacity ring is non-empty, but stay total if it somehow isn't.
    let Some(l0) = ring.iter().next() else {
        return 1;
    };
    let in_scope = |e: &LogEntry| scope.is_none_or(|s| e.node == Some(s));
    // The evicted front line isn't in the scoped view → it drops no scoped rows.
    if !in_scope(l0) {
        return 0;
    }
    // The date that heads the scoped view after `L0` evicts: the next in-scope survivor's,
    // else the incoming line's when it is in scope, else `L0`'s own (delta cancels).
    let next_date = ring
        .iter()
        .skip(1)
        .find(|e| in_scope(e))
        .or_else(|| in_scope(incoming).then_some(incoming))
        .map_or_else(|| civil_date(&l0.stamp), |e| civil_date(&e.stamp));
    wrap_rows_of(l0, width) + (next_date != civil_date(&l0.stamp)) as usize
}

/// The full-page scroll step (`PageUp`/`PageDown`) for a `viewport` of rows: a whole
/// viewport, at least one line.
fn full_page(viewport: usize) -> usize {
    viewport.max(1)
}

/// The namespace separator a group path is built from (ADR-0072/ADR-0073): the boundary
/// [`build_rows`](DashboardModel::build_rows) buckets on, [`in_subtree`] tests against, and
/// the ancestor walks step back over.
pub(crate) const SEP: &str = "::";

/// The v2 separator between a member's package and its name (`alpha.svc`, lang-v2 §3.6). The
/// package is the member's whole group path: packages are flat (§20.3), so this separator only
/// ever follows a whole group and never splits one. A pool copy's `.N` suffix (§12.5,
/// `selfdev.develop.0`) is therefore part of the leaf, never a group level.
pub(crate) const PACKAGE_SEP: char = '.';

/// Whether the group path `group` lies in the subtree rooted at the group path `path` — the
/// node itself, or any descendant (`a::b` is in `a`'s subtree; `ab` is not). The single
/// predicate behind every transitive fold, so a header's rollup
/// ([`group_rollup`](DashboardModel::group_rollup)) and a group operator's fan-out
/// ([`selected_targets`](DashboardModel::selected_targets)) can never describe different sets.
fn in_subtree(group: &str, path: &str) -> bool {
    group == path
        || group
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with(SEP))
}

/// Whether a flattened list row is a **selectable** selection target: a group header, a
/// service or a queue-lane row, but **not** an activity peek ([`VisibleRow::Peek`]), the
/// section's blank [`Spacer`](VisibleRow::Spacer) nor the
/// [`Queues`](VisibleRow::QueuesHeader) section header — the cursor jumps over all three to
/// the next selectable row, which is what makes `j` from the last service land straight on
/// the first lane with no special case in [`DashboardModel::move_selection`]. The single
/// predicate behind the index-domain skip ([`nearest_selectable`]).
///
/// This is a `matches!` over the selectable variants, not an exhaustive match, so a new
/// variant defaults to non-selectable **silently** — which is why the three excluded ones are
/// named above rather than left to the compiler.
fn is_selectable(row: &VisibleRow) -> bool {
    matches!(
        row,
        VisibleRow::Group { .. } | VisibleRow::Service { .. } | VisibleRow::Queue { .. }
    )
}

/// The **identity** of a selectable list row (ADR-0025) — what the list cursor holds
/// instead of an index, so a row-count change *above* it (a heartbeat peek refresh, a
/// reload, a filter's force-expand) cannot move it onto another service. `Group` carries
/// the group's **full path** (`a::b`, the spelling [`UiState::expanded`] keys on);
/// `Service` carries the card's **qualified** name (globally unique — leaf names are not).
/// `Queue` carries the lane's canonical name, so the cursor holds a lane across a reload
/// exactly as it holds a service. An activity peek ([`VisibleRow::Peek`]), the section's
/// blank [`Spacer`](VisibleRow::Spacer) and the `Queues` section header have no identity:
/// none of the three is selectable ([`is_selectable`]), so [`row_key`] returns `None` for
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKey {
    /// A group header, keyed by its full path.
    Group(String),
    /// A service row, keyed by its qualified name.
    Service(String),
    /// A queue-lane row, keyed by the lane's canonical name.
    Queue(String),
}

/// The list cursor: the [`RowKey`] it sits on, plus the row index that key last resolved
/// to. `None`/`0` is the boot state (before [`DashboardModel::select_initial`] runs) and
/// the empty-set state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Selection {
    /// The row identity the cursor sits on; `None` only for an empty row set.
    key: Option<RowKey>,
    /// Where `key` last resolved to. Refreshed only when the cursor is *deliberately*
    /// moved (a navigation key, boot, `h`/`l`), so after an ambient row shift it names
    /// where the row **was** — which is fine, because it is consulted only by the
    /// resolver's positional last resort, reached when the keyed row is gone anyway.
    row: usize,
}

/// One step of list-cursor navigation — the four [`UiIntent`] select arms in the domain
/// [`DashboardModel::move_selection`] works in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectStep {
    /// One row up (`k`/`↑`), clamped at the top; no wrap.
    Up,
    /// One row down (`j`/`↓`), clamped at the bottom; no wrap.
    Down,
    /// The first visible row (`g`), and the boot placement.
    First,
    /// The last visible row (`G`).
    Last,
}

/// The [`RowKey`] of a flattened row, or `None` for a non-selectable activity peek, the
/// section's blank spacer or the `Queues` header — the row→identity half of
/// [`is_selectable`].
fn row_key(row: &VisibleRow) -> Option<RowKey> {
    match row {
        VisibleRow::Group { name, .. } => Some(RowKey::Group((*name).to_string())),
        VisibleRow::Service { card, .. } => Some(RowKey::Service(card.name.clone())),
        VisibleRow::Queue { lane, .. } => Some(RowKey::Queue((*lane).to_string())),
        VisibleRow::Peek { .. } | VisibleRow::Spacer | VisibleRow::QueuesHeader => None,
    }
}

/// The index of the nearest **selectable** row to `from` in `rows`, searching the preferred
/// direction first (`prefer_down`), then the other, and finally returning `from` itself when no
/// selectable row exists (an all-peek list is impossible — a peek always follows a service — so
/// this fallback is only reached by an empty/degenerate input). The index-domain fallback the
/// cursor lands on when its [`RowKey`] has vanished from the row set entirely
/// ([`resolve_selection`](DashboardModel::resolve_selection)'s last resort), and the settle a
/// raw navigation step takes so `j`/`k` jump **over** a peek block.
fn nearest_selectable(rows: &[VisibleRow], from: usize, prefer_down: bool) -> usize {
    if is_selectable(&rows[from]) {
        return from;
    }
    let down = ((from + 1)..rows.len()).find(|&i| is_selectable(&rows[i]));
    let up = (0..from).rev().find(|&i| is_selectable(&rows[i]));
    let (first, second) = if prefer_down { (down, up) } else { (up, down) };
    first.or(second).unwrap_or(from)
}

/// Whether a node kind is a body-capable **leaf** (`Cmd`/`Tool`, ADR-0068) — the kinds whose
/// own output the run-tree can reveal beneath them. A `Workflow`/`Agent`/other kind expands
/// to its children, never a body.
fn body_capable(kind: afkd_engine::trace::NodeKind) -> bool {
    use afkd_engine::trace::NodeKind;
    matches!(kind, NodeKind::Cmd | NodeKind::Tool)
}

/// The **pure** local UI state the model owns: the selected visible row and the
/// [`Filter`]. Selection is a row **identity** ([`RowKey`]), resolved to an index over the
/// **currently visible (filtered)** rows on every read — the shell renders through that
/// resolution, never holding the state itself (ADR-0025: selection/filter live in the pure
/// core).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiState {
    /// The list cursor: the row identity it sits on, never an index. Resolved through
    /// [`DashboardModel::resolve_selection`] on every query.
    selected: Selection,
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
    /// The most recent list-view **full content width** (the whole region the fixed columns +
    /// gaps + flex `Service` fill — now the full terminal width, no highlight gutter carved off),
    /// stamped by the shell each frame via [`DashboardModel::set_list_content_width`]. The
    /// activity-peek renderer reads it as the full-width budget so a real peek line right-flushes
    /// its OUT/TOOK/ST rail to the list's right edge (the label shedding to `…` first) like the
    /// run tree, and the shell overpaints the finished line into a rect of this width. The list
    /// twin of [`log_content_width`](Self::log_content_width); `0` (before the first draw) budgets
    /// to nothing (the layout saturates).
    list_content_width: usize,
    /// The client's civil clock (`hh:mm:ss`), stamped by the shell each frame via
    /// [`DashboardModel::set_civil_now`] just like [`list_content_width`](Self::list_content_width).
    /// The activity-peek renderer reads it as the `now` a **running** node's ticking TOOK is
    /// measured against (`now − at`), so a live peek advances on the 1 Hz heartbeat without
    /// threading a clock into the clock-free `refresh_peek`/`apply_intent` path. `None` before
    /// the first `draw_list` (the layout then anchors the TOOK on the node's own `at`, reading
    /// ~`0.0s` for a running node for at most one frame — self-correcting).
    list_civil_now: Option<StampTime>,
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
    /// The set of **expanded** group **paths** in the collapsible tree view (ADR-0066): the
    /// full `a::b` identity of a header, so a nested namespace and a same-named root group
    /// fold independently, and a descendant's remembered state survives its ancestor's fold
    /// (absent ⇒ collapsed, so a subtree is only visible while every ancestor is expanded).
    /// Client-owned and never persisted to disk, never seeded from config — but, under
    /// `afkd top`, **daemon-held across a reconnect** (ADR-0066 amendment): the app pushes
    /// the set to the daemon whenever it changes ([`view_state`](DashboardModel::view_state))
    /// and re-seeds it from the attach snapshot
    /// ([`restore_view_state`](DashboardModel::restore_view_state)), so a re-attach — which
    /// otherwise reseeds the model wholesale into a fresh, fully-collapsed `UiState` —
    /// restores the groups the user had open. The daemon holds it in memory only, so a
    /// daemon **restart** legitimately loses it and the board boots collapsed. A group
    /// **absent** from the set is collapsed, so a fresh `UiState::default()` (an empty set)
    /// is fully collapsed; a restored name no service/group carries is inert (the set is
    /// lookup-only, so it can never emit a row). A reload fold never touches the set, so an
    /// expand survives a reload within the session.
    /// A top-level (bare, un-namespaced) service has no group name and never enters the set — its
    /// collapse keys are inert. Mutated only through
    /// [`toggle_collapse`](UiState::toggle_collapse); queried through
    /// [`is_collapsed`](UiState::is_collapsed).
    expanded: BTreeSet<String>,
    /// The set of service names whose **activity peek** is expanded (the third expand level):
    /// each such service shows up to [`PEEK_LINES`] non-selectable activity rows beneath it.
    /// Mirrors [`expanded`](Self::expanded)'s model — client-owned, never persisted to
    /// disk, but carried to the daemon and back across a reconnect (ADR-0066 amendment), so
    /// a re-attach reopens the peeks that were open; a daemon restart loses them. A service
    /// **absent** is closed (the default), so a fresh `UiState` boots with every peek closed,
    /// and a restored name no service carries is inert. A collapsed group hides its members'
    /// rows *and* their peek rows, but the set
    /// persists, so re-expanding the group restores the peeks. Mutated only through
    /// [`toggle_peek`](Self::toggle_peek); queried through [`is_peeked`](Self::is_peeked).
    peeked: BTreeSet<String>,
    /// Whether the overview renders the **grouped** tree — one header per namespace segment
    /// over its members — instead of the default flat list, in which every service is a
    /// top-level row spelled fully qualified with no group headers at all. A pure display
    /// choice read by [`build_rows`](DashboardModel::build_rows), so both the visible set and
    /// the [`expanded_rows`](DashboardModel::expanded_rows) measurement follow it. `false`
    /// (flat) is the boot default, so the first frame of a namespaced config is services and
    /// badges rather than folded headers; the tree is the opt-in half of `v`.
    ///
    /// It deliberately never reads or writes [`expanded`](Self::expanded): flat view ignores
    /// the collapse set, and grouped view finds it exactly as it left it. It does, however,
    /// travel with that set — it is carried in
    /// [`view_state`](DashboardModel::view_state) and so is daemon-held under `afkd top` and
    /// restored on re-attach, the coarser choice riding beside the fold rather than being
    /// forgotten while the fold survives.
    grouped: bool,
    /// Whether the overview is **lensed to the busy services** (`b`): with it set, only the
    /// cards [running something of their own](Badge::is_working) — `Starting`/`Busy`/
    /// `Stopping` — plus the `Crashed` alarms survive
    /// [`visible_cards`](DashboardModel::visible_cards); `Idle`, `Queued`, `Checking` and
    /// `Stopped` all drop out. `false` (the whole board) is the boot default.
    ///
    /// A second, independent axis beside the `/` needle rather than a replacement for it:
    /// the needle matches names, the lens matches state, and a card must satisfy both. Like
    /// [`grouped`](Self::grouped) it is a pure display choice that never reads or writes
    /// [`expanded`](Self::expanded) — though, like a non-empty needle, it force-expands the
    /// groups that survive it so a busy member inside a folded group is shown. It travels in
    /// [`view_state`](DashboardModel::view_state), so a reconnect comes back lensed.
    busy_only: bool,
    /// The **explicit** collapse overrides in the run-tree view (ADR-0068 amendment),
    /// `id → collapsed?`. A node **absent** from the map reads its per-kind default — an
    /// `Agent` is collapsed (its tool subtree is opt-in detail), everything else expanded —
    /// and a default-collapsed agent whose subtree failed auto-expands so a `✗` is never
    /// hidden ([`treeview::is_row_collapsed`]). An entry is the user's own choice in either
    /// direction (`true` = collapsed-anyway, `false` = expanded-anyway), which wins over both
    /// the default and the failure auto-expand — so once you open an agent it stays open
    /// across streaming frames. Per-session and client-side; cleared each time the run view
    /// is (re)entered ([`enter_run_view`](DashboardModel::enter_run_view)) so it lands at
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
    /// Whether the run view's **log pane** is scoped to the tree cursor's node (ADR-0071 slice
    /// C, `s`). When set, the log pane renders only the [`tree_cursor`](Self::tree_cursor)
    /// node's own output (the [`node_entries`](crate::logring::LogRing::node_entries) filter the
    /// tree body rows fold) instead of the whole service, and its title reads `Log · <node>`
    /// rather than `Log · all`. The scope is resolved **live off the cursor**, so moving the
    /// tree cursor makes the log pane follow with no extra state. Reset to `false` (show-all) on
    /// every (re)enter of the run view ([`enter_run_view`](DashboardModel::enter_run_view)), so
    /// the log opens showing everything.
    log_scoped: bool,
}

impl UiState {
    /// The filter state (the single source of truth for filtering).
    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    /// The current view mode (list or a service's log, ADR-0027).
    pub fn view(&self) -> &ViewMode {
        &self.view
    }

    /// The log view's scroll/follow state (ADR-0027).
    pub(crate) fn log_scroll(&self) -> &LogScroll {
        &self.log_scroll
    }

    /// The run-tree view's scroll/follow state (ADR-0068).
    pub(crate) fn tree_scroll(&self) -> &TreeScroll {
        &self.tree_scroll
    }

    /// Stamp the cursor onto an already-resolved row: its identity plus the index it
    /// resolved to. The caller has hold of the rows and has bounded `row`, so this is a
    /// plain store — every *deliberate* cursor move (a navigation key, boot, `h`/`l`)
    /// ends here. See [`DashboardModel::move_selection`].
    fn select_key(&mut self, key: RowKey, row: usize) {
        self.selected = Selection {
            key: Some(key),
            row,
        };
    }

    /// Drop the cursor's identity (an empty row set): the resolver then reports `0`.
    fn clear_selection(&mut self) {
        self.selected = Selection::default();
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

    /// Whether the service `name`'s activity peek is expanded (the third expand level). A
    /// service absent from the [`peeked`](Self::peeked) set is closed (the default).
    fn is_peeked(&self, name: &str) -> bool {
        self.peeked.contains(name)
    }

    /// Toggle the service `name`'s activity peek: a present (open) peek is removed (close), an
    /// absent (closed) one is inserted (open). The peek twin of
    /// [`toggle_collapse`](Self::toggle_collapse).
    fn toggle_peek(&mut self, name: String) {
        if !self.peeked.remove(&name) {
            self.peeked.insert(name);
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

    /// Collapse every group at once (`H`, ADR-0066): clear the `expanded` set so an empty
    /// set leaves every group at its collapsed default. The bulk twin of
    /// [`set_collapsed`](Self::set_collapsed) — one code path over the same set, not a
    /// parallel structure.
    fn collapse_all_groups(&mut self) {
        self.expanded.clear();
    }
}

/// The dashboard's **view state** lifted out of [`UiState`]: the expanded group paths, the
/// services whose activity peek is open, whether the overview is grouped, and whether it is
/// lensed to the busy services (ADR-0066 amendment, ADR-0025 amendment). The one piece of UI
/// state that leaves the client — under `afkd top` the app
/// pushes it to the daemon on every change and restores it from the attach snapshot, so a
/// reconnect no longer boots back on the flat board with its folds forgotten.
///
/// Deliberately serde-free: `afkd-tui` carries no wire types, so the app converts to and from
/// its own `proto::ViewState` at the seam (as it already does for the trace/log seams). Both
/// vectors are in `BTreeSet` order (sorted, deduped), so `==` is a well-defined change test
/// for the push dedupe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewState {
    /// The expanded group paths (absent ⇒ collapsed).
    pub expanded: Vec<String>,
    /// The service names whose activity peek is open (absent ⇒ closed).
    pub peeked: Vec<String>,
    /// Whether the overview renders the grouped tree instead of flat (`false` ⇒ flat, the
    /// boot default).
    pub grouped: bool,
    /// Whether the overview is lensed to the services that are working or crashed
    /// (`false` ⇒ the whole board, the boot default).
    pub busy_only: bool,
}

/// How long a [`Flash`] stays visible before it auto-expires (R1). A single tunable
/// constant, mirroring [`SAMPLE_CADENCE`](crate::shell)'s role in the shell: a ~3–4 s band
/// is long enough to read a one-line reload summary, short enough that it gets out of the
/// way.
pub(crate) const FLASH_TIMEOUT: Duration = Duration::from_secs(4);

/// A transient one-line message surfaced in the footer (an ack, a refusal, a reload
/// verdict). The line itself is a [`Notice`] — data, rendered by its one renderer — so no
/// poster can mint a raw status string.
///
/// A flash auto-expires once [`FLASH_TIMEOUT`] has elapsed since `posted_at`.
#[derive(Debug, Clone)]
pub struct Flash {
    /// The line to show.
    pub notice: Notice,
    /// When it was posted.
    pub posted_at: Instant,
}

/// Which verb a raised [`PendingConfirm`] would carry out on `y`. The confirm modal is a
/// single **verb-carrying** surface (ADR-0026): the same key handling, precedence, and
/// render path serve the force-stop `x`-twice gate and every operator fan-out that would
/// act on >1 service (`s`/`x`/`t`/`r` on a group), with the verb selecting the modal's
/// wording and the emitted wire command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmVerb {
    /// Force-abandon `Stopping` services (the second `x`). No skipped line.
    Force,
    /// Run a group's idle members (`t` on a group of >1 eligible).
    Run {
        /// The count of selected members that were **not** eligible (`can_run()` was false),
        /// rendered as a bare `N skipped` line so the shorter list does not read as a bug.
        skipped: usize,
    },
    /// Start a group's stopped/crashed members (`s` on a group of >1 eligible).
    Start {
        /// The count of selected members that were **not** eligible, as on [`Run`](Self::Run).
        skipped: usize,
    },
    /// Stop a group's running members (`x` on a group of >1 eligible, none of them already
    /// `Stopping` — a stuck member takes the [`Force`](Self::Force) arm instead).
    Stop {
        /// The count of selected members that were **not** eligible, as on [`Run`](Self::Run).
        skipped: usize,
    },
    /// Restart a group's members (`r` on a group of >1 eligible).
    Restart {
        /// The count of selected members that were **not** eligible, as on [`Run`](Self::Run).
        skipped: usize,
    },
}

impl ConfirmVerb {
    /// The operator [`Verb`] this modal carries out — the one table both the modal's title
    /// (`{imperative} {count} {noun}?`) and the ack the `y` posts (`{participle} {count}
    /// {noun}`) spell from, so the two cannot drift.
    pub fn verb(&self) -> Verb {
        match self {
            ConfirmVerb::Force => Verb::ForceStop,
            ConfirmVerb::Run { .. } => Verb::Run,
            ConfirmVerb::Start { .. } => Verb::Start,
            ConfirmVerb::Stop { .. } => Verb::Stop,
            ConfirmVerb::Restart { .. } => Verb::Restart,
        }
    }
}

/// A raised confirm modal's captured state: the [`verb`](ConfirmVerb) it would carry out and
/// the exact `targets` (post-gate service names) the pending `y` would act on. The modal only
/// opens with a non-empty `targets`, so a `Some(_)` is always a live modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingConfirm {
    /// The action `y` confirms, and how to word the modal.
    pub verb: ConfirmVerb,
    /// The service names the confirmed action will act on — the list the modal shows.
    pub targets: Vec<String>,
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
    /// The endpoint the dashboard is watching, shown right-flushed in the header — but only
    /// when it is worth naming. `None` is the default local socket (definitionally known, so
    /// hidden); `Some(addr)` is a remote `afkd top` target (`ip:port`) that labels the header.
    pub target: Option<String>,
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
    /// One card per configured service, in config order — one per **copy** of a multi-copy
    /// service, exactly as the daemon reports them. The board's rows are read through
    /// [`row_cards`](Self::row_cards), which folds a family's copies into one.
    pub cards: Vec<CardModel>,
    /// The multi-copy families on the board, keyed by base (ADR-0047 #8, as amended
    /// 2026-10-20): each holds the one row card its copies fold into. Rebuilt by
    /// [`regroup_families`](Self::regroup_families) whenever the card set changes.
    families: BTreeMap<String, Family>,
    /// Each family member's base — the copy → row lookup every per-copy fold goes through.
    member_of: HashMap<String, String>,
    /// The run's lifecycle state (running / quitting) — the single total
    /// source for the header indicator, replacing the old `running`+`quitting` bool
    /// pair. Set to [`Quitting`](RunState::Quitting) by
    /// [`begin_quitting`](DashboardModel::begin_quitting) (`q`, ADR-0026): once
    /// quitting, each service renders its real per-card drain progress
    /// ([`stopping`](Badge::Stopping) until the engine confirms its stop, then
    /// [`stopped`](Badge::Stopped)) and the header shows `■ Quitting <uptime> (N busy)` —
    /// the one place the drain is reported (the footer keeps its contextual legend, minus
    /// the control hints the drain refuses). Pure UI state; the actual drain is
    /// the existing supervisor shutdown machine, not anything this flag drives.
    pub run_state: RunState,
    /// The current transient footer message, if any — a reload summary or a parse/refusal
    /// error. `None` when there is nothing to surface. Posting overwrites; a flash
    /// auto-expires (see [`Flash`]), so the footer reverts to its contextual line on its
    /// own.
    pub flash: Option<Flash>,
    /// The pure local UI state (selection + filter). Survives event folds; the shell
    /// drives it via [`apply_intent`](DashboardModel::apply_intent).
    pub ui: UiState,
    /// The **confirm modal**'s captured state (ADR-0026), or `None` when no modal is up. A
    /// verb-carrying surface: the second `x` on a `Stopping` service raises it with
    /// [`ConfirmVerb::Force`], and an operator key over >1 eligible group member raises it
    /// with that verb's [`ConfirmVerb`] ([`request_confirm`](Self::request_confirm)) —
    /// [`Run`](ConfirmVerb::Run), [`Start`](ConfirmVerb::Start),
    /// [`Stop`](ConfirmVerb::Stop), [`Restart`](ConfirmVerb::Restart). `Some(_)` **iff**
    /// the modal is up ([`is_confirming`](Self::is_confirming)) — it only opens with ≥1 target,
    /// and it takes precedence over every other surface while open. Cleared by
    /// [`take_confirm`](Self::take_confirm) / [`cancel_confirm`](Self::cancel_confirm) and by
    /// [`begin_quitting`](Self::begin_quitting) (the drain frame owns the screen).
    confirm: Option<PendingConfirm>,
    /// The **daemon host's** last load reading and the client instant it landed on
    /// (ADR-0080) — what the list view's load strip renders. `None` until the first
    /// [`HostLoad`] the app folds off the wire lands, and for good on a daemon too old to
    /// send one, which renders as the same blank strip.
    ///
    /// The stamp is the *client's* own `Instant`, taken by the app at fold time
    /// ([`set_host_load`](Self::set_host_load)) — the pure core stays clock-free — and it is
    /// what makes the strip blank rather than freeze: the layout drops a reading older than
    /// three heartbeats at the render instant.
    host_load: Option<(HostLoad, Instant)>,
    /// The last [`TREND_MAX_CELLS`](crate::layout::TREND_MAX_CELLS) readings and their client
    /// stamps, oldest → newest — the strip's trend lanes, and the client's own memory of what
    /// arrived rather than anything the wire carries (ADR-0080 §3 already sends one sample a
    /// second). Never persisted, never sampled here: [`set_host_load`](Self::set_host_load) is
    /// its one write site, which is what makes "the newest entry is the reading whose numbers
    /// print" an invariant rather than a hope.
    ///
    /// The layout does the ageing, as it does for [`host_load`](Self::host_load): it walks
    /// back from the newest and cuts at the first gap wider than three heartbeats, so a
    /// suspend, a restart or a reattach never draws a slope across the hole.
    host_load_history: Ring<(HostLoad, Instant)>,
}

/// One host-load reading as the strip renders it (ADR-0080): the **daemon's** machine, not
/// the client's. The app builds one from the wire frame and stamps it into the model; the
/// pure core never samples anything.
///
/// A third spelling of the same five numbers, deliberately: the sample lives in
/// `afkd_system::hostload` (daemon-side), the wire in `afkd_app::proto::Meta::HostLoad`, and
/// the view here — the crate DAG forbids `tui → system`, and a shared type would need a
/// fourth crate for no seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLoad {
    /// Whole-host CPU busy share over the daemon's last sample interval, `0..=100`.
    pub cpu_pct: u8,
    /// `MemTotal − MemAvailable` on the daemon's host, bytes.
    pub mem_used: u64,
    /// `MemTotal` on the daemon's host, bytes.
    pub mem_total: u64,
    /// Receive rate summed over every interface but `lo`, bytes/second.
    pub rx_bps: u64,
    /// Transmit rate, same basis.
    pub tx_bps: u64,
}

impl DashboardModel {
    /// Seed the model from config: the watched endpoint, the attach instant, and a card
    /// per service. The endpoint is stored as `Some(_)`; the app hides the default local
    /// socket by resetting [`target`](Self::target) to `None` after seeding (see
    /// `top::seed_from_snapshot`).
    pub fn seed(target: impl Into<String>, started: Instant, mut cards: Vec<CardModel>) -> Self {
        // Stamp every card's timing anchors to the launch instant so a card living in a
        // model always has them (ADR-0034) — the info view never has to special-case a
        // missing anchor for a seeded card.
        for card in &mut cards {
            card.started_at = Some(started);
            // The state anchor is *filled*, not overwritten: a caller that already resolved a
            // truer one keeps it (`top::seed_from_snapshot` back-dates it from the snapshot's
            // `state_ms`, so a long-`Stopping` service's dwell survives the attach). The
            // ADR-0034 invariant still holds — a card in a model always has the anchor.
            card.state_entered_at.get_or_insert(started);
        }
        let mut model = Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            target: Some(target.into()),
            started,
            up_since: started,
            started_tod: 0,
            cards,
            families: BTreeMap::new(),
            member_of: HashMap::new(),
            run_state: RunState::Running,
            flash: None,
            ui: UiState::default(),
            confirm: None,
            host_load: None,
            host_load_history: Ring::new(crate::layout::TREND_MAX_CELLS),
        };
        model.regroup_families();
        model.seed_expanded_groups();
        model.select_initial();
        model
    }

    /// Rebuild the families from the card set: find every family ([`family::find_families`]),
    /// form the new ones, drop the dissolved ones, retire the members that left, re-place each
    /// row at its lead, then refold every row card. Called wherever the card set or its order
    /// changes — the seed, an `Added`/`Dropped` fold, [`apply_config_order`](Self::apply_config_order).
    ///
    /// A family that **forms** adopts the history of its first member (in index order) that
    /// already holds any: a reload that takes a service from one copy to many keeps the log and
    /// run tree its row showed a moment ago. One that **dissolves** leaves its survivor's own
    /// ring and tree, which stayed complete because every copy keeps its own beside the family's.
    ///
    /// `pub` because [`cards`](Self::cards) is: a caller that writes the cards directly after
    /// the seed — a test poking a badge — calls it to refold the rows.
    pub fn regroup_families(&mut self) {
        let names: Vec<&str> = self.cards.iter().map(|c| c.name.as_str()).collect();
        let found = family::find_families(&names);
        self.families
            .retain(|base, _| found.iter().any(|(found, _)| found == base));
        self.member_of.clear();
        for (base, members) in found {
            for member in &members {
                self.member_of.insert(member.clone(), base.clone());
            }
            let Some(lead) = self
                .cards
                .iter()
                .find(|c| members.contains(&c.name))
                .map(|c| c.name.clone())
            else {
                continue;
            };
            match self.families.get_mut(&base) {
                Some(family) => {
                    for gone in family.members.iter().filter(|m| !members.contains(m)) {
                        family.trace.retire(gone, &mut family.card.trace);
                    }
                    family.members = members;
                    family.lead = lead;
                }
                None => {
                    let Some(anchor) = members
                        .first()
                        .and_then(|m| self.cards.iter().find(|c| c.name == *m))
                    else {
                        continue;
                    };
                    let mut family = Family::new(&base, members, lead, anchor);
                    if let Some(history) = family
                        .member_cards(&self.cards)
                        .into_iter()
                        .find(|c| !c.log.is_empty() || !c.trace.is_empty())
                    {
                        family.adopt(history);
                    }
                    self.families.insert(base, family);
                }
            }
        }
        self.refold_families();
    }

    /// Refold every family's row card from its members ([`family::fold_row`]).
    fn refold_families(&mut self) {
        for family in self.families.values_mut() {
            family.refold(&self.cards);
        }
    }

    /// Refold the family `service` is a copy of, if it is one.
    fn refold_family_of(&mut self, service: &str) {
        if let Some(family) = self
            .member_of
            .get(service)
            .and_then(|base| self.families.get_mut(base))
        {
            family.refold(&self.cards);
        }
    }

    /// The board's **row cards**, in card order: every ordinary card as itself, and each family
    /// once, as its row card, where its lead copy sits. Unfiltered — the header's `up N/total`
    /// tally counts these, so a family is one service there as on the board.
    pub(crate) fn row_cards(&self) -> impl Iterator<Item = &CardModel> {
        self.cards
            .iter()
            .filter_map(move |c| match self.member_of.get(&c.name) {
                None => Some(c),
                Some(base) => self
                    .families
                    .get(base)
                    .filter(|f| f.lead == c.name)
                    .map(|f| &f.card),
            })
    }

    /// The row card named `name` — a family's row card by its base, else the card itself.
    /// What every surface keyed by a row's name (the open log, info and run views, the confirm
    /// modal) reads through.
    pub fn row_card(&self, name: &str) -> Option<&CardModel> {
        self.families
            .get(name)
            .map(|f| &f.card)
            .or_else(|| self.cards.iter().find(|c| c.name == name))
    }

    /// The row `service` shows on: its family's base for a copy of a multi-copy service, else
    /// the service itself. The client acks and confirms by it, so one family reads as one
    /// service.
    pub fn row_name<'a>(&'a self, service: &'a str) -> &'a str {
        self.member_of.get(service).map_or(service, String::as_str)
    }

    /// Whether any multi-copy family is on the board — what widens the `State` column for a
    /// `Busy b/n` share. Read off the whole board, not the filtered rows, so neither a `/` needle
    /// nor the busy lens moves the column.
    pub(crate) fn has_families(&self) -> bool {
        !self.families.is_empty()
    }

    /// The per-copy cards behind row card `row`: a family's members in index order, or the one
    /// card itself. The fan-out unit — a key on a family row sends one command per live copy.
    fn copies_of<'a>(&'a self, row: &'a CardModel) -> Vec<&'a CardModel> {
        match self
            .families
            .get(&row.name)
            .filter(|_| row.family.is_some())
        {
            Some(family) => family.member_cards(&self.cards),
            None => vec![row],
        }
    }

    /// Expand every group the cards imply, so the **grouped** view is pre-expanded before
    /// anyone presses `v` (ADR-0066 amendment): the first entry into the tree lands on a board
    /// of services rather than the headers-only frame an empty `expanded` set would give
    /// ([`UiState::is_collapsed`] reads absent as collapsed). Called once from
    /// [`seed`](Self::seed) — a seed, not a latch, so there is no second "have I been to
    /// grouped yet" state to keep honest, and a reconnect's
    /// [`restore_view_state`](Self::restore_view_state) simply replaces it with the fold the
    /// operator left.
    ///
    /// The paths are enumerated from the cards — each non-empty `group` plus every `::`
    /// prefix, exactly the set [`build_rows`](Self::build_rows)' `insert` find-or-creates —
    /// and **not** from [`expanded_rows`](Self::expanded_rows) the way
    /// [`expand_all_groups`](Self::expand_all_groups) does: that measurement follows the view
    /// flag, so under the flat default it yields no `Group` row at all and would expand
    /// nothing.
    ///
    /// `pub(crate)` for the same reason [`select_initial`](Self::select_initial) is: a test
    /// that stamps `group` onto the cards of an already-seeded model has no groups when this
    /// runs, so one that then enters grouped view has to call this itself (or park the
    /// fixture collapsed deliberately).
    pub(crate) fn seed_expanded_groups(&mut self) {
        // Collected first so the `&self.cards` read and the `&mut self.ui` write don't
        // overlap — the borrow split `expand_all_groups` already uses.
        let paths: Vec<String> = self
            .cards
            .iter()
            .filter(|card| !card.group.is_empty())
            .flat_map(|card| {
                card.group
                    .match_indices(SEP)
                    .map(|(i, _)| card.group[..i].to_string())
                    .chain(std::iter::once(card.group.clone()))
            })
            .collect();
        for path in paths {
            self.ui.set_collapsed(path, false);
        }
    }

    /// Place the initial selection on the first visible row (row 0), which under the flat boot
    /// default (ADR-0066 amendment) is the leading **service** — every card is a top-level
    /// row there, so the cursor lands on something [`selected_card`](Self::selected_card)
    /// answers for and every per-service key works in frame one. In the opt-in grouped view a
    /// namespaced model's row 0 is instead its leading **group header**, which is itself
    /// actionable (a group hotkey fans to its members, and `l` expands it). Called from
    /// [`seed`](Self::seed), which is also the reconnect reseed path, so a re-attach boots the
    /// same way. `g`/[`SelectFirst`] (UiIntent::SelectFirst) also targets row 0 — this *is*
    /// that step, so boot stamps the leading row's identity and a later reload that inserts a
    /// service above it keeps the cursor on the row it booted on, without the operator ever
    /// pressing a key.
    ///
    /// `pub(crate)` so a test that stamps groups onto a bare seed (which happens *after*
    /// [`seed`](Self::seed) has already run this) can re-boot the selection.
    pub(crate) fn select_initial(&mut self) {
        self.move_selection(SelectStep::First);
    }

    /// Place the cursor on a visible row **by index** — the test fixtures' way of saying "the
    /// operator is sitting here", stamping that row's identity exactly as a navigation key
    /// would. A no-op for an out-of-range or non-selectable index.
    #[cfg(test)]
    pub(crate) fn select_index(&mut self, idx: usize) {
        let rows = self.visible_rows();
        let Some(key) = rows.get(idx).and_then(row_key) else {
            return;
        };
        self.ui.select_key(key, idx);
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

    /// Stamp the daemon host's latest load reading — [`host_load`](Self::host_load) — and push
    /// it onto the trend ring ([`host_load_history`](Self::host_load_history)).
    /// The app calls this from its `Meta::HostLoad` fold with `Instant::now()`, so the
    /// pure core still holds no clock, and the layout ages the reading against the render
    /// instant. Last write wins for the *latest*: a reading is a snapshot, never an
    /// accumulation — the ring is the memory of the snapshots that came before it.
    pub fn set_host_load(&mut self, load: HostLoad, at: Instant) {
        self.host_load = Some((load, at));
        self.host_load_history.push((load, at));
    }

    /// The daemon host's latest load reading and when it landed, or `None` before the
    /// first frame. A plain reader, and neither a freshness gate nor what the strip draws:
    /// the layout gates on the newest reading *visible at the render instant*
    /// (`layout::load_window`), which is what holds the lane still between heartbeats. This
    /// is the fold's own view of what it stored.
    pub fn host_load(&self) -> Option<(HostLoad, Instant)> {
        self.host_load
    }

    /// The retained host-load readings and their stamps, **oldest → newest** — what the
    /// strip's trend lanes are drawn from. At most
    /// [`TREND_MAX_CELLS`](crate::layout::TREND_MAX_CELLS) deep, and the last entry is always
    /// the one [`host_load`](Self::host_load) returns. A plain reader: the layout owns both
    /// the freshness gate and the gap cut.
    pub fn host_load_history(&self) -> impl DoubleEndedIterator<Item = (HostLoad, Instant)> + '_ {
        self.host_load_history.iter().copied()
    }

    /// Whether the dashboard has entered **quitting** mode (`q`, ADR-0026): the
    /// graceful drain is in flight. Derived from [`run_state`](Self::run_state); the
    /// shell/app read this rather than the enum directly.
    pub fn is_quitting(&self) -> bool {
        matches!(self.run_state, RunState::Quitting { .. })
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
    ///
    /// `at` stamps the drain's start — the anchor the header's `Quitting <elapsed>` counts
    /// from. **First write wins**: a second call keeps the original stamp, so a live
    /// `Meta::Quitting` broadcast landing after a snapshot already seeded the drain does
    /// not reset its age to zero.
    pub fn begin_quitting(&mut self, at: Instant) {
        let since = match self.run_state {
            RunState::Quitting { since } => since,
            RunState::Running => at,
        };
        self.run_state = RunState::Quitting { since };
        // Drop back to the list so the quitting frame (drain progress) is visible.
        self.ui.view = ViewMode::List;
        // Clear any active filter typing so `is_filter_typing()` is false while quitting.
        self.ui.filter = Filter::Off;
        // The drain frame owns the screen: drop the help overlay and the confirm modal.
        self.ui.help_open = false;
        self.confirm = None;
    }

    /// Whether the **confirm modal** is up (ADR-0026): a second `x` on a `Stopping` service, or an
    /// operator key fanning out over >1 member of a group, raised it via
    /// [`request_confirm`](Self::request_confirm).
    /// The shell draws it and routes keys through the capturing confirm translator (it takes
    /// precedence over every other surface). The modal only opens with ≥1 target, so
    /// `is_confirming ⟺ confirm.is_some()`.
    pub fn is_confirming(&self) -> bool {
        self.confirm.is_some()
    }

    /// The raised confirm modal's captured state — its verb and the services the pending `y`
    /// would act on. `None` when the modal is closed.
    pub fn pending_confirm(&self) -> Option<&PendingConfirm> {
        self.confirm.as_ref()
    }

    /// Raise the confirm modal (ADR-0026), capturing `verb` and `targets` — the services the
    /// pending `y` would act on. A **no-op with an empty set** (nothing to act on),
    /// which keeps the `is_confirming ⟺ Some` invariant.
    pub fn request_confirm(&mut self, verb: ConfirmVerb, targets: Vec<String>) {
        if !targets.is_empty() {
            self.confirm = Some(PendingConfirm { verb, targets });
        }
    }

    /// Confirm the pending action (`y`): close the modal and hand back its captured state so
    /// the caller can synthesize the emit control for its verb. `None` if the modal was not up.
    pub fn take_confirm(&mut self) -> Option<PendingConfirm> {
        self.confirm.take()
    }

    /// Dismiss the confirm modal (`n`/`Esc`) without acting — clears the captured state. A
    /// no-op when the modal is not up.
    pub fn cancel_confirm(&mut self) {
        self.confirm = None;
    }

    /// Whether the `?` help overlay is open (the shell draws it on top of the current
    /// base view; the translator captures keys while it is up).
    pub fn is_help_open(&self) -> bool {
        self.ui.help_open
    }

    /// Toggle the `?` help overlay (`?`): open it from any base view, or close it again.
    pub(crate) fn toggle_help(&mut self) {
        self.ui.help_open = !self.ui.help_open;
    }

    /// Close the `?` help overlay (`Esc`); a no-op when it is not open.
    pub(crate) fn close_help(&mut self) {
        self.ui.help_open = false;
    }

    /// Whether the client has lost its connection to the daemon and is awaiting a
    /// reconnect (ADR-0060). The shell draws the disconnected overlay iff this is true;
    /// the driver additionally pins the render clock while it holds so the frozen board
    /// reads as frozen, not live.
    pub fn is_disconnected(&self) -> bool {
        self.ui.disconnected
    }

    /// Whether the overview renders flat (no group headers, fully-qualified names) rather
    /// than as the grouped tree — the [`ViewToggle`](UiIntent::ViewToggle) state, and the boot
    /// default. Read by the footer and the `?` legend so both name the verb the key would do
    /// *next*.
    pub(crate) fn is_flat(&self) -> bool {
        !self.ui.grouped
    }

    /// Whether the overview is lensed to the services that are working or crashed — the
    /// [`FilterBusyToggle`](UiIntent::FilterBusyToggle) state (`b`), `false` on boot. Read by
    /// the footer so its key cell can report the lens (`busy ●` / `busy ○`), the way the run
    /// view's `f follow ●/○` reports its own toggle; [`UiState`]'s fields are private to this
    /// module, so this is the seam, as [`is_flat`](Self::is_flat) is for the view flag.
    pub(crate) fn is_busy_only(&self) -> bool {
        self.ui.busy_only
    }

    /// Flag the dashboard as disconnected — the driver calls this on entering the
    /// reconnect wait. Raises the overlay; the flag is cleared by the wholesale reseed on
    /// re-attach (a fresh [`UiState`] is born `false`), so there is no explicit clear.
    pub fn mark_disconnected(&mut self) {
        self.ui.disconnected = true;
    }

    /// The dashboard's current view state — the expanded groups and open peeks in
    /// `BTreeSet` order, plus whether the overview is grouped and whether it is lensed to the
    /// busy services (ADR-0066 amendment). The app reads it after every dispatched control
    /// and pushes it to the daemon when it differs from the last pushed value, so the daemon
    /// can hand it back at the next attach.
    pub fn view_state(&self) -> ViewState {
        ViewState {
            expanded: self.ui.expanded.iter().cloned().collect(),
            peeked: self.ui.peeked.iter().cloned().collect(),
            grouped: self.ui.grouped,
            busy_only: self.ui.busy_only,
        }
    }

    /// Restore a previously-pushed view state onto a freshly-seeded model (ADR-0066
    /// amendment) — the re-attach counterpart of [`view_state`](Self::view_state).
    /// **Replaces** all four fields rather than merging: every call site is a model built
    /// by the snapshot seed moments earlier, so there is nothing to merge with.
    ///
    /// The names are taken verbatim and never validated against the card set: both sets are
    /// lookup-only (`is_collapsed`/`is_peeked`), so a name the config dropped between
    /// attaches is inert — it renders no row and faults nothing, and if the service comes
    /// back its fold comes back with it. Reinstating `grouped` and `busy_only` likewise never
    /// touches `expanded`: a client that reconnects into flat view still carries the folds it
    /// left, so toggling back to grouped lands on the same board, and one that reconnects
    /// lensed still carries them under the lens's force-expand.
    ///
    /// Replacing `expanded` also means a restored blob **wins over**
    /// [`seed_expanded_groups`](Self::seed_expanded_groups) — correct, since it is the fold the
    /// operator left. The one lossy corner (accepted, ADR-0066 amendment): a blob that says
    /// flat with an empty `expanded` clears the seed, so the next `v` lands collapsed.
    pub fn restore_view_state(&mut self, view: &ViewState) {
        self.ui.expanded = view.expanded.iter().cloned().collect();
        self.ui.peeked = view.peeked.iter().cloned().collect();
        self.ui.grouped = view.grouped;
        self.ui.busy_only = view.busy_only;
    }

    /// How many services are still **in-flight** — the drain count the quitting header
    /// reports (`draining N in-flight`). A card counts when its run is live
    /// (`in_flight_since.is_some()`) and it is either [`Busy`](Badge::Busy) or being
    /// stopped mid-run ([`Stopping`](Badge::Stopping)) — the latter still counts because
    /// a forced shutdown would interrupt its running agent. As each run completes the existing
    /// `RunOk`/`RunFailed` fold clears `in_flight_since`, so the count falls without any
    /// new engine event. Idle/stopped/starting services (and an idle service merely
    /// *stopping* with no live run) have no in-flight run and are excluded.
    pub(crate) fn in_flight_count(&self) -> usize {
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

    /// The cards surviving the **name** axis alone — the `/` needle, matching the service or
    /// its group name. [`visible_cards`](Self::visible_cards) is this set with the busy lens
    /// laid over it; the content-fit `Service` column measurement
    /// ([`expanded_rows`](Self::expanded_rows)) reads *this* one instead, so the lens cannot
    /// reflow the table.
    ///
    /// The cards are **row cards** ([`row_cards`](Self::row_cards)): a family is one, and it
    /// matches when its base, its group or **any copy's** name does — so `/develop.1` keeps the
    /// `develop` row.
    pub(crate) fn needle_cards(&self) -> impl Iterator<Item = &CardModel> {
        let needle = self.ui.filter().needle().map(str::to_lowercase);
        self.row_cards().filter(move |c| match &needle {
            None => true,
            Some(needle) => {
                let hit = |name: &str| name.to_lowercase().contains(needle.as_str());
                hit(&c.name)
                    || hit(&c.group)
                    || self
                        .families
                        .get(&c.name)
                        .is_some_and(|f| f.members.iter().any(|m| hit(m)))
            }
        })
    }

    /// The cards currently **visible** under the active filter (case-insensitive
    /// substring match on the service **or its group name**, ADR-0064), in config order,
    /// as a borrowing iterator (no `Vec` allocation). A group-name match pulls in every
    /// member; a service-name match keeps that card (in grouped view its group header
    /// re-appears in [`visible_rows`](Self::visible_rows)'s bucketing; in flat view there are
    /// no headers, so a group-name match surfaces its members alone — a display toggle must
    /// not make a matched card vanish). The `OR` yields each card at
    /// most once, so a group whose name *and* member match still lists the member once.
    /// With no filter, every card is visible.
    ///
    /// The board shrinks on **two independent axes**, and they intersect: the needle above
    /// matches *names*, the busy lens ([`is_busy_only`](Self::is_busy_only), `b`) matches
    /// *state* — keeping only the cards [running something of their own](Badge::is_working)
    /// plus the `Crashed` alarm, the one exception, spelled out at the filter below because a
    /// lens that can hide an alarm is a trap — and a card survives only if it satisfies
    /// both. Filtering here rather than at the row builder is what makes the lens reach
    /// every consumer at once: the row sequence, a group's
    /// [`selected_targets`](Self::selected_targets) rollup and the selection resolution all
    /// read this one funnel — so under the lens a group header rolls up only its surviving
    /// members, exactly as it already does under a needle. The one deliberate exception is
    /// the content-fit `Service` column measurement, which reads the needle axis alone
    /// ([`needle_cards`](Self::needle_cards)): the column is sized for **stability**, the
    /// same argument that already makes it collapse-independent, and the lensed set churns
    /// on its own as runs start and end.
    ///
    /// This is the set the selection resolves against (and the aliveness gate its fallback
    /// cascade consults); the layout renumbers `1..N` (ADR-0025 filter).
    pub fn visible_cards(&self) -> impl Iterator<Item = &CardModel> {
        let busy_only = self.ui.busy_only;
        self.needle_cards()
            .filter(move |c| !busy_only || c.badge.is_working() || c.badge == Badge::Crashed)
    }

    /// The distinct queue lanes the board knows about, sorted by canonical name — the
    /// `Queues` section's whole data source, folded from the cards that name a lane.
    ///
    /// Deliberately over **`self.cards`**, not [`visible_cards`](Self::visible_cards): the
    /// section ignores the `/` needle and the busy lens, because hiding `ops::gpu` when no
    /// *service* name matched would hide the very lever the operator went looking for. That
    /// is also what makes the section identical in [`visible_rows`](Self::visible_rows) and
    /// [`expanded_rows`](Self::expanded_rows), so both render passes list the same lanes.
    ///
    /// The lane's width is the `max` of its members' `queue_parallelism`, so one card
    /// holding `None` (wire skew, or a card that learned its lane from a live `Queued`
    /// event) cannot blank the row — `Option`'s own `Ord` ranks `None` below every width,
    /// including `Some(0)`. `held` counts the members badged `Busy` **or**
    /// `Checking` — a claim-bearing forge trigger acquires the lane *before* it polls and
    /// holds it across its own run — **or** with a run in flight
    /// ([`is_in_flight`](CardModel::is_in_flight), the quitting header's drain predicate): a
    /// stop that lands mid-run keeps its lane slot through the drain, so the `Stopping` member
    /// still holds it until the run settles. An idle or armed member being stopped, or one
    /// running its cleanup after its run settled, holds nothing. `waiting` counts the members
    /// badged `Queued`. Both are the **board's** counts, folded from the same cards the rows
    /// above describe, never the daemon-side [`QueueSlot`](afkd_engine::queue::QueueSlot)
    /// totals: the section and the services above it can then never disagree. A lane declared
    /// in config but joined by no service never appears — it has no card to hang off.
    ///
    /// Recomputed per call, matching [`visible_cards`]'s recompute pattern (N is small).
    ///
    /// [`visible_cards`]: Self::visible_cards
    pub(crate) fn queue_lanes(&self) -> Vec<QueueLane<'_>> {
        let mut lanes: Vec<QueueLane<'_>> = Vec::new();
        for card in self.cards.iter().filter(|c| !c.queue.is_empty()) {
            let held = (matches!(card.badge, Badge::Busy | Badge::Checking) || card.is_in_flight())
                as usize;
            let waiting = matches!(card.badge, Badge::Queued) as usize;
            match lanes.iter_mut().find(|l| l.lane == card.queue) {
                Some(lane) => {
                    lane.parallelism = lane.parallelism.max(card.queue_parallelism);
                    lane.held += held;
                    lane.waiting += waiting;
                }
                None => lanes.push(QueueLane {
                    lane: card.queue.as_str(),
                    parallelism: card.queue_parallelism,
                    held,
                    waiting,
                }),
            }
        }
        // By canonical name — byte order, which for the resolved `a::b` spellings is the
        // operator-visible alphabetical order.
        lanes.sort_unstable_by_key(|l| l.lane);
        lanes
    }

    /// The flattened tree rows (ADR-0066) currently visible. In the default **flat** view
    /// ([`is_flat`](Self::is_flat), `v`) that is simply every visible card as a `depth: 0`
    /// [`VisibleRow::Service`] in config order — no headers at all, the collapse set neither
    /// read nor written — each still followed by its peek block. The opt-in **grouped** view:
    /// one [`VisibleRow::Group`]
    /// header per namespace **segment**, followed — unless the group is collapsed — by its
    /// children (sub-namespace headers and member services alike, ADR-0073), in config
    /// order. Groups appear in **first-member config order** (no sorting) *per level*;
    /// members keep config order within a level. An
    /// **empty-group** card (un-namespaced, ADR-0066 amendment) is instead a **root
    /// peer row** — a bare [`VisibleRow::Service`] with `depth: 0` and no header
    /// above it, taking its place in the same first-appearance sequence (so an un-namespaced
    /// service written between two project files sits between their headers). The `/`
    /// filter applies via [`visible_cards`], matching **service and group names**
    /// (ADR-0064): a group with no matching member and a non-matching name does not appear.
    /// A **non-empty** needle also transiently force-expands every surviving group (its
    /// rows read `collapsed: false`) so a match inside a folded group is shown — this
    /// overrides the collapse set for display only, never mutating it, so clearing the
    /// filter restores the user's true collapse state. An empty needle (`/` just pressed)
    /// does not force-expand: the collapse state stands. The busy lens
    /// ([`is_busy_only`](Self::is_busy_only)) force-expands on exactly the same terms and for
    /// exactly the same reason — lensing a grouped board must not leave a folded header
    /// hiding the very busy member it was pressed to find — and is likewise display-only.
    ///
    /// This is the sequence the selection resolves into ([`selected_index`],
    /// [`selected_card`]) and the sequence the layout renders: every visible
    /// service exactly once, in config order, contiguous under its group's header.
    /// Recomputed per call, matching [`visible_cards`]'s recompute pattern (N
    /// is small; the `Vec` is negligible).
    ///
    /// [`selected_index`]: Self::selected_index
    /// [`selected_card`]: Self::selected_card
    pub fn visible_rows(&self) -> Vec<VisibleRow<'_>> {
        // A non-empty needle — or the busy lens — force-expands every surviving group for
        // display, so a survivor inside a folded group is shown; the persistent collapse set
        // is left untouched either way.
        let filtering =
            self.ui.filter().needle().is_some_and(|n| !n.is_empty()) || self.ui.busy_only;
        self.build_rows(self.visible_cards(), filtering)
    }

    /// The row set as if **every** group were expanded (the collapse set ignored), over the
    /// `/` needle's [`needle_cards`](Self::needle_cards) survivors — the **name** axis alone,
    /// the busy lens deliberately left out. Used only for **measurement**: the layout sizes
    /// the content-fit `Service` column to this stable set so nothing that is not a name can
    /// reflow the column. A collapse/expand can't (a folded group's members — often the
    /// longest names — would otherwise drop out of the measured width), and neither can the
    /// lens: a set that churns on its own — a service joins the lensed board the moment it
    /// goes busy and drops off when it finishes — must not size a column, or the table
    /// reflows under an operator who never touched a key. Not rendered.
    /// It follows the view flag exactly as [`visible_rows`](Self::visible_rows) does, so the
    /// column is measured over the *same* spelling that renders — flat view's qualified names
    /// are wider than the grouped view's leaves, and the measurement must not disagree.
    /// Its other consumer, [`expand_all_groups`](Self::expand_all_groups), moves with it
    /// rather than growing a second row builder that differs by one filter.
    pub(crate) fn expanded_rows(&self) -> Vec<VisibleRow<'_>> {
        self.build_rows(self.needle_cards(), true)
    }

    /// Bucket `cards` (config order) into the nested group/service row sequence shared by
    /// [`visible_rows`](Self::visible_rows) (the view) and a filtered view's force-expand.
    ///
    /// Unless [`UiState::grouped`] is set the bucketing is skipped entirely: every card is
    /// emitted as a top-level row and `all_expanded` is moot (there is no header to fold). Both
    /// callers go through here, so the view flag reaches the render *and* the measurement at
    /// once.
    ///
    /// Two phases over one pass of `cards`. **Insert**: each card walks the `::` boundaries
    /// of its group, find-or-creating a node per *prefix path* at each level (the same linear
    /// find-or-create the one-level bucketing did, keyed on the path rather than the whole
    /// group), and lands as a leaf in the deepest node; a bare (un-namespaced) card lands
    /// straight at the root. Find-or-create appends on first sight, so children keep
    /// first-appearance config order **per level**, with sub-namespaces and direct services
    /// interleaved in one sequence (ADR-0073 §5). **Flatten**: a DFS pre-order walk that
    /// stamps each row's `depth` and `last`, and gives a header the *transitive* service
    /// count of its subtree.
    ///
    /// When `all_expanded` is set (measurement, or a filtered view force-expanding survivors)
    /// the collapse set is ignored and every group emits its subtree; otherwise a collapsed
    /// group emits only its header and its whole subtree — descendant headers included — is
    /// skipped.
    fn build_rows<'a>(
        &'a self,
        cards: impl Iterator<Item = &'a CardModel>,
        all_expanded: bool,
    ) -> Vec<VisibleRow<'a>> {
        if !self.ui.grouped {
            // Flat view (`v`, the boot default): every card is its own top-level row —
            // `depth: 0`, `last: true`,
            // exactly the spelling a bare un-namespaced row already carries, which is why this
            // needs no new `VisibleRow` variant and renders `NameStyle::Qualified` for free —
            // in config order, each with its peek block beneath it. No header is emitted, so
            // the collapse set (and `all_expanded`) have nothing to act on here.
            let mut rows = Vec::new();
            for card in cards {
                rows.push(VisibleRow::Service {
                    card,
                    depth: 0,
                    last: true,
                });
                self.push_peek_rows(&mut rows, card, 0, true);
            }
            self.push_queue_rows(&mut rows);
            return rows;
        }
        /// One child of a level: a sub-namespace node, or a service that lives directly here.
        enum Entry<'a> {
            Group(Node<'a>),
            Service(&'a CardModel),
        }
        /// A namespace node: its **full path** (a borrow of a member card's `group`, so the
        /// rows stay `Copy` borrows) and its children in first-appearance order.
        struct Node<'a> {
            path: &'a str,
            children: Vec<Entry<'a>>,
        }
        /// Insert `card` under the `::` segments of `group` still left at byte offset `at`,
        /// find-or-creating one node per prefix path on the way down.
        fn insert<'a>(level: &mut Vec<Entry<'a>>, group: &'a str, at: usize, card: &'a CardModel) {
            if at >= group.len() {
                level.push(Entry::Service(card));
                return;
            }
            let end = group[at..].find(SEP).map_or(group.len(), |i| at + i);
            let path = &group[..end];
            let idx = level
                .iter()
                .position(|e| matches!(e, Entry::Group(node) if node.path == path))
                .unwrap_or_else(|| {
                    level.push(Entry::Group(Node {
                        path,
                        children: Vec::new(),
                    }));
                    level.len() - 1
                });
            let Entry::Group(node) = &mut level[idx] else {
                unreachable!("the index came from a Group match")
            };
            insert(&mut node.children, group, end + SEP.len(), card);
        }
        /// How many services the subtree rooted at `level` holds, at any depth — the
        /// transitive count a header's `members` carries.
        fn count_services(level: &[Entry<'_>]) -> usize {
            level
                .iter()
                .map(|e| match e {
                    Entry::Service(_) => 1,
                    Entry::Group(node) => count_services(&node.children),
                })
                .sum()
        }
        /// DFS pre-order flatten of one level, stamping `depth`/`last` from the walk.
        fn flatten<'a>(
            model: &'a DashboardModel,
            rows: &mut Vec<VisibleRow<'a>>,
            level: Vec<Entry<'a>>,
            depth: usize,
            all_expanded: bool,
        ) {
            let n = level.len();
            for (i, entry) in level.into_iter().enumerate() {
                // A root row draws no connector, so its `last` is moot — pinned `true`, the
                // spelling a bare top-level service has always carried.
                let last = depth == 0 || i + 1 == n;
                match entry {
                    Entry::Service(card) => {
                        rows.push(VisibleRow::Service { card, depth, last });
                        model.push_peek_rows(rows, card, depth, last);
                    }
                    Entry::Group(node) => {
                        let collapsed = !all_expanded && model.ui.is_collapsed(node.path);
                        rows.push(VisibleRow::Group {
                            name: node.path,
                            depth,
                            members: count_services(&node.children),
                            collapsed,
                            last,
                        });
                        if !collapsed {
                            flatten(model, rows, node.children, depth + 1, all_expanded);
                        }
                    }
                }
            }
        }

        let mut roots: Vec<Entry<'_>> = Vec::new();
        for card in cards {
            insert(&mut roots, card.group.as_str(), 0, card);
        }
        let mut rows = Vec::new();
        flatten(self, &mut rows, roots, 0, all_expanded);
        self.push_queue_rows(&mut rows);
        rows
    }

    /// Append the `Queues` section — the blank [`VisibleRow::Spacer`], the non-selectable
    /// header, then one [`VisibleRow::Queue`] per [`queue_lanes`](Self::queue_lanes) entry —
    /// beneath every service/group row. Called from [`build_rows`](Self::build_rows) at
    /// **both** its return points (the flat early return and the grouped tail), so the
    /// flattened sequence the selection indexes over stays the single source of the "row *n*
    /// is row *n*" invariant, and the section reaches the render *and* the `Service`-column
    /// measurement at once.
    ///
    /// Two invariants at the edges: a board with no lane appends **nothing at all** — not even
    /// the header — which is what makes a lane-less list byte-for-byte what it was before the
    /// section existed; and a board with lanes but **no visible service row** (the section
    /// folds over every card, not the visible ones, so a `/` needle matching nothing still
    /// leaves the lanes) opens on the header, never on a blank line.
    fn push_queue_rows<'a>(&'a self, rows: &mut Vec<VisibleRow<'a>>) {
        let lanes = self.queue_lanes();
        if lanes.is_empty() {
            return;
        }
        if !rows.is_empty() {
            rows.push(VisibleRow::Spacer);
        }
        rows.push(VisibleRow::QueuesHeader);
        rows.extend(lanes.into_iter().map(|l| VisibleRow::Queue {
            lane: l.lane,
            parallelism: l.parallelism,
            held: l.held,
            waiting: l.waiting,
        }));
    }

    /// Emit the activity-peek rows for `card` beneath its just-pushed service row, when the
    /// service's peek is expanded (the third expand level). A peeked service with cached
    /// activity emits one non-selectable [`VisibleRow::Peek`] per line (its heartbeat-throttled
    /// [`peek`](CardModel::peek) snapshot); a peeked service with no activity emits the single
    /// dim-italic [`PEEK_EMPTY`] placeholder, never an empty gap. A service whose peek is closed emits
    /// nothing. Called from [`build_rows`](Self::build_rows) at both service-push sites so the
    /// flatten stays the sole authority over the visible-row sequence (the clamp==render
    /// invariant). `depth`/`last` carry the parent's tree position for the renderer's indent.
    fn push_peek_rows<'a>(
        &'a self,
        rows: &mut Vec<VisibleRow<'a>>,
        card: &'a CardModel,
        depth: usize,
        last: bool,
    ) {
        if !self.ui.is_peeked(&card.name) {
            return;
        }
        // Measure the parent's rendered icon once so every peek line reserves the same width in
        // its gutter (the `▏` body bar then descends from the parent icon's last cell — a 2-cell
        // diamond reserves one extra cell past the connector, a 1-cell custom icon none).
        let icon_width = unicode_width::UnicodeWidthStr::width(crate::layout::card_icon(card));
        if card.peek.is_empty() {
            rows.push(VisibleRow::Peek {
                line: None,
                depth,
                last,
                icon_width,
            });
        } else {
            for line in &card.peek {
                rows.push(VisibleRow::Peek {
                    line: Some(line),
                    depth,
                    last,
                    icon_width,
                });
            }
        }
    }

    /// Fold the **visible** members of the group whose path is `name` into a [`GroupRollup`]
    /// (ADR-0066/ADR-0064). **Transitive** (ADR-0073): every service in the subtree counts, so
    /// a parent header reflects the state of every descendant — a crash three levels down
    /// still surfaces on the root header that hides it. A group path is never empty — an
    /// un-namespaced service is a root row, not a member of any group, so it contributes to no
    /// rollup. Re-derived from the model
    /// by path rather than carried on [`VisibleRow::Group`] (which stays `Copy`, holding
    /// only the member count), matching `visible_rows`'s recompute-per-call posture — N is
    /// small. See [`GroupRollup`] for the aggregation rules (notably the earliest-in-flight
    /// instant that gates the group `Last Activity` cell's leaf-freeze).
    pub fn group_rollup(&self, name: &str) -> GroupRollup {
        let members: Vec<&CardModel> = self
            .visible_cards()
            .filter(|c| in_subtree(&c.group, name))
            .collect();
        let mut any_crashed = false;
        let mut latest_activity: Option<Instant> = None;
        let mut oldest_in_flight_since: Option<Instant> = None;
        let mut any_leaf_open = false;
        for card in &members {
            any_crashed |= card.badge == Badge::Crashed;
            any_leaf_open |= card.trace.has_open_leaf();
            if let Some(at) = card.last_activity_at {
                latest_activity = Some(match latest_activity {
                    Some(cur) => cur.max(at),
                    None => at,
                });
            }
            if let Some(since) = card.in_flight_since {
                oldest_in_flight_since = Some(match oldest_in_flight_since {
                    Some(cur) => cur.min(since),
                    None => since,
                });
            }
        }
        GroupRollup {
            any_crashed,
            latest_activity,
            oldest_in_flight_since,
            any_leaf_open,
        }
    }

    /// The selected row index over the **visible** set: the cursor's [`RowKey`] resolved
    /// against the rows as they are *right now* (`0` for an empty set). The single
    /// selection accessor external callers (layout/footer) route through; the resolution
    /// rule lives in [`resolve_selection`](Self::resolve_selection).
    pub(crate) fn selected_index(&self) -> usize {
        self.resolve_selection(&self.visible_rows())
    }

    /// Resolve the cursor's [`RowKey`] to an index over `rows` — the one seam every read of
    /// the selection goes through, recomputed per call so **no** row-count change above the
    /// cursor can move it. The result is always in bounds and always
    /// [`is_selectable`] (never a peek row).
    ///
    /// The key names a path to walk: `Service(name)` walks that card's `group`,
    /// `Group(path)` walks `path` itself. The cascade, in order:
    ///
    /// 1. **The row itself.** A `VisibleRow::Service` carrying that qualified name. (A
    ///    still-visible header needs no leg of its own: step 2's first prefix *is* the full
    ///    path.)
    /// 2. **The nearest visible ancestor header** — the path's prefixes longest-first
    ///    (`a::b::c`, `a::b`, `a`), first one on screen wins. This is the *hidden* case: a
    ///    member folded away by `H`/`h`, or a nested header folded under its parent, lands on
    ///    the header it disappeared into.
    /// 3. **The subtree's first visible service.** No header on the path survives at all —
    ///    flat view, where headers cease to exist — so land on the group's first member, the
    ///    row that sat directly beneath the header in grouped view.
    /// 4. **Positional last resort**: [`nearest_selectable`] from the key's *last known* row
    ///    (clamped), preferring upward. The row is genuinely **gone** — filtered out by `/`,
    ///    or its service dropped by a reload — so there is no identity left to follow and the
    ///    cursor holds its place in the list.
    ///
    /// Steps 2–3 are gated on the key still being **alive** in [`visible_cards`](Self::visible_cards)
    /// (a card of that name; for a group, any card in that subtree). That gate is the whole
    /// difference between *hidden* and *gone*: without it a `/` needle that filters the
    /// selected service out would jump the cursor onto its still-rendered group header, when a
    /// filtered-out row should behave as removed, not folded.
    ///
    /// Because the resolve is lazy and the key is re-stamped only where the cursor is
    /// *deliberately* moved, a fold is **reversible**: `H` resolves a member's key to its
    /// header (step 2) and the following `L` resolves it straight back to the member (step 1);
    /// `f` there and back likewise. The single-key twins are deliberately not reversible —
    /// `h`/`l` re-stamp, because they are documented as cursor *moves* onto the header, where
    /// `H`/`L`/`f` merely reshape the rows under a resting cursor.
    fn resolve_selection(&self, rows: &[VisibleRow<'_>]) -> usize {
        if rows.is_empty() {
            return 0;
        }
        let last = rows.len() - 1;
        let positional = || nearest_selectable(rows, self.ui.selected.row.min(last), false);
        let Some(key) = self.ui.selected.key.as_ref() else {
            return positional();
        };
        // 1. the row itself — the overwhelmingly common case, so it is tried before the
        // card lookup the ancestor walk needs.
        if let RowKey::Service(name) = key {
            if let Some(idx) = rows.iter().position(
                |row| matches!(row, VisibleRow::Service { card, .. } if card.name == *name),
            ) {
                return idx;
            }
        }
        // A lane row resolves the same way, by identity — which is what keeps the cursor on
        // `ops::gpu` across a reload that adds or removes services, and across a filter that
        // hides every one of its members (the section ignores both axes).
        if let RowKey::Queue(lane) = key {
            if let Some(idx) = rows
                .iter()
                .position(|row| matches!(row, VisibleRow::Queue { lane: l, .. } if *l == *lane))
            {
                return idx;
            }
        }
        // The path to walk, gated on the key's referent still existing at all. An alive
        // `Service` key with an **empty** path is a bare (un-namespaced) card whose row is
        // gone from the *rows* while surviving the filter — there is no header to climb to,
        // so it falls through to the positional resort with the dead keys.
        let path = match key {
            RowKey::Service(name) => match self.visible_cards().find(|c| c.name == *name) {
                Some(card) if !card.group.is_empty() => card.group.clone(),
                _ => return positional(),
            },
            RowKey::Group(path) if self.visible_cards().any(|c| in_subtree(&c.group, path)) => {
                path.clone()
            }
            RowKey::Group(_) => return positional(),
            // A lane whose row is gone (its last member left the config) has no ancestry to
            // climb — no header above it and no subtree below — so it falls through to the
            // positional resort, exactly as a bare un-namespaced service does.
            RowKey::Queue(_) => return positional(),
        };
        // 2. the nearest visible ancestor header, then 3. the subtree's first member.
        std::iter::successors(Some(path.as_str()), |p| {
            p.rsplit_once(SEP).map(|(head, _)| head)
        })
        .find_map(|p| {
            rows.iter()
                .position(|row| matches!(row, VisibleRow::Group { name, .. } if *name == p))
        })
        .or_else(|| {
            rows.iter().position(
                |row| matches!(row, VisibleRow::Service { card, .. } if in_subtree(&card.group, &path)),
            )
        })
        .unwrap_or_else(positional)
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
    /// clean no-op on a group, rather than silently acting on a neighbouring card. The
    /// selection is a row **identity** resolved against the live
    /// [`visible_rows`](Self::visible_rows), so **no** row-count change above it — a group
    /// collapsing, a heartbeat peek refresh growing, a reload inserting a service — can shift
    /// it onto the wrong card; only its own row vanishing re-points it, by the cascade
    /// [`resolve_selection`](Self::resolve_selection) documents.
    pub fn selected_card(&self) -> Option<&CardModel> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Service { card, .. }) => Some(card),
            _ => None,
        }
    }

    /// The selected **lane** and its live parallelism, if the selected row is a queue-lane
    /// row — the lane-verb twin of [`selected_card`](Self::selected_card), and the seam
    /// `h`/`l` resolve their target through. `None` on every other row (including the
    /// `Queues` header, which the cursor never rests on), so the app's lane-verb dispatch
    /// falls back to it only when the selection is not a card on a lane.
    ///
    /// The parallelism is the row's own — the `max` over the lane's members
    /// ([`queue_lanes`](Self::queue_lanes)) — so the absolute target `h`/`l` compute is
    /// computed from the number the operator is looking at, exactly as `+`/`-` compute
    /// theirs from the card's.
    pub fn selected_queue(&self) -> Option<(&str, Option<u32>)> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Queue {
                lane, parallelism, ..
            }) => Some((lane, parallelism)),
            _ => None,
        }
    }

    /// The selected row's group path, when the selection is a **group header** — the
    /// group-row twin of [`selected_queue`](Self::selected_queue), and the name a group
    /// fan-out that found no eligible member refuses in (`Nothing in ops to start`). `None`
    /// on every other row.
    pub fn selected_group(&self) -> Option<&str> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Group { name, .. }) => Some(name),
            _ => None,
        }
    }

    /// The cards an operator key acts on given the current selection (ADR-0064) — the seam
    /// that turns "the selected row" into "the cards a group op targets". A selected
    /// **service** row is its one card (including a top-level un-namespaced row — its own
    /// target); a selected **group** header is every service in its **subtree**, re-derived by
    /// path through the same [`in_subtree`] predicate
    /// [`group_rollup`](Self::group_rollup) folds over (so a key on a nested header acts on
    /// the whole subtree, and it holds for a **collapsed** group — collapse hides rows, never
    /// [`visible_cards`](Self::visible_cards)); an empty model is `vec![]`.
    /// Single-service selection stays 1-element, so the per-service dispatch is the
    /// 1-member case of the same call — the client then fans out one wire command per card.
    ///
    /// The cards are **per copy**: a family row stands for every live copy, in index order,
    /// and a group header for every copy of each family under it — so the client sends one
    /// ordinary command per copy, off the names it holds, and a copy minted after the press
    /// is not in the batch (ADR-0047 #8, as amended 2026-10-20).
    pub fn selected_targets(&self) -> Vec<&CardModel> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Service { card, .. }) => self.copies_of(card),
            Some(VisibleRow::Group { name, .. }) => self
                .visible_cards()
                .filter(|c| in_subtree(&c.group, name))
                .flat_map(|c| self.copies_of(c))
                .collect(),
            // A **lane** row is not a card and names no set of services: every operator key
            // (`s`/`x`/`t`/`r`) is inert on it, and no fan-out confirm modal can open.
            // `selected_index` never resolves to a non-selectable peek or section header; an
            // empty model (or either unreachable row) targets nothing.
            Some(VisibleRow::Queue { .. })
            | None
            | Some(VisibleRow::Peek { .. } | VisibleRow::Spacer | VisibleRow::QueuesHeader) => {
                vec![]
            }
        }
    }

    /// Stamp the log view's viewport height (visible log rows), called by the shell
    /// each frame so the pure scroll math (in [`apply_intent`](Self::apply_intent))
    /// clamps against the real height (ADR-0027). The model holds no terminal; this is
    /// the data hand-off, exactly as `now` is passed to the layout.
    pub(crate) fn set_log_viewport(&mut self, height: usize) {
        self.ui.log_viewport = height;
    }

    /// Stamp the log view's content width (display columns a wrapped line may use),
    /// called by the shell each frame beside [`set_log_viewport`](Self::set_log_viewport)
    /// so the physical-row eviction math in [`apply_log`](Self::apply_log) knows the
    /// render width (ADR-0042). The model holds no terminal; this is the data hand-off,
    /// exactly as the viewport height is.
    pub(crate) fn set_log_content_width(&mut self, width: usize) {
        self.ui.log_content_width = width;
    }

    /// The last log-view content width the shell stamped (`0` before the first draw).
    /// The wrap/eviction math reads this; exposed for the shell's frame geometry tests.
    pub fn log_content_width(&self) -> usize {
        self.ui.log_content_width
    }

    /// Stamp the list view's full content width (the full terminal width, no highlight gutter),
    /// called by the shell each frame before [`list_view`](crate::layout::list_view) so the
    /// activity-peek renderer budgets each full-width line against the region the overpaint fills
    /// (the list twin of [`set_log_content_width`](Self::set_log_content_width)). The model holds
    /// no terminal; this is the data hand-off.
    ///
    /// Without it the host-load strip (ADR-0080) is planned against a width of zero and sheds to
    /// `None` on every frame — `list_view` refuses to draw a strip it cannot measure.
    pub(crate) fn set_list_content_width(&mut self, width: usize) {
        self.ui.list_content_width = width;
    }

    /// The last list-view full content width the shell stamped (`0` before the first draw). The
    /// activity-peek layout reads this; exposed for the shell's frame geometry tests.
    pub(crate) fn list_content_width(&self) -> usize {
        self.ui.list_content_width
    }

    /// Stamp the client's civil clock, called each frame by whichever draw path runs: the list
    /// view's `draw_list` (right after
    /// [`set_list_content_width`](Self::set_list_content_width)) and the run view's `draw_split`.
    /// The held stamp lets the activity-peek renderer measure a **running** node's ticking TOOK
    /// against a fresh `now`; in the run view the same stamp is threaded into the tree pane's
    /// ticking TOOK and the header's liveness/elapsed cells. The model holds no clock; this is the
    /// data hand-off that keeps the pure core deterministic.
    pub(crate) fn set_civil_now(&mut self, now: StampTime) {
        self.ui.list_civil_now = Some(now);
    }

    /// The client civil clock the shell last stamped (`None` before the first `draw_list`).
    /// The activity-peek rail reads it as the ticking-TOOK `now`; exposed for the layout tests.
    pub fn civil_now(&self) -> Option<StampTime> {
        self.ui.list_civil_now
    }

    /// Whether the run view's **log pane** is focused (ADR-0071) — the pane-focus predicate
    /// the shell reads to route log-nav keys and style the log pane title bold. (Kept its
    /// ADR-0027 name; its meaning narrowed from "the log view" to "the log pane is focused".)
    pub fn is_log_view(&self) -> bool {
        self.ui.view.is_log()
    }

    /// Whether the combined run view is open, regardless of shown [`Pane`] (ADR-0071).
    /// The draw dispatch reads this to route to the split renderer, and the drive loop reads
    /// it to know a streamed log line is on screen (the log pane may be the shown one, and the
    /// tree's `OUT` cells move with the stream either way).
    pub fn is_run_view(&self) -> bool {
        self.ui.view.is_run()
    }

    /// The shown/focused [`Pane`] when the run view is open, else `None` (ADR-0071).
    pub(crate) fn run_focus(&self) -> Option<Pane> {
        self.ui.view.run_focus()
    }

    /// The card whose log is currently shown, if in the log view (ADR-0027).
    pub(crate) fn log_card(&self) -> Option<&CardModel> {
        self.row_card(self.ui.view.log_service()?)
    }

    /// Whether the dashboard is currently showing a service's info/detail view
    /// (ADR-0030). The shell reads this to choose the info renderable + key table.
    pub fn is_info_view(&self) -> bool {
        self.ui.view.is_info()
    }

    /// The card whose detail is currently shown, if in the info view (ADR-0030).
    pub(crate) fn info_card(&self) -> Option<&CardModel> {
        self.row_card(self.ui.view.info_service()?)
    }

    /// Whether the run view's **tree pane** is focused (ADR-0071) — the pane-focus predicate
    /// the shell reads to route tree-nav keys and style the tree pane title bold. (Kept its
    /// ADR-0068 name; its meaning narrowed from "the tree view" to "the tree pane is focused".)
    pub fn is_tree_view(&self) -> bool {
        self.ui.view.is_tree()
    }

    /// The card whose run tree is currently shown, if in the tree view (ADR-0068).
    pub(crate) fn tree_card(&self) -> Option<&CardModel> {
        self.row_card(self.ui.view.tree_service()?)
    }

    /// The run tree flattened to its **node** rows (ADR-0068): one row per visible node,
    /// honouring the per-kind collapse default + user overrides + cursor. The cursor
    /// navigation (move/collapse/expand, re-settle) walks these — body rows are never
    /// selectable (decision 5). Empty outside the tree view / for an unknown service.
    pub(crate) fn tree_node_rows(&self) -> Vec<TreeRow> {
        self.tree_card().map_or_else(Vec::new, |card| {
            treeview::flatten(&card.trace, &self.ui.tree_overrides, self.ui.tree_cursor)
        })
    }

    /// Empty outside the tree view / for an unknown service.
    pub(crate) fn tree_rows(&self) -> Vec<treeview::TreeVisibleRow> {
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
    pub(crate) fn tree_scroll_top(&self) -> usize {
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

    /// The run-tree **frontier** (ADR-0068): the `(row_index, node_id)` of the
    /// **newest-opened** node — the growing edge follow mode tracks. Trace ids are monotonic
    /// in open order (the per-service allocator), so the newest-opened node is the one with
    /// the **greatest id**, resolved live off [`TraceTree::newest`] each frame regardless of
    /// `Running` status: follow rides an agent's newest tool-call as it opens, holds there
    /// when it closes (no snap-back to the still-running agent), and advances to the next
    /// node when one opens. When that node is hidden under a **collapsed** ancestor it is not
    /// a visible row — the frontier walks up its `parent` chain to the **nearest visible
    /// ancestor** (the collapsed row), never an unrelated sibling. `None` only for an empty
    /// tree. Read by the [`tree_scroll_top`](Self::tree_scroll_top) resolver and the `f`/`G`
    /// follow keys.
    fn tree_frontier(&self, rows: &[treeview::TreeVisibleRow]) -> Option<(usize, u64)> {
        // Row index of every *visible* node, keyed by id — the walk resolves against this.
        let visible: std::collections::HashMap<u64, usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| match row {
                treeview::TreeVisibleRow::Node(node) => Some((node.id, i)),
                _ => None,
            })
            .collect();
        let tree = &self.tree_card()?.trace;
        // Walk up from the newest-opened node to the first ancestor that is a visible row.
        // A retained node's ancestors are all retained (eviction removes whole roots) and a
        // root is always visible, so the walk terminates on a visible ancestor.
        let mut id = tree.newest()?;
        loop {
            if let Some(&row) = visible.get(&id) {
                return Some((row, id));
            }
            match tree.get(id).and_then(|n| n.parent) {
                Some(parent) => id = parent,
                // Unreachable given the invariant above; fall back to the last visible node
                // row so a non-empty tree never resolves to `None`.
                None => {
                    return rows
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(i, row)| match row {
                            treeview::TreeVisibleRow::Node(node) => Some((i, node.id)),
                            _ => None,
                        });
                }
            }
        }
    }

    /// Stamp the run-tree view's viewport height (visible rows), called by the shell each
    /// frame so the cursor re-clamp math has the real height (ADR-0068) — the tree twin of
    /// [`set_log_viewport`](Self::set_log_viewport).
    pub(crate) fn set_tree_viewport(&mut self, height: usize) {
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
        let scope = self.log_scope_node();
        self.log_card()
            .map_or(0, |c| crate::logview::physical_rows(&c.log, width, scope))
    }

    /// Apply a pure [`UiIntent`] (a key translated by the shell) to the UI state, resolved
    /// against the **current** visible rows. No `crossterm` types reach
    /// here, so the transitions are unit-tested without a terminal.
    pub fn apply_intent(&mut self, intent: UiIntent) {
        // Log-view scroll math clamps against the live line count + the stamped
        // viewport; resolved once here so the borrow of `self.ui` below is clean.
        let lines = self.log_line_count();
        let viewport = self.ui.log_viewport;
        match intent {
            // Each list selection step takes its raw index move, settles onto the nearest
            // selectable row (biased in the travel direction) so the cursor jumps over any
            // activity-peek rows to the next service/group, and re-stamps that row's identity.
            UiIntent::SelectUp => self.move_selection(SelectStep::Up),
            UiIntent::SelectDown => self.move_selection(SelectStep::Down),
            UiIntent::SelectFirst => self.move_selection(SelectStep::First),
            UiIntent::SelectLast => self.move_selection(SelectStep::Last),
            UiIntent::FilterBegin => self.ui.filter.begin(),
            UiIntent::FilterPush(c) => self.ui.filter.push(c),
            UiIntent::FilterPop => self.ui.filter.pop(),
            UiIntent::FilterConfirm => self.ui.filter.confirm(),
            UiIntent::FilterClear => self.ui.filter.clear(),
            // The lens is state-only and the needle is name-only, so the toggle touches
            // neither the filter nor the collapse set — the two axes stay independent.
            UiIntent::FilterBusyToggle => self.ui.busy_only = !self.ui.busy_only,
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
            // Flat view has no headers, so the group folds have nothing to act on. They are
            // inert rather than silently rewriting a collapse set nothing on screen reflects —
            // and the `?` legend drops their rows while flat, so no surface advertises a dead
            // key. (`ToggleCollapse` needs no guard: it dispatches on the selected row kind,
            // and flat view offers only service rows, so it always takes the peek branch.)
            UiIntent::GroupCollapse
            | UiIntent::GroupExpand
            | UiIntent::GroupCollapseAll
            | UiIntent::GroupExpandAll
                if !self.ui.grouped => {}
            UiIntent::GroupCollapse => self.collapse_selected_group(),
            UiIntent::GroupExpand => self.expand_selected_group(),
            UiIntent::GroupExpandAll => self.expand_all_groups(),
            UiIntent::GroupCollapseAll => self.collapse_all_groups(),
            UiIntent::ViewToggle => self.toggle_view(),
            UiIntent::TreeOpen => self.enter_run_view(),
            UiIntent::TreeExit => self.exit_run_view(),
            UiIntent::RunFocusToggle => self.toggle_run_focus(),
            UiIntent::RunScopeToggle => self.toggle_run_scope(),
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

    /// Toggle the info view for the **selected** service (`i`, ADR-0030): from the list,
    /// enter `Info{selected}`; from the info view, return to the list. A no-op in the
    /// list view when nothing is selected. The info view is a static detail page, so
    /// there is no scroll state to reset (unlike [`enter_run_view`](Self::enter_run_view)).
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
        // The one `enter`/`space` handler, dispatched on the selected row kind: a **group**
        // header toggles its collapse (ADR-0066); a **service** toggles its activity peek (the
        // third expand level), then refreshes it so the newly-opened peek populates immediately
        // rather than after the next ≤1 s heartbeat. Resolve an owned target first so the
        // `visible_rows()` borrow ends before `self.ui`/`refresh_peek` mutate.
        enum Target {
            Group(String),
            Service(String),
        }
        let target = match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Group { name, .. }) => Target::Group(name.to_string()),
            Some(VisibleRow::Service { card, .. }) => Target::Service(card.name.clone()),
            _ => return,
        };
        match target {
            Target::Group(name) => self.ui.toggle_collapse(name),
            Target::Service(name) => {
                self.ui.toggle_peek(name);
                self.refresh_peek();
            }
        }
    }

    /// Move the list cursor one [`SelectStep`] and **re-stamp** the identity of the row it
    /// lands on. The index arithmetic runs against the rows as they are now — the current
    /// position is the cursor's key resolved fresh
    /// ([`resolve_selection`](Self::resolve_selection)) — then snaps onto the nearest
    /// selectable row, biased in the travel direction, so `j`/`k` (and `g`/`G`) step **over**
    /// the non-selectable activity-peek rows to the next service/group; at an edge the snap
    /// falls back the other way (a `G` onto a peeked last service snaps back up to it). An
    /// empty row set clears the cursor.
    fn move_selection(&mut self, step: SelectStep) {
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.ui.clear_selection();
            return;
        }
        let last = rows.len() - 1;
        let cur = self.resolve_selection(&rows);
        let (raw, prefer_down) = match step {
            SelectStep::Up => (cur.saturating_sub(1), false),
            SelectStep::Down => ((cur + 1).min(last), true),
            SelectStep::First => (0, true),
            SelectStep::Last => (last, false),
        };
        let idx = nearest_selectable(&rows, raw, prefer_down);
        // Own the key before writing `self.ui`, so the `visible_rows()` borrow ends first —
        // the shape `toggle_selected_collapse` uses.
        match row_key(&rows[idx]) {
            Some(key) => self.ui.select_key(key, idx),
            // Unreachable: `nearest_selectable` only returns a non-selectable row for a
            // degenerate all-peek set, which cannot be built (a peek always follows a service).
            None => self.ui.clear_selection(),
        }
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
            // A lane row belongs to no group, so a directional key that fell through to
            // `overview.group_collapse` there folds nothing. `selected_index` never rests on
            // a peek row, the section's blank separator or its header, so those are
            // unreachable in practice.
            VisibleRow::Queue { .. }
            | VisibleRow::Peek { .. }
            | VisibleRow::Spacer
            | VisibleRow::QueuesHeader => return None,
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
            self.ui.select_key(RowKey::Group(name.clone()), row);
            self.ui.set_collapsed(name, true);
        }
    }

    /// Expand the selected row's group (`l`/`→`, ADR-0066) and move the selection onto that
    /// group's header — the mirror of [`collapse_selected_group`](Self::collapse_selected_group).
    /// On an already-expanded parent this only moves the selection (never a silent no-op on
    /// a leaf).
    fn expand_selected_group(&mut self) {
        if let Some((name, row)) = self.selected_group_target() {
            self.ui.select_key(RowKey::Group(name.clone()), row);
            self.ui.set_collapsed(name, false);
        }
    }

    /// Expand **every** group (`L`, ADR-0066): insert each group path into the `expanded` set.
    /// Sources its paths from [`expanded_rows`](Self::expanded_rows), **not** the visible set: a
    /// descendant header currently hidden under a collapsed ancestor must be expanded too, or
    /// `L` leaves the tree half-open (ADR-0073). Since that set reads the needle axis alone, `L`
    /// under the busy lens also expands the groups whose members are all quiet — deliberate: the
    /// lens is display-only everywhere else in the model (it never mutates the collapse set), so
    /// it has no business shaping a persistent write either, and the alternative leaves a tree
    /// that reads half-open the moment the lens comes off. The write is purely additive
    /// (`set_collapsed(…, false)`), so nothing can regress through it.
    fn expand_all_groups(&mut self) {
        let names: Vec<String> = self
            .expanded_rows()
            .into_iter()
            .filter_map(|row| match row {
                VisibleRow::Group { name, .. } => Some(name.to_string()),
                VisibleRow::Service { .. }
                | VisibleRow::Peek { .. }
                | VisibleRow::Queue { .. }
                | VisibleRow::Spacer
                | VisibleRow::QueuesHeader => None,
            })
            .collect();
        for name in names {
            self.ui.set_collapsed(name, false);
        }
    }

    /// Collapse **every** group (`H`, ADR-0066): clear the `expanded` set (empty ⇒ all
    /// collapsed). A member row hidden by the fold *renders* on its group header — its
    /// identity resolves there by the ancestor walk — without the cursor forgetting the
    /// member, so a following `L` puts it back where it was.
    fn collapse_all_groups(&mut self) {
        self.ui.collapse_all_groups();
    }

    /// Flip the overview between the flat list (the boot default) and the grouped tree (`v`).
    /// The collapse set is untouched in both directions — flat view ignores it, grouped view
    /// finds it exactly as it was left, including the boot seed
    /// ([`seed_expanded_groups`](Self::seed_expanded_groups)), so the first `v` of a session
    /// lands on an expanded tree — so a round trip restores the previous view whole. The cursor
    /// rides its row **identity** across the flip with nothing to save: a selected service
    /// keeps the selection, and a selected header (which has no flat counterpart) resolves onto
    /// its first member in flat view and back onto the header on the way home
    /// ([`resolve_selection`](Self::resolve_selection) steps 3 and 2).
    fn toggle_view(&mut self) {
        self.ui.grouped = !self.ui.grouped;
    }

    /// Open the combined **run view** for the **selected** service (`o`, ADR-0071): enter
    /// `Run{selected, focus: Log}` — the full-screen **log**, the tree ready behind it
    /// (ADR-0076) — reset the tree collapse overrides + both panes' scroll (tree following the
    /// frontier, log following the tail), and land the tree cursor on the first root. A no-op
    /// when nothing is selected. The overrides are cleared on every (re)enter so the tree opens
    /// at its per-kind defaults (agents collapsed, the skeleton expanded) and one service's
    /// node ids never bleed onto another's tree (ids are per-service). The log opens
    /// fresh-following (ADR-0027) so it tails the latest output the moment it is on screen.
    fn enter_run_view(&mut self) {
        if let Some(name) = self.selected_card().map(|c| c.name.clone()) {
            self.ui.view = ViewMode::Run {
                service: name,
                focus: Pane::Log,
            };
            self.ui.tree_overrides.clear();
            self.ui.tree_body_expanded.clear();
            self.ui.tree_scroll = TreeScroll::Following;
            self.ui.log_scroll = LogScroll::default();
            self.ui.log_scoped = false;
            self.ui.tree_cursor = self
                .tree_card()
                .and_then(|card| card.trace.roots().first().copied());
        }
    }

    /// Return to the list view (`o`/`Esc` in the run view, ADR-0071); a no-op when already
    /// in the list.
    fn exit_run_view(&mut self) {
        self.ui.view = ViewMode::List;
    }

    /// Swap which [`Pane`] the run view shows (`Tab`, ADR-0071/ADR-0076): tree ↔ log. Both
    /// panes' views are still built every frame and each keeps its own scroll state; only the
    /// focus discriminator — which pane is drawn and keyed — moves. A no-op outside the run
    /// view.
    fn toggle_run_focus(&mut self) {
        if let ViewMode::Run { focus, .. } = &mut self.ui.view {
            *focus = match focus {
                Pane::Tree => Pane::Log,
                Pane::Log => Pane::Tree,
            };
        }
    }

    /// Drive the run view's **log scope** (`s`, ADR-0071 slice C, ADR-0076) — pane-dependent,
    /// because with one pane on screen the key means two different things. A stray `s` outside
    /// the run view is inert (the [`toggle_run_focus`](Self::toggle_run_focus) guard). Both
    /// arms re-follow the log (reset [`log_scroll`](UiState) to `Following`) so the new scope
    /// tails its latest output rather than a stale frozen offset into a different physical-row
    /// space.
    fn toggle_run_scope(&mut self) {
        match self.ui.view.run_focus() {
            // From the tree: "show me this node's output" — always scope on, then swap to the
            // log. Setting rather than toggling is what keeps a second `s` from the tree from
            // landing you on an *un*scoped log, which is never what the key means there.
            Some(Pane::Tree) => {
                self.ui.log_scoped = true;
                self.toggle_run_focus();
            }
            // From the log: an in-place toggle of the scope the pane's own title names.
            Some(Pane::Log) => self.ui.log_scoped = !self.ui.log_scoped,
            None => return,
        }
        self.ui.log_scroll = LogScroll::Following;
    }

    /// The node id the log pane is currently scoped to (ADR-0071 slice C), or `None` for the
    /// whole-service log. `Some(id)` only when the run view is open **and** scoping is on
    /// **and** the tree cursor sits on a node — the single resolver both the render
    /// ([`log_view`](crate::logview::log_view)) and the scroll clamp
    /// ([`log_line_count`](Self::log_line_count)) read, so they can never count different
    /// physical-row spaces. Live off the cursor, so a cursor move re-scopes with no extra state.
    pub(crate) fn log_scope_node(&self) -> Option<u64> {
        (self.ui.view.is_run() && self.ui.log_scoped)
            .then_some(self.ui.tree_cursor)
            .flatten()
    }

    /// The display label for the log pane's current scope (ADR-0071 slice C): the scoped node's
    /// [`node_line`](crate::treeview::node_line) — the same single-line label the tree row and
    /// the peek render — or `None` when unscoped / the cursor node is gone from the trace. Feeds
    /// [`LogView::scope`](crate::logview::LogView), which the shell composes into the `Log ·
    /// <node>` pane title.
    pub(crate) fn log_scope_label(&self) -> Option<String> {
        let id = self.log_scope_node()?;
        let node = self.log_card()?.trace.get(id)?;
        Some(treeview::node_line(node))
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

    /// Expand every run-tree node (`L`, ADR-0068): record an **expanded** override on every
    /// parent, then re-settle. `L` must override the per-kind default (a default-collapsed
    /// agent opens too), so it writes explicit `false` overrides rather than clearing the
    /// map — a clear would leave agents at their collapsed default.
    fn tree_expand_all(&mut self) {
        for id in self.tree_parent_ids() {
            self.ui.tree_overrides.insert(id, false);
        }
        self.resettle_tree_cursor();
    }

    /// Collapse every run-tree parent (`H`, ADR-0068): record a **collapsed** override on every
    /// node with children, then re-settle the cursor onto the nearest visible row (a deep
    /// cursor is now hidden under a collapsed ancestor).
    fn tree_collapse_all(&mut self) {
        for id in self.tree_parent_ids() {
            self.ui.tree_overrides.insert(id, true);
        }
        self.resettle_tree_cursor();
    }

    /// Every run-tree node id with children (walked from the roots) — the parents `L`/`H`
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

    /// Re-anchor a card's next-run `deadline` from a live `service_next_run` frame — the
    /// between-snapshots counterpart to the app-side snapshot seed (ADR-0070 §2). A poller
    /// re-reports a fresh interval every beat, so this keeps the `Next` cell counting down
    /// instead of decaying to `0s`; `None` clears it. Stamps unconditionally (no badge
    /// check), the same as the snapshot seed: the off-`Idle` invariant is upheld elsewhere —
    /// [`CardModel::enter`] clears the field on any real transition and the `next_cell` render
    /// gate only paints `Next` on an `Idle` badge. An unknown service (no card) is ignored.
    pub fn stamp_next_run(&mut self, service: &str, deadline: Option<Instant>) {
        if let Some(card) = self.card_mut(service) {
            card.next_run_at = deadline;
        }
        self.refold_family_of(service);
    }

    /// Normalize the card list back to the daemon's **config order** after a reload batch
    /// (ADR-0066: a group appears where its first member appears in config order). The
    /// `Added` fold appends, so a reload that adds a service leaves the list diverged from
    /// the config until this pass runs; a stable sort by [`config_order_rank`] restores it,
    /// group placement included — [`build_rows`](Self::build_rows) derives group order from
    /// first appearance in `self.cards`, so moving a group's first member moves the group.
    ///
    /// Idempotent, so the caller runs it on **every** applied reload rather than only on one
    /// that added something: a list already diverged by an earlier reload is repaired too.
    /// An empty `order` (a no-change/failed reload, or an older daemon that states none)
    /// leaves the list alone. The selection needs no bookkeeping here: it is the row's
    /// *identity*, resolved fresh on every read, so a reorder moves the cursor with its row
    /// rather than leaving it on whatever slid into that index.
    ///
    /// This is a direct model method rather than a [`ServiceEvent`] because it is a batch
    /// operation over the whole card set, not a per-service transition — the same shape as
    /// [`stamp_next_run`](Self::stamp_next_run).
    pub fn apply_config_order(&mut self, order: &[String]) {
        if order.is_empty() {
            return;
        }
        self.cards
            .sort_by_key(|card| config_order_rank(order, &card.name));
        // A family row sits at its lead copy, which the reorder may have moved.
        self.regroup_families();
    }

    /// Fold one captured [`LogLine`] into its service's scrollback ring (ADR-0027).
    /// Unknown service names (a card we were not seeded with) are ignored. A **following**
    /// log view auto-scrolls to the new bottom on the next render (the scroll state is
    /// derived from the live line count), so no scroll bookkeeping is needed for it. A
    /// **frozen** view of *this* service, however, must have its anchor followed down by
    /// one per front-eviction so its content stays fixed under the ring's drop-oldest push
    /// (via [`LogScroll::on_evict`]).
    ///
    /// The card's [`LogSeam`] is consulted **first**: a line the on-attach backfill already
    /// pushed from the in-progress `run.log` on disk, arriving a second time on the live wire,
    /// is refused here — the ring's idempotent key, the log's analogue of the tree's same-id
    /// `Opened` no-op. The backfill pushes through this same method and arms the seam *after*,
    /// so it never filters itself.
    pub fn apply_log(&mut self, line: LogLine) {
        if let Some(card) = self.card_mut(&line.service) {
            if !card.log_seam.admit(&line.line) {
                return;
            }
        }
        // The row the line shows on — the family's for a copy of a multi-copy service — is the
        // ring a log view can be watching, so it is the one whose evictions move the anchor.
        // Resolved before the mutable card borrow; `log_service` is `None` outside the log
        // view, so a background service (or the list/info views) never moves the anchor.
        let row = self.row_name(&line.service).to_string();
        let viewed = self.ui.view.log_service() == Some(row.as_str());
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
        // A copy's line also joins its family's ring, in arrival order, its node rewritten
        // into the family tree's ids so the run view's leaf bodies and node scope still work.
        let family_entry = self.families.get(&row).map(|family| LogEntry {
            node: incoming
                .node
                .and_then(|id| family.trace.node(&line.service, id)),
            ..incoming.clone()
        });
        // The log pane's live node scope (ADR-0071 slice C): eviction is measured in the
        // *scoped* physical-row space when the log pane is scoped, so a frozen scoped view on a
        // busy service doesn't jitter when a line for a *different* node evicts (see
        // [`front_evicted_rows`]). `None` (unscoped) reproduces the whole-service accounting.
        let scope = self.log_scope_node();
        // How many **physical rows** this push evicts from the (optionally scoped) view, if the
        // ring is already at capacity (a drop-oldest ring evicts exactly then) — see
        // [`front_evicted_rows`] for the marker-cancellation reasoning.
        let evicted_rows = self
            .row_card(&row)
            .filter(|c| c.log.len() == c.log.capacity())
            .map(|c| {
                front_evicted_rows(
                    &c.log,
                    family_entry.as_ref().unwrap_or(&incoming),
                    width,
                    scope,
                )
            });
        // Scope the `&mut card` borrow to the push so it ends before we touch `self.ui`.
        if let Some(card) = self.card_mut(&line.service) {
            card.log.push(incoming);
            // A log line emitted **from a run** is observable activity — stamp the list
            // `Liveness` last-output anchor to now (the live mechanism, ADR-0030). Output with
            // no run in flight (the boot lifecycle's sandbox narration, `init`/`cleanup`) is
            // not a run, so it does not move the column: this is the client twin of the
            // daemon's `run_started_at` gate on its broadcast sinks, and without it a
            // dashboard held open across a daemon restart re-anchors every card on the restart
            // instant. The backfill's replayed folds also land here, and `seed_activity`
            // overrides whatever they left with the daemon's recorded time.
            if card.in_flight_since.is_some() {
                card.last_activity_at = Some(Instant::now());
            }
        }
        if let (Some(entry), Some(family)) = (family_entry, self.families.get_mut(&row)) {
            family.card.log.push(entry);
        }
        self.refold_family_of(&line.service);
        if viewed {
            if let Some(n) = evicted_rows {
                self.ui.log_scroll.on_evict(n);
            }
        }
        // Pull a peeked service's tree snapshot forward in lockstep with the age stamp above,
        // so the inline peek doesn't lag the reset `Last Activity` cell by up to a heartbeat.
        // A log push never touches `card.trace`, so this reproduces the current snapshot — a
        // content no-op today, kept for symmetry with the trace sibling below.
        self.refresh_peek_for(&line.service);
    }

    /// Fold one [`TraceEvent`](afkd_engine::trace::TraceEvent) into its service's run
    /// tree (ADR-0068) — the structural sibling of [`apply_log`](Self::apply_log).
    /// Unknown service names (a card we were not seeded with) are ignored, exactly as the
    /// log fold ignores them.
    pub fn apply_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent) {
        self.fold_trace(service, event, true);
    }

    /// Fold one **replayed** trace event — a node the daemon read back off its own persisted
    /// `trace.jsonl` and served to a remote client ahead of the live stream (ADR-0068 decision
    /// 5's remote amendment) — into its service's run tree. The tree fold and the peek refresh
    /// are literally [`apply_trace`](Self::apply_trace)'s; only the list `Liveness` last-output
    /// stamp is skipped, because a replay of minutes-old history is not output *now*: stamping it
    /// would make every remote card read `0s` on attach and tick up from there, discarding
    /// the daemon's authoritative `last_activity_ms` the snapshot just seeded. (The *local*
    /// backfill folds through `apply_trace` instead and re-asserts the wire's value afterwards
    /// with `seed_activity`, blank included.)
    pub fn apply_replayed_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent) {
        self.fold_trace(service, event, false);
    }

    /// The shared body of [`apply_trace`](Self::apply_trace) /
    /// [`apply_replayed_trace`](Self::apply_replayed_trace): fold the event into the service's
    /// tree, optionally stamping the last-output anchor, then rebuild the peek. Unknown service
    /// names (a card we were not seeded with) are ignored, exactly as the log fold ignores them.
    fn fold_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent, stamp: bool) {
        if let Some(family) = self
            .member_of
            .get(service)
            .and_then(|base| self.families.get_mut(base))
        {
            // A copy's event also lands in its family's tree, remapped onto the family's ids.
            family
                .trace
                .fold(service, event.clone(), &mut family.card.trace);
        }
        if let Some(card) = self.card_mut(service) {
            card.trace.apply(event);
            // A trace event (node open/close) emitted **from a run** is observable activity —
            // stamp the list `Liveness` last-output anchor to now, exactly as
            // [`apply_log`](Self::apply_log) does, and under the same in-flight gate (an
            // `init`/`cleanup` or boot-narration node is not a run). The backfill's replayed
            // folds are later overridden by `seed_activity`.
            if stamp && card.in_flight_since.is_some() {
                card.last_activity_at = Some(Instant::now());
            }
        }
        self.refold_family_of(service);
        // Rebuild this one service's peek in-band (if peeked) so the inline run tree reflects
        // the just-folded node in the same frame the age above resets — no 1-frame/heartbeat
        // lag. Scoped and gated: a busy collapsed service short-circuits and pays nothing.
        self.refresh_peek_for(service);
    }

    /// Arm a service's log [`LogSeam`] with `texts` — the tail its on-attach backfill just
    /// pushed, oldest → newest. Called once per **busy** backfilled service *after* its pushes,
    /// so the guard covers only the live replay that follows; a not-busy service is never armed
    /// (its `run.log` is final and can never re-stream). No-op for an unknown service name.
    pub fn arm_log_seam(&mut self, service: &str, texts: Vec<String>) {
        if let Some(card) = self.card_mut(service) {
            card.log_seam.arm(texts);
        }
    }

    /// Fold one **served** `run.log` tail line — a line the daemon read back off a TCP-attached
    /// client's newest run and served ahead of the live stream (ADR-0068 decision 5's remote
    /// *log* amendment) — into its service's scrollback ring, the wire twin of the local
    /// backfill's post-tree log fold. Unknown service names (a card we were not seeded with) are
    /// ignored, exactly as [`apply_log`](Self::apply_log) ignores them.
    ///
    /// The `text` is already the sanitized ring text (the daemon ran `sanitize_log_line` on its
    /// read, so it is byte-identical to the local path's), and the seam is [`Disarmed`] during the
    /// burst, so every served line is admitted through the very same `apply_log` the live stream
    /// uses — reusing all the scroll/peek/eviction accounting. For a **busy** service the texts
    /// accumulate in `served_log_backfill`; the `last` line drains it and, if busy, arms the
    /// [`LogSeam`] on the whole served tail — push-then-arm, exactly the local order, so the
    /// burst never filters itself and the daemon's live replay of the in-progress run's trailing
    /// lines folds once. A not-busy service arms nothing (its `run.log` is final).
    ///
    /// [`Disarmed`]: crate::logring::LogSeam::Disarmed
    pub fn apply_served_log(
        &mut self,
        service: &str,
        stamp: StampTime,
        text: String,
        busy: bool,
        last: bool,
    ) {
        // Push through the ring exactly as the live stream does — `Stdout`/`node: None` match the
        // local backfill's choice (a `run.log` is a flat transcript with no stream/node recorded).
        self.apply_log(LogLine {
            service: service.to_string(),
            stream: afkd_engine::log::LogStream::Stdout,
            stamp,
            line: text.clone(),
            node: None,
        });
        if let Some(card) = self.card_mut(service) {
            if busy {
                card.served_log_backfill.push(text);
            }
            if last {
                // Drain the accumulator on the final served line; a busy service arms its seam on
                // the whole tail (`arm` caps to the guard window), a not-busy one drains nothing
                // and stays `Disarmed` — matching the local `arm(empty) == Disarmed`.
                let texts = std::mem::take(&mut card.served_log_backfill);
                if busy {
                    card.log_seam.arm(texts);
                }
            }
        }
    }

    /// Seed a service's list `Liveness` last-output anchor to the **recorded** time the daemon
    /// crossed (ADR-0030), the on-attach backfill's override of the `now` stamp its replayed
    /// [`apply_log`](Self::apply_log)/[`apply_trace`](Self::apply_trace) folds left behind.
    /// Called once per backfilled service **after** its folds, so the last write wins and the
    /// cell reads an honest last-output age rather than `0s`. `at` is `None` when the daemon
    /// reports no activity at all (a service with no run on disk), which **blanks** the anchor
    /// rather than leaving a replayed fold's `now` behind — the wire is the single source, so
    /// "the daemon says blank" is as authoritative as "the daemon says *t*". No-op for an
    /// unknown service name.
    pub fn seed_activity(&mut self, service: &str, at: Option<Instant>) {
        if let Some(card) = self.card_mut(service) {
            card.last_activity_at = at;
        }
        self.refold_family_of(service);
    }

    /// Recompute every peeked service's cached activity snapshot ([`CardModel::peek`]) from its
    /// run tree — the **heartbeat-throttled** update behind the service-tree peek. The client
    /// calls this once per second off its 1 Hz heartbeat (and once on toggle-open, for instant
    /// feedback), so a busy service folding many `apply_trace` events between heartbeats yields
    /// exactly **one** peek recompute, not one per event: the per-line folds never touch
    /// `peek`, only this does. Each peeked service's snapshot is its run's **active branch**
    /// (the ancestor path down to the innermost container, then its newest [`PEEK_LINES`]
    /// children) as [`PeekLine`](treeview::PeekLine)s — the `<kind-glyph> <label> <detail>`
    /// label plus the OUT/TOOK/ST rail facts, indented with tree connectors
    /// ([`treeview::active_branch_peek`]); a service whose peek is closed has its snapshot
    /// cleared, so it never carries stale lines into a later re-open.
    pub fn refresh_peek(&mut self) {
        // A family's row card is a row like any other; its peek reads the family tree.
        let rows = self
            .cards
            .iter_mut()
            .chain(self.families.values_mut().map(|f| &mut f.card));
        for card in rows {
            if self.ui.is_peeked(&card.name) {
                Self::rebuild_peek(card);
            } else {
                card.peek.clear();
            }
        }
    }

    /// Rebuild one card's cached peek snapshot from its run tree — the run's **active branch**
    /// (root → innermost active container, then that container's newest [`PEEK_LINES`] children
    /// as the rolling leaf level) as [`PeekLine`](treeview::PeekLine)s, each carrying the
    /// guides/connector that nest it (see [`treeview::active_branch_peek`]). Shared by the
    /// heartbeat sweep [`refresh_peek`](Self::refresh_peek) and the scoped in-band
    /// [`refresh_peek_for`](Self::refresh_peek_for), so the two can't drift on the selector.
    /// Callers own the peeked-gate decision.
    fn rebuild_peek(card: &mut CardModel) {
        card.peek = treeview::active_branch_peek(&card.trace, PEEK_LINES);
    }

    /// Recompute **one** service's peek snapshot in-band, the moment its frame folds — the
    /// single-service twin of the heartbeat's [`refresh_peek`](Self::refresh_peek). Called from
    /// [`apply_trace`](Self::apply_trace)/[`apply_log`](Self::apply_log) right where they stamp
    /// `last_activity_at`, so a peeked service's peek and its `Last Activity` age move in
    /// lockstep instead of the peek lagging up to ~1s behind the next heartbeat. Gated on the
    /// service actually being peeked: a busy **collapsed** service pays nothing (its peek is
    /// owned by the sweep's `clear()` branch), and on-attach backfill — which replays folds
    /// before any user toggle — no-ops here because the `peeked` set is empty. Only rebuilds,
    /// never clears: the close-and-clear case stays with the sweep and the toggle path.
    ///
    /// A copy of a multi-copy service refreshes its family's row, the one that can be peeked.
    pub fn refresh_peek_for(&mut self, service: &str) {
        let row = self.row_name(service).to_string();
        if !self.ui.is_peeked(&row) {
            return;
        }
        let card = match self.families.get_mut(&row) {
            Some(family) => Some(&mut family.card),
            None => self.card_mut(&row),
        };
        if let Some(card) = card {
            Self::rebuild_peek(card);
        }
    }

    /// Fold one observed event into the model, stamped with its arrival instant
    /// `at`. Unknown service names (a card we were not seeded with) are ignored.
    ///
    /// The event folds into its copy's own card ([`fold_event`](Self::fold_event)); then the
    /// family that copy belongs to, if any, is refolded. An `Added`/`Dropped` moved the card
    /// set, so every family is rebuilt ([`regroup_families`](Self::regroup_families)); a
    /// lane-wide width names no service, so every family is refolded. A copy's new last error
    /// or breadcrumb is written through to its row: neither carries a time to fold by.
    pub fn apply(&mut self, event: ServiceEvent, at: Instant) {
        let service = event.service().map(str::to_string);
        let regroup = matches!(
            event,
            ServiceEvent::Added { .. } | ServiceEvent::Dropped { .. }
        );
        let faults = |m: &Self, service: &str| {
            m.cards
                .iter()
                .find(|c| c.name == service)
                .map(|c| (c.last_error.clone(), c.breadcrumb.clone()))
        };
        let before = service.as_deref().and_then(|s| faults(self, s));
        self.fold_event(event, at);
        match service {
            _ if regroup => self.regroup_families(),
            Some(service) => {
                let after = faults(self, &service);
                if let (Some((before, after)), Some(family)) = (
                    before.zip(after),
                    self.member_of
                        .get(&service)
                        .and_then(|base| self.families.get_mut(base)),
                ) {
                    if after.0 != before.0 {
                        family.card.last_error = after.0;
                    }
                    if after.1 != before.1 {
                        family.card.breadcrumb = after.1;
                    }
                }
                self.refold_family_of(&service);
            }
            None => self.refold_families(),
        }
    }

    /// The per-copy half of [`apply`](Self::apply): fold `event` into the card it names.
    fn fold_event(&mut self, event: ServiceEvent, at: Instant) {
        match event {
            ServiceEvent::Armed { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // A re-arm adopts any staged recipe (the operator's `r`), so the drift is
                    // gone: clear the stale sigil. Cleared here — on the arm — not on a run
                    // ok/fail, so a plain finished run never clears it while the instance
                    // still runs the old recipe.
                    card.stale = false;
                    // A fresh instance armed: drop the per-arm warning-diamond signal so the
                    // icon reverts to 🔹 on restart (the help legend / `card_icon` doc "clears
                    // on restart"). The cumulative `fail` is left alone — the info view's
                    // `Failures`/`Stats` keep their true since-seed story.
                    card.faulted_since_arm = false;
                    // A fresh arm also re-opens the crash count: the next crash is a new
                    // alarm, even if it faults on the same `init` for the same reason.
                    card.crash_counted = false;
                    // The engine confirms the service is armed: settle it `Idle`. Lift
                    // from `Starting` (the launch/restart transitional) — and recover a
                    // `Stopped`/`Crashed` card a re-arm landed on — but never downgrade a
                    // `Busy` card (a run already in flight settles via its own ok/fail).
                    if card.badge != Badge::Busy {
                        card.enter(Badge::Idle, at);
                    }
                }
            }
            ServiceEvent::Paused { service, paused } => {
                if let Some(card) = self.card_mut(&service) {
                    // The engine confirms the off-loaded control stop completed: settle
                    // the (optimistically `Stopping`) card to the terminal `Stopped`.
                    // `paused == false` is the resume mirror, and it lands `Starting`, not
                    // `Idle`: `rearm` emits it before the fresh thread runs its `init`, so
                    // the card holds the transitional for as long as `init` does and
                    // `ServiceArmed` above is what settles it `Idle`.
                    let badge = if paused {
                        Badge::Stopped
                    } else {
                        Badge::Starting
                    };
                    if paused {
                        // The force-abandon reclaim: a poisoned service reaches this
                        // terminal-stop edge by exactly one route — the daemon's
                        // `finish_stop` settling it once the abandoned thread finally
                        // joined. The leak is over, so the card is re-armable again and
                        // `[s]`/`[r]` come back with no daemon restart.
                        card.poisoned = false;
                    } else {
                        // The re-arm edge (`rearm` emits this before spawning the thread):
                        // re-open the crash count, since a service whose `init` faults again
                        // never reaches `Armed` and would otherwise go uncounted.
                        card.crash_counted = false;
                    }
                    card.enter(badge, at);
                }
            }
            ServiceEvent::Queued { service, queue } => {
                if let Some(card) = self.card_mut(&service) {
                    // The lane the engine named at the instant of the wait. Assigning is
                    // idempotent for a card the snapshot already seeded from config, and
                    // it names the lane on the metadata-less husk entry the host appends
                    // for a service the seed never saw. The **level** is not learned
                    // here: it is config metadata, and a husk has none — so its `Queue`
                    // row names the lane with no parenthetical.
                    card.queue = queue;
                    // `enter` (which also clears the seeded `next_run_at`), and
                    // deliberately **nothing else**: `in_flight_since` stays `None`, so
                    // `is_executing()` stays false — the icon strip keeps the small 🔹 and
                    // the header's `(n busy)` never counts a card that is burning nothing.
                    // The `RunStarted` that closes the wait is what starts the run clock.
                    card.enter(Badge::Queued, at);
                }
            }
            ServiceEvent::Checking { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The beat holds its lane (or needed none) and is asking its vendor for
                    // work: `enter` (which also clears the seeded `next_run_at`), and
                    // deliberately **nothing else**, exactly as the wait above — the check
                    // burns no run clock, so `in_flight_since` stays `None`,
                    // `is_executing()` stays false, the icon strip keeps the small 🔹 and
                    // the header's `(n busy)` never counts it. The `RunStarted` that
                    // follows a claim is what starts the run clock.
                    card.enter(Badge::Checking, at);
                }
            }
            ServiceEvent::CheckDone { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The check is over. A **compare-and-set** on the card still reading
                    // `Checking`, because this close lands after whatever the check started:
                    // a beat that claimed a unit is already back to `Idle` from its
                    // `RunOk`, and one the operator's `x` cut is optimistically `Stopping`
                    // — neither may be bounced. So the fold moves only the card this close
                    // still owns, the empty poll's, and the reappearing `Next Run` countdown
                    // (re-reported by the drive loop's next beat) is the operator's only
                    // tell. Deliberately **not** the `Armed` arm above: looking at a board
                    // says nothing about which recipe the instance runs, so `stale`,
                    // `faulted_since_arm` and `crash_counted` all survive it.
                    if card.badge == Badge::Checking {
                        card.enter(Badge::Idle, at);
                    }
                }
            }
            ServiceEvent::RunStarted { service } => {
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
            ServiceEvent::RunOk { service, elapsed } => {
                if let Some(card) = self.card_mut(&service) {
                    card.runs += 1;
                    Self::complete_run(card, at, LastRunOutcome::Ok, elapsed);
                    // Settle a completed run back to `Idle` — but only from `Busy`. If a
                    // control `Stop` already moved the card to `Stopping` mid-run, leave
                    // it draining; its `Paused`(true) confirmation will land it `Stopped`.
                    if card.badge == Badge::Busy {
                        card.enter(Badge::Idle, at);
                    }
                }
            }
            ServiceEvent::RunFailed {
                service,
                reason,
                elapsed,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // A **transient** run fault (ADR-0030): it does NOT change service
                    // state — the service stays armed and returns to `Idle`. The fault is
                    // surfaced only as the bumped Errors count + the "last error" line.
                    card.runs += 1;
                    card.fail += 1;
                    card.faulted_since_arm = true;
                    Self::complete_run(card, at, LastRunOutcome::Failed, elapsed);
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
                    // Per-agent-run usage (orthogonal to the run boundary): accumulate
                    // only the values the provider envelope confirmed, so an unconfirmed
                    // field adds nothing rather than a fabricated 0. A run that runs
                    // several agents folds in one event each. These add *on top of* the
                    // per-service baseline `seed_from_snapshot` stamps from the daemon
                    // snapshot: the daemon broadcasts a finish only after the
                    // client registered, so a post-attach finish is counted exactly once.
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
                    // A swallowed trigger/service diagnostic — NOT a run, and NOT a
                    // crash: `runs`/`fail` and the service **state** are untouched. It is
                    // a transient fault surfaced only via the Errors count + the "last error"
                    // line, so a non-run trigger error never masquerades as a state change.
                    card.errors += 1;
                    card.breadcrumb.clone_from(&reason);
                    // Record the fault reason for the info view's "last error" line (ADR-0030).
                    card.last_error = Some(reason);
                }
            }
            ServiceEvent::Crashed {
                service,
                reason,
                poisoned,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // An **involuntary** exit: the service is no longer running. Unlike a
                    // transient fault this DOES change state — to the terminal `Crashed`
                    // alarm. An init-fault crash is re-armable (`s`, can_start); a **poisoned**
                    // force-abandon is not — the `poisoned` flag gates `[s]` off at the two
                    // sites that read it (the footer and the dispatch, Decision 2). Also bump
                    // the Errors count + record the reason so it is legible in the Errors
                    // column and the info view's "last error" line — **once per alarm**
                    // (`crash_counted`), because the engine announces the same crash a second
                    // time when it parks the crashed thread. The badge/reason folds below are
                    // idempotent, and re-taking them is exactly what pulls a card whose
                    // `Start` raced the crash back out of its optimistic `Starting`.
                    if !card.crash_counted {
                        card.errors += 1;
                        card.crash_counted = true;
                    }
                    card.enter(Badge::Crashed, at);
                    card.in_flight_since = None;
                    // Set-only *within the crash fold*: a plain init-fault `Crashed` says
                    // nothing about a leaked thread, so it must not clear a poison. Only the
                    // `Paused { paused: true }` reclaim above lifts it.
                    if poisoned {
                        card.poisoned = true;
                    }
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
                self.begin_quitting(at);
            }
            // --- optimistic transitional group (ADR-0026): app-synthesized, folded
            // here so the in-flight start/stop transition stays in the one reducer. ---
            ServiceEvent::Starting { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The dashboard sent a `Start` (gated to a stopped/crashed card):
                    // reflect it arming until `Armed` settles it `idle`. A `Start` is a
                    // (re)start, so it re-anchors the info view's `Started` row (ADR-0034).
                    // Optimistic: snapshot what it overwrites, so a daemon `NoOp` can undo it.
                    card.enter_optimistic(Badge::Starting, at);
                    card.started_at = Some(at);
                }
            }
            ServiceEvent::Stopping { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // The dashboard sent a `Stop` (gated to an idle/busy card): reflect it
                    // draining until `Paused(true)` settles it `stopped`.
                    card.enter_optimistic(Badge::Stopping, at);
                }
            }
            ServiceEvent::ControlNoOp { service } => {
                // The daemon did nothing, so no settle event is coming: take the optimistic
                // edge back rather than tick a transitional badge forever, and say so. With
                // no edge pending (a run, a force, a restart of a terminal card mint none)
                // there is no badge to name; with one a real event already settled, the
                // command *did* land and the late frame is inert — nothing is posted.
                let refusal = self.card_mut(&service).and_then(|card| {
                    if card.optimistic.is_none() {
                        return Some(Refusal::NothingToDo {
                            service: service.clone(),
                        });
                    }
                    card.revert_optimistic()
                        .map(|badge| Refusal::AlreadyInState {
                            service: service.clone(),
                            badge,
                        })
                });
                if let Some(refusal) = refusal {
                    self.flash(Notice::Refused(refusal), at);
                }
            }
            ServiceEvent::ControlRefused { service, message } => {
                // The quitting daemon will not start this service again before the
                // restart: take back whatever optimistic edge the key minted — no settle
                // event is coming for it — and flash the daemon's reason.
                if let Some(card) = self.card_mut(&service) {
                    card.revert_optimistic();
                }
                self.flash(Notice::DaemonError(message), at);
            }
            // --- reconcile group (ADR-0028): app-synthesized, folded here so every
            // model transition stays in the one reducer. ---
            ServiceEvent::Added {
                service,
                trigger_label,
                trigger_detail,
                trigger_fields,
                confined,
                group,
                icon,
                description,
                queue,
                queue_priority,
                queue_parallelism,
                is_poller,
            } => {
                // Inserted as Stopped (not auto-started): seed a fresh card and set its
                // badge to `Stopped` so it renders `stopped` and `s` (can_start) works —
                // a `Starting` card could not be started.
                let mut card = CardModel::seed(service, trigger_label, confined);
                card.trigger_detail = trigger_detail;
                card.trigger_fields = trigger_fields;
                // Stamp the config-derived group/icon/description/queue post-seed (the seed
                // leaves them empty by design) so a reload-added card renders under its
                // declared group — and names its lane and its sentence — without a client
                // restart; parity with the `Changed` path.
                card.group = group;
                card.icon = icon;
                card.description = description;
                card.queue = queue;
                card.queue_priority = queue_priority;
                card.queue_parallelism = queue_parallelism;
                card.is_poller = is_poller;
                // Anchor the timing rows to the add instant (ADR-0034); `enter` stamps
                // `state_entered_at` as the badge moves Starting → Stopped.
                card.started_at = Some(at);
                card.enter(Badge::Stopped, at);
                // Appended, not positioned: the card's place in config order is settled for
                // the whole batch by the reload's `apply_config_order` pass, so this fold
                // stays a per-service transition and the order rule lives in one place.
                self.cards.push(card);
            }
            ServiceEvent::Changed {
                service,
                trigger_label,
                trigger_detail,
                trigger_fields,
                confined,
                group,
                icon,
                description,
                queue,
                queue_priority,
                queue_parallelism,
                is_poller,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // Overwrite only the config-derived metadata; a regroup moves the card
                    // to its new bucket on the next render, and an icon recolour or a
                    // re-worded description repaints in place — both are cosmetic, so
                    // neither arrives as a stale mark. The badge, ring, timing, and
                    // in-flight marker are the *live*
                    // state and stay untouched. An absent service is a no-op (mirrors
                    // `Orphaned`), so a `changed` for a card this client never seeded folds
                    // to nothing.
                    card.trigger_label = trigger_label;
                    card.trigger_detail = trigger_detail;
                    card.trigger_fields = trigger_fields;
                    card.confined = confined;
                    card.group = group;
                    card.icon = icon;
                    card.description = description;
                    card.queue = queue;
                    card.queue_priority = queue_priority;
                    card.queue_parallelism = queue_parallelism;
                    card.is_poller = is_poller;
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
            ServiceEvent::Staled { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // Flag only — the running badge is untouched (a stale service keeps
                    // running on its old recipe until the operator restarts it, ADR-0028).
                    card.stale = true;
                }
            }
            ServiceEvent::Dropped { service } => {
                // Removed and not running: pull the card entirely (ADR-0028). Selection
                // is a row identity resolved lazily on read, so the drop touches no
                // selection bookkeeping: a cursor on another service stays on it, and a
                // cursor on *this* one falls back positionally. An absent service
                // is a natural no-op (retain removes nothing), mirroring the
                // `Orphaned`/`Changed` absent-card tolerance.
                self.cards.retain(|c| c.name != service);
            }
            ServiceEvent::QueueParallelism { queue, parallelism } => {
                // Lane-scoped, not service-scoped: the parallelism belongs to the lane, so
                // **every** card that names it moves together. That is what makes the number
                // the same whichever member service was selected when `+` was pressed, and
                // what lets a second dashboard's next press start from the new value. A lane
                // no card names folds to nothing, like every other absent-target arm here.
                //
                // The empty name is **not** a lane and must be guarded explicitly: `""` is how
                // a lane-less card spells "no lane", so an unguarded match would make one
                // stray frame stamp a parallelism onto every unqueued service on the board —
                // and the info view would then grow a `Queue`-less card's phantom width.
                let named = !queue.is_empty();
                for card in self.cards.iter_mut().filter(|c| named && c.queue == queue) {
                    // The broadcast always names a width the lane really holds, so it is
                    // never absence: `Some`, unconditionally.
                    card.queue_parallelism = Some(parallelism);
                }
            }
        }
    }

    /// Mark the in-flight run as finished: fold the **engine-measured** `duration`
    /// carried on the completion event into `busy_total` (and, for an `Ok` outcome only,
    /// into the `ok_busy_total` the info view's `Avg run time` averages — a failed run's
    /// wall time is real runtime but not how long a run *usually* takes), record it as the
    /// `last_run` (its
    /// instant, `outcome`, and duration — the info view's `Last run` row, ADR-0034), and
    /// clear the in-flight marker. `at` is the completion instant (already carried by the
    /// `RunOk`/`RunFailed` arms) and stays the `last_run.at`; `duration` is the
    /// authoritative run span the engine timed, folded instead of `at - in_flight_since`
    /// so a run that starts and finishes inside one drain window (its arrival gap ≈ 0)
    /// still contributes its real ms. The `in_flight_since.is_some()` guard keeps a stray
    /// completion with no in-flight run folding nothing. The exact run count still
    /// advances via those arms (the `Runs` cell).
    fn complete_run(
        card: &mut CardModel,
        at: Instant,
        outcome: LastRunOutcome,
        duration: Duration,
    ) {
        if card.in_flight_since.is_some() {
            card.busy_total += duration;
            if outcome == LastRunOutcome::Ok {
                card.ok_busy_total += duration;
            }
            card.last_run = Some(LastRun {
                at,
                outcome,
                duration,
            });
        }
        card.in_flight_since = None;
    }

    /// Post a transient flash, stamped at `now`. Posting always overwrites, so a new
    /// message replaces the old one and resets its expiry window (A5). Clock-free: the
    /// instant arrives as data. Takes a [`Notice`] and nothing else: every status line is
    /// composed by [`Notice::text`].
    pub fn flash(&mut self, notice: Notice, now: Instant) {
        self.flash = Some(Flash {
            notice,
            posted_at: now,
        });
    }

    /// The live flash's rendered line as of `now`, or `None` if there is none or it has
    /// expired. The pure expiry decision (A2): a flash is live while `now` is within
    /// [`FLASH_TIMEOUT`] of its post. Read-only — an expired flash simply stops being
    /// reported, it is not mutated on read.
    pub fn flash_message(&self, now: Instant) -> Option<String> {
        let flash = self.flash.as_ref()?;
        (now.saturating_duration_since(flash.posted_at) < FLASH_TIMEOUT)
            .then(|| flash.notice.text())
    }
}

#[cfg(test)]
pub(crate) mod testkit {
    //! Shared **nested-namespace** fixture for the tree tests (ADR-0073). One definition,
    //! reachable from both surfaces that render it — the pure row flatten here and the
    //! `layout` render/footer assertions — the pattern `crates/app/src/parity.rs` and
    //! [`crate::keys::testkit`] established, so the two never assert over different trees.

    use std::time::Instant;

    use super::{Badge, CardModel, DashboardModel};

    /// Six services across mixed namespace depths (ADR-0073), deliberately adversarial: the
    /// `afkd` bucket holds both a **sub-namespace** and a **direct** service; the sibling order
    /// is not alphabetical (and the sub-namespace is written *first*, so it is not last and its
    /// children draw a `│` continuation); a bare service is interleaved between namespaces; one
    /// branch runs three levels deep and ends in a **wide CJK** leaf; and the root group
    /// `selfdev` collides by name with the nested `afkd::selfdev`.
    ///
    /// Config order: `afkd::selfdev::builder`, `afkd::selfdev::critic`, `afkd::top`, `loose`,
    /// `ops::db::backup::夜間`, `selfdev::standalone`. The fixture parks **grouped and
    /// collapsed** — it stamps `group` *after* `DashboardModel::seed`, so
    /// [`seed_expanded_groups`](DashboardModel::seed_expanded_groups) saw no groups and the one
    /// [`ViewToggle`](super::UiIntent::ViewToggle) below lands on an empty collapse set. That
    /// is the fixture's own choice, not the boot default (which is flat, ADR-0066 amendment) —
    /// see [`namespaced_boot`] for the production boot path. A test that wants rows expands
    /// what it needs.
    pub(crate) fn nested() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd::selfdev::builder", "manual", false),
                CardModel::seed("afkd::selfdev::critic", "manual", false),
                CardModel::seed("afkd::top", "manual", false),
                CardModel::seed("loose", "manual", false),
                CardModel::seed("ops::db::backup::夜間", "manual", false),
                CardModel::seed("selfdev::standalone", "manual", false),
            ],
        );
        // The group is the full parent path the config lowering derives (ADR-0072 step 1).
        for (card, group) in m.cards.iter_mut().zip([
            "afkd::selfdev",
            "afkd::selfdev",
            "afkd",
            "",
            "ops::db::backup",
            "selfdev",
        ]) {
            card.group = group.to_string();
        }
        m.apply_intent(super::UiIntent::ViewToggle);
        m.select_initial();
        m
    }

    /// A board holding **multi-copy families** (ADR-0047 #8, as amended 2026-10-20) — the one
    /// fixture the family model tests and the layout/shell goldens share, so the row set they
    /// assert over and the rows they render are one board. Config order:
    ///
    /// - `selfdev.discuss`, idle;
    /// - `selfdev.develop.0`/`.1`/`.2` — an `instances 3` pool. Copies 0 and 1 are busy, copy 0
    ///   the longer-running (since the seed instant, copy 1 since 70s later), copy 2 idle; all
    ///   three wait on the `selfdev.gpu` lane, two holding it;
    /// - `selfdev.review`, idle;
    /// - `harbour.夜間_backup.0` — an `instances auto` pool down to its copy 0, busy since 2m
    ///   after the seed: a wide-unicode family of one, the shape a pool takes before it mints.
    ///
    /// Groups are stamped before the seed, so it boots flat with its families formed.
    pub(crate) fn family_board() -> DashboardModel {
        let started = Instant::now();
        let card = |name: &str, group: &str, badge: Badge, busy_since: Option<u64>| {
            let mut c = CardModel::seed(name, "Every 1h", false);
            c.group = group.to_string();
            c.badge = badge;
            c.in_flight_since = busy_since.map(|s| started + std::time::Duration::from_secs(s));
            c
        };
        let copy = |n: usize, badge: Badge, busy_since: Option<u64>| {
            let mut c = card(
                &format!("selfdev.develop.{n}"),
                "selfdev",
                badge,
                busy_since,
            );
            c.queue = "selfdev.gpu".to_string();
            c.queue_parallelism = Some(2);
            c
        };
        DashboardModel::seed(
            "daemon.afkd",
            started,
            vec![
                card("selfdev.discuss", "selfdev", Badge::Idle, None),
                copy(0, Badge::Busy, Some(0)),
                copy(1, Badge::Busy, Some(70)),
                copy(2, Badge::Idle, None),
                card("selfdev.review", "selfdev", Badge::Idle, None),
                card("harbour.夜間_backup.0", "harbour", Badge::Busy, Some(120)),
            ],
        )
    }

    /// Seven services under a **v2** config (lang-v2 §3.6), where every identity is
    /// `package.name` and the package is its group. Adversarial where a `.` split would go
    /// wrong: a pool's copies `selfdev.develop.0`/`.1` (§12.5 — two dots, the last one part of
    /// the leaf), a wide-unicode leaf `harbour.夜間_backup`, a main-package service `nightly`
    /// and a main-package pool copy `develop.0` (both top level, group `""`), and an **orphan**
    /// `lunchbox.digest` whose package is gone, so it too stands at top level, qualified behind
    /// its 🪦 marker. The two pools are multi-copy families (ADR-0047 #8, as amended
    /// 2026-10-20), so the board shows six rows: `selfdev.develop ×2` and `develop ×1` each
    /// stand for their copies.
    ///
    /// Every card is `Idle` and the groups are stamped *before* `DashboardModel::seed`, so the
    /// board boots the way production does — flat, cursor on `alpha.svc` — and its first
    /// [`ViewToggle`](super::UiIntent::ViewToggle) lands on a fully expanded tree.
    pub(crate) fn packages() -> DashboardModel {
        let card = |name: &str, group: &str, orphan: bool| {
            let mut c = CardModel::seed(name, "monthly", false);
            c.group = group.to_string();
            c.badge = Badge::Idle;
            c.orphan = orphan;
            c
        };
        DashboardModel::seed(
            "daemon.afkd",
            Instant::now(),
            vec![
                card("alpha.svc", "alpha", false),
                card("selfdev.develop.0", "selfdev", false),
                card("selfdev.develop.1", "selfdev", false),
                card("harbour.夜間_backup", "harbour", false),
                card("nightly", "", false),
                card("develop.0", "", false),
                card("lunchbox.digest", "", true),
            ],
        )
    }

    /// Five services whose **leaves collide across namespaces** — the ambiguity the flat view
    /// exists to resolve: `lunchbox::refine` and `internal::refine` share the leaf `refine`, so
    /// a leaf-only spelling names two different services. Deliberately adversarial beyond that:
    /// config order is not alphabetical, a bare (un-namespaced) card sits between namespaces,
    /// and the longest name is a **three-level, wide-CJK** one (`ops::db::backup::夜間`) whose
    /// qualified spelling is far wider than its leaf — the case the flat `Service` column has
    /// to measure. Parks **grouped and collapsed** for the same reason [`nested`] does (a
    /// post-seed `group` stamp, so the one `ViewToggle` finds an empty collapse set); the
    /// production boot path is [`namespaced_boot`].
    ///
    /// Config order: `lunchbox::refine`, `lunchbox::promo`, `internal::refine`, `standalone`,
    /// `ops::db::backup::夜間`.
    pub(crate) fn ambiguous_leaves() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("lunchbox::refine", "manual", false),
                CardModel::seed("lunchbox::promo", "manual", false),
                CardModel::seed("internal::refine", "manual", false),
                CardModel::seed("standalone", "manual", false),
                CardModel::seed("ops::db::backup::夜間", "manual", false),
            ],
        );
        for (card, group) in
            m.cards
                .iter_mut()
                .zip(["lunchbox", "lunchbox", "internal", "", "ops::db::backup"])
        {
            card.group = group.to_string();
        }
        m.apply_intent(super::UiIntent::ViewToggle);
        m.select_initial();
        m
    }

    /// The same adversarial name set as [`ambiguous_leaves`] — colliding leaves
    /// (`lunchbox::refine`/`internal::refine`), a bare `standalone` between namespaces, and a
    /// three-level wide-CJK `ops::db::backup::夜間` — but with `group` stamped on each
    /// [`CardModel`] **before** `DashboardModel::seed`, so what the test reads is the real
    /// production boot path: the flat default *and*
    /// [`seed_expanded_groups`](DashboardModel::seed_expanded_groups)'s expansion of every group
    /// path. No intent is applied, so `visible_rows()` here is literally frame one.
    ///
    /// Config order: `lunchbox::refine`, `lunchbox::promo`, `internal::refine`, `standalone`,
    /// `ops::db::backup::夜間`.
    pub(crate) fn namespaced_boot() -> DashboardModel {
        let cards = [
            ("lunchbox::refine", "lunchbox"),
            ("lunchbox::promo", "lunchbox"),
            ("internal::refine", "internal"),
            ("standalone", ""),
            ("ops::db::backup::夜間", "ops::db::backup"),
        ]
        .into_iter()
        .map(|(name, group)| {
            let mut card = CardModel::seed(name, "manual", false);
            card.group = group.to_string();
            card
        })
        .collect();
        DashboardModel::seed("root.conf", Instant::now(), cards)
    }

    /// The **queue-lane** fixture, shared by the row flatten here, the `layout` band/footer
    /// assertions and the `shell` render/style ones — deliberately adversarial across every
    /// axis the `Queues` section has:
    ///
    /// - **three lanes**, so the band's fixed fields are held against more than one: `ops::gpu`
    ///   at parallelism 3 with one `Busy`, one `Checking` (a claim-bearing poll, which *holds*
    ///   its lane) and one `Queued` member — so a lane drawing both a bar and a waiting pip is
    ///   live; `ops::io` at 1 with an idle member, drawing a shorter bar and no pip at all;
    ///   and `wide` at 12 — a bar longer than the field's own floor, so the fitted fold and its
    ///   `+N` are live on the fixture, into the same columns;
    /// - one member of `ops::gpu` carrying **no width at all**, so the lane's `max` fold is
    ///   exercised rather than assumed;
    /// - lanes named **out of alphabetical order** in config order (`wide` first), so the
    ///   sort is not vacuous, and a lane name spelling a `::`;
    /// - a **grouped** board with a long, wide-CJK service name that sets the `Service`
    ///   column, a nested member and a bare un-namespaced service — so the lane rows' column
    ///   origin is measured against a real top-level row rather than a lone flush one;
    /// - a **lane-less** service, so "a card naming no lane joins no lane" is live.
    ///
    /// Parks grouped with every group expanded, cursor on the first row.
    pub(crate) fn queue_board() -> DashboardModel {
        let cards = [
            // (name, group, lane, parallelism, badge)
            (
                "ops::db::backup::夜間",
                "ops::db::backup",
                "wide",
                Some(12),
                super::Badge::Idle,
            ),
            (
                "ops::gpu-render",
                "ops",
                "ops::gpu",
                Some(3),
                super::Badge::Busy,
            ),
            (
                "ops::gpu-encode",
                "ops",
                "ops::gpu",
                Some(3),
                super::Badge::Checking,
            ),
            // The husk: a card that learned its lane from a live `Queued` event and never
            // saw config metadata, so it reports no width. The lane's `max` keeps the row
            // at 3.
            (
                "ops::gpu-thumb",
                "ops",
                "ops::gpu",
                None,
                super::Badge::Queued,
            ),
            (
                "shipping::io-sync",
                "shipping",
                "ops::io",
                Some(1),
                super::Badge::Idle,
            ),
            ("lonely", "", "", None, super::Badge::Idle),
        ]
        .into_iter()
        .map(|(name, group, lane, parallelism, badge)| {
            let mut card = CardModel::seed(name, "Every 5m", false);
            card.group = group.to_string();
            card.queue = lane.to_string();
            card.queue_parallelism = parallelism;
            card.badge = badge;
            card
        })
        .collect();
        let mut m = DashboardModel::seed("root.conf", Instant::now(), cards);
        m.apply_intent(super::UiIntent::ViewToggle); // the grouped board
        m.apply_intent(super::UiIntent::GroupExpandAll);
        m.select_initial();
        m
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{ambiguous_leaves, namespaced_boot, nested, queue_board};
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

    /// Fold an `Opened` carrying a `detail` (node `id` under `parent`) — a tool node puts its
    /// headline in `label` and the command/args in `detail`, which the peek must append.
    fn topen_detail(
        m: &mut DashboardModel,
        service: &str,
        id: u64,
        parent: Option<u64>,
        kind: afkd_engine::trace::NodeKind,
        label: &str,
        detail: &str,
    ) {
        m.apply_trace(
            service,
            afkd_engine::trace::TraceEvent::Opened {
                node: afkd_engine::trace::TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: detail.into(),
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
    fn backfill_then_same_generation_live_leaves_two_roots() {
        // ADR-0068 on-attach backfill: a client backfills a completed run from disk
        // (ids 1–3, all closed) into a card's tree, then the *same generation* daemon runs a
        // fresh run live (ids 4–6). Because the live ids continue past the backfilled ones,
        // both runs coexist: two roots, six nodes, and `newest`/the frontier track the live
        // edge — the live stream extends the tree, no duplicate/mis-nested node.
        let mut m = model();
        // Backfilled completed run.
        topen(&mut m, "svc", 1, None, "wf-a");
        topen(&mut m, "svc", 2, Some(1), "a1");
        topen(&mut m, "svc", 3, Some(1), "a2");
        for id in [2, 3, 1] {
            tclose(&mut m, "svc", id, afkd_engine::trace::NodeStatus::Ok);
        }
        // A fresh same-generation live run (ids continue upward).
        topen(&mut m, "svc", 4, None, "wf-b");
        topen(&mut m, "svc", 5, Some(4), "b1");
        topen(&mut m, "svc", 6, Some(4), "b2");

        let tree = &card(&m, "svc").trace;
        assert_eq!(tree.roots(), &[1, 4], "both runs' roots coexist");
        assert_eq!(
            tree.len(),
            6,
            "the live run extended the tree, nothing clobbered"
        );
        assert_eq!(tree.newest(), Some(6), "the frontier tracks the live edge");
    }

    #[test]
    fn backfill_log_then_live_no_double_lines() {
        // Backfilled run.log lines fold into the ring first, then live lines
        // append after — no duplicate, no doubling. The ring reads backfilled ++ live in
        // order (a flat transcript has no ids, so a post-restart run's live lines are simply
        // different lines appended after the tail).
        let mut m = model();
        tpush(&mut m, "svc", None, "[svc] backfilled-1");
        tpush(&mut m, "svc", None, "[svc] backfilled-2");
        tpush(&mut m, "svc", None, "[svc] live-1");

        let lines: Vec<&str> = card(&m, "svc")
            .log
            .iter()
            .map(|e| e.text.as_str())
            .collect();
        assert_eq!(
            lines,
            vec!["[svc] backfilled-1", "[svc] backfilled-2", "[svc] live-1"],
            "backfilled lines, then live, in order with no duplicate"
        );
    }

    #[test]
    fn o_opens_the_run_view_log_focused_and_esc_exits() {
        // `TreeOpen` enters `Run{svc, focus: Log}` — the full-screen log,
        // the tree ready behind it — with the tree cursor on the first root and the log
        // fresh-following; `TreeExit` returns whole to the list.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        m.apply_intent(UiIntent::TreeOpen);
        assert!(m.is_run_view(), "the run view is open");
        assert!(m.is_log_view(), "the log pane is the one shown");
        assert!(!m.is_tree_view(), "the tree pane is not shown");
        assert_eq!(m.run_focus(), Some(Pane::Log));
        assert!(
            matches!(m.ui.view(), ViewMode::Run { service, focus } if service == "svc" && *focus == Pane::Log)
        );
        // Both pane builders resolve the same run service regardless of focus.
        assert_eq!(m.ui.view().tree_service(), Some("svc"));
        assert_eq!(m.ui.view().log_service(), Some("svc"));
        assert_eq!(
            m.ui.tree_cursor,
            Some(1),
            "the cursor lands on the first root behind the log"
        );
        assert!(
            m.ui.log_scroll().is_following(),
            "the log pane opens fresh-following the tail"
        );
        m.apply_intent(UiIntent::TreeExit);
        assert!(!m.is_run_view());
        assert!(matches!(m.ui.view(), ViewMode::List));
    }

    #[test]
    fn tab_swaps_the_shown_pane_in_the_run_view() {
        // `RunFocusToggle` swaps the shown pane log → tree → log; both
        // `tree_service` and `log_service` keep resolving the run service, so the hidden pane's
        // builder still runs behind the shown one. A no-op outside the run view.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "greet");
        m.apply_intent(UiIntent::RunFocusToggle);
        assert!(!m.is_run_view(), "RunFocusToggle is a no-op in the list");
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(m.run_focus(), Some(Pane::Log), "o lands on the log");
        m.apply_intent(UiIntent::RunFocusToggle);
        assert_eq!(m.run_focus(), Some(Pane::Tree), "Tab shows the tree pane");
        assert!(m.is_tree_view() && !m.is_log_view());
        assert_eq!(
            m.ui.view().tree_service(),
            Some("svc"),
            "tree still resolves"
        );
        assert_eq!(m.ui.view().log_service(), Some("svc"), "log still resolves");
        m.apply_intent(UiIntent::RunFocusToggle);
        assert_eq!(m.run_focus(), Some(Pane::Log), "Tab flips back to the log");
    }

    #[test]
    fn tree_open_is_a_noop_without_a_selected_service() {
        // No service to open a run view for → no view change.
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), vec![]);
        m.apply_intent(UiIntent::TreeOpen);
        assert!(!m.is_run_view());
    }

    // ---- ADR-0071 slice C: cross-pane node→log scoping --------------------------

    /// Build a two-leaf run view (root `1` over leaves `2` and `3`) whose log ring carries
    /// distinct, adversarial lines per leaf — the fixture the scope tests drive. Node `2` gets
    /// long/wide/unicode lines, node `3` its own; a container line for `1` and a `None`-node
    /// line prove the exact-node filter (not a subtree union). Returns the model with the run
    /// view open and **Tab**bed to the tree (the cursor on the root, so the tree keys apply),
    /// and a wide viewport/width stamped.
    fn scope_fixture() -> DashboardModel {
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "deploy web",
        );
        topen(
            &mut m,
            "svc",
            2,
            Some(1),
            "cargo build --workspace --locked",
        );
        topen(&mut m, "svc", 3, Some(1), "cargo test");
        // Node 2's own output: long + wide/unicode, the inputs a naive filter/render breaks on.
        tpush(
            &mut m,
            "svc",
            Some(2),
            "[svc] compiling afkd-tui — 宽字符 output that runs wide",
        );
        tpush(
            &mut m,
            "svc",
            Some(2),
            "[svc] warning: unused import in a very long module path",
        );
        tpush(
            &mut m,
            "svc",
            Some(2),
            "[svc] Finished dev profile in 2.98s",
        );
        // Node 3's own output — distinct needles.
        tpush(
            &mut m,
            "svc",
            Some(3),
            "[svc] running 42 tests across the workspace",
        );
        tpush(&mut m, "svc", Some(3), "[svc] test result: ok. 42 passed");
        // A line owned by no node, and one on the container root — neither is a leaf's output.
        tpush(&mut m, "svc", None, "[svc] --- service-level narration ---");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        m.set_log_viewport(20);
        m.set_log_content_width(120);
        m
    }

    /// The joined rendered log-pane lines for `m` at its stamped viewport/width — the exact
    /// text the shell paints, so the scope assertions read what an operator would see.
    fn log_lines(m: &DashboardModel) -> String {
        crate::logview::log_view(m, m.started, 20, 120)
            .expect("a log view in the run view")
            .lines
            .join("\n")
    }

    #[test]
    fn scoped_log_follows_the_tree_cursor_across_nodes() {
        // `s` from the tree scopes the log to the cursor node **and**
        // shows it in one keystroke; moving the cursor with the tree shown re-scopes the log
        // *behind* it — cursor on node 2 shows node 2's lines and not node 3's, and moving to
        // node 3 flips them. (This asserts the log pane's content; the shell render test proves
        // which pane is on screen.)
        let mut m = scope_fixture();
        // Unscoped: the whole service log — every node's lines plus the un-noded narration.
        assert!(m.log_scope_node().is_none(), "opens unscoped (show-all)");
        let all = log_lines(&m);
        assert!(all.contains("compiling afkd-tui") && all.contains("running 42 tests"));
        assert!(
            all.contains("service-level narration"),
            "and the un-noded line"
        );

        // `s` from the tree. The cursor is on the root (node 1, a container with no own output)
        // → an honest empty scoped view (`0–0/0`), not a subtree union of its children's lines.
        m.apply_intent(UiIntent::RunScopeToggle);
        assert_eq!(m.log_scope_node(), Some(1), "scoped live off the cursor");
        assert_eq!(
            m.run_focus(),
            Some(Pane::Log),
            "s from the tree lands on the log in one keystroke"
        );
        let root = crate::logview::log_view(&m, m.started, 20, 120).unwrap();
        assert!(root.lines.is_empty(), "a container node scopes to no lines");
        assert!(
            root.title.contains("0–0/0"),
            "empty scoped range: {}",
            root.title
        );

        // Tab back to the tree and move the cursor onto node 2 → the log re-scopes behind it,
        // to node 2's own lines only, with no further `s`.
        m.apply_intent(UiIntent::RunFocusToggle);
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.log_scope_node(), Some(2));
        let n2 = log_lines(&m);
        assert!(n2.contains("compiling afkd-tui") && n2.contains("宽字符"));
        assert!(n2.contains("Finished dev profile"));
        assert!(
            !n2.contains("running 42 tests"),
            "node 3's lines are excluded: {n2}"
        );
        assert!(
            !n2.contains("service-level narration"),
            "the un-noded line is excluded"
        );

        // Move onto node 3 (still on the tree) → the log flips to node 3's lines.
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.log_scope_node(), Some(3));
        let n3 = log_lines(&m);
        assert!(n3.contains("running 42 tests") && n3.contains("42 passed"));
        assert!(
            !n3.contains("compiling afkd-tui"),
            "node 2's lines are excluded: {n3}"
        );
    }

    #[test]
    fn scope_label_names_the_cursor_node_and_clears_when_unscoped() {
        // The log pane's scope affordance (its title label) names the scoped node via
        // the shared `node_line`, and is `None` (whole service) when unscoped.
        let mut m = scope_fixture();
        assert_eq!(m.log_scope_label(), None, "unscoped → no scope label");
        m.apply_intent(UiIntent::TreeCursorDown); // onto node 2, with the tree shown
        m.apply_intent(UiIntent::RunScopeToggle); // scope it and show the log
        assert_eq!(
            m.log_scope_label().as_deref(),
            Some("cargo build --workspace --locked"),
            "the scope label is the cursor node's node_line",
        );
        // A second `s` — now on the log — un-scopes **in place**: the label clears, the cursor
        // stays on node 2, and the log is still the shown pane.
        m.apply_intent(UiIntent::RunScopeToggle);
        assert_eq!(
            m.run_focus(),
            Some(Pane::Log),
            "s on the log stays on the log"
        );
        assert_eq!(m.ui.tree_cursor, Some(2), "the cursor did not move");
        assert_eq!(m.log_scope_node(), None);
        assert_eq!(m.log_scope_label(), None, "un-scope drops the label");
    }

    #[test]
    fn s_scopes_from_the_tree_onto_the_log_then_toggles_off_in_place() {
        // ADR-0076: `s` from the tree sets the scope **and** swaps to the log; `s` again —
        // now on the log — toggles it off in place, back to the full service log. Each arm
        // re-follows (resets `log_scroll` to Following) so the new scope tails its latest output.
        let mut m = scope_fixture();
        m.apply_intent(UiIntent::TreeCursorDown); // cursor onto node 2 (still unscoped)

        m.apply_intent(UiIntent::RunScopeToggle); // scope on, and show the log
        assert_eq!(m.log_scope_node(), Some(2));
        assert_eq!(
            m.run_focus(),
            Some(Pane::Log),
            "s from the tree shows the node's output"
        );
        assert!(m.ui.log_scroll().is_following(), "scoping re-follows");
        let scoped = log_lines(&m);
        assert!(
            !scoped.contains("running 42 tests"),
            "scoped to node 2 only"
        );

        m.apply_intent(UiIntent::RunScopeToggle); // scope off, in place
        assert_eq!(m.log_scope_node(), None);
        assert_eq!(
            m.run_focus(),
            Some(Pane::Log),
            "the in-place toggle does not swap the pane"
        );
        assert!(
            m.ui.log_scroll().is_following(),
            "un-scoping re-follows too"
        );
        let all = log_lines(&m);
        assert!(
            all.contains("compiling afkd-tui")
                && all.contains("running 42 tests")
                && all.contains("service-level narration"),
            "the whole service log is back: {all}"
        );
    }

    #[test]
    fn scope_is_inert_outside_the_run_view_and_resets_on_reentry() {
        // `s` is a no-op in the list (`run_focus()` is `None` there), and every (re)enter
        // of the run view opens on the log, unscoped (show-all), with the cursor back on the
        // first root.
        let mut m = scope_fixture();
        m.apply_intent(UiIntent::TreeExit); // back to the list
        m.apply_intent(UiIntent::RunScopeToggle);
        assert!(m.log_scope_node().is_none(), "scope is inert in the list");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::RunScopeToggle); // scope node 2
        assert_eq!(m.log_scope_node(), Some(2));
        // Re-enter: the run view opens on the log, unscoped, cursor back on the first root.
        m.apply_intent(UiIntent::TreeExit);
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(m.run_focus(), Some(Pane::Log), "re-entry opens on the log");
        assert!(m.log_scope_node().is_none(), "re-entry resets to show-all");
        assert_eq!(m.ui.tree_cursor, Some(1), "the cursor is back on the root");
    }

    #[test]
    fn scoped_frozen_view_holds_across_a_non_scoped_eviction() {
        // Eviction soundness: a frozen scoped view on a busy multi-node service keeps the same
        // rows under the anchor as the ring drops its oldest line — whether the evicted front
        // belongs to the scoped node or another. `apply_log`'s eviction count is measured in the
        // *scoped* physical-row space, so a non-scoped eviction shifts the anchor by 0 and a
        // scoped eviction by exactly that entry's rows; both keep the same content visible.
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "root",
        );
        topen(&mut m, "svc", 2, Some(1), "leaf-two");
        topen(&mut m, "svc", 3, Some(1), "leaf-three");
        // A small ring so eviction is cheap: front is a node-3 line, then four node-2 lines.
        m.cards[0].log = LogRing::new(5);
        tpush(&mut m, "svc", Some(3), "[svc] n3 head");
        for i in 0..4 {
            tpush(&mut m, "svc", Some(2), &format!("[svc] n2 line {i}"));
        }
        // Open, Tab to the tree, cursor onto node 2, scope on, then freeze the view mid-buffer.
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        m.apply_intent(UiIntent::TreeCursorDown); // cursor node 2
        assert_eq!(m.ui.tree_cursor, Some(2));
        m.apply_intent(UiIntent::RunScopeToggle); // scopes, and shows the log
        m.set_log_viewport(2);
        m.set_log_content_width(80);
        m.apply_intent(UiIntent::LogScrollUp); // freeze off the bottom
        assert!(
            !m.ui.log_scroll().is_following(),
            "the scoped view is frozen"
        );
        // Render at the *same* viewport/width the scroll math was stamped with (2×80).
        let window =
            |m: &DashboardModel| crate::logview::log_view(m, m.started, 2, 80).unwrap().lines;
        let frozen = window(&m);
        assert_eq!(frozen.len(), 2, "the frozen window is one viewport");

        // Push a NON-scoped line (node 3): it evicts the node-3 front, invisible to the scoped
        // view, so the anchored content is untouched (the eviction count in scoped space is 0).
        tpush(&mut m, "svc", Some(3), "[svc] n3 tail");
        assert_eq!(
            window(&m),
            frozen,
            "a non-scoped eviction leaves the scoped window put"
        );

        // Push a SCOPED line (node 2): it evicts the node-2 front, shifting the scoped anchor by
        // exactly that entry's one row — the same content stays under the operator's eyes.
        tpush(&mut m, "svc", Some(2), "[svc] n2 line 4");
        assert_eq!(
            window(&m),
            frozen,
            "a scoped eviction shifts the anchor in lockstep"
        );
    }

    #[test]
    fn front_evicted_rows_counts_the_scoped_physical_rows() {
        // The eviction accounting `apply_log` reads, unit-tested over adversarial fronts. The
        // ring is at capacity; `front_evicted_rows` returns the physical rows the push drops
        // from the (optionally scoped) view.
        let day = |d: u8| StampTime {
            year: 2026,
            month: 7,
            day: d,
            hour: 9,
            minute: 30,
            second: 0,
            millis: 0,
        };
        let entry = |node: Option<u64>, d: u8, text: &str| LogEntry {
            stamp: day(d),
            text: text.into(),
            node,
        };
        // A same-day ring: a node-3 front, then three node-2 lines (one very long).
        let mut ring = LogRing::new(4);
        ring.push(entry(Some(3), 14, "n3 head"));
        ring.push(entry(Some(2), 14, "n2 short"));
        ring.push(entry(Some(2), 14, &"w".repeat(200))); // wraps into several physical rows
        ring.push(entry(Some(2), 14, "n2 tail"));
        let incoming = entry(Some(2), 14, "n2 next");

        // Unscoped: the front (n3 head) is one same-day unwrapped row → 1 (the pre-scope value).
        assert_eq!(front_evicted_rows(&ring, &incoming, 20, None), 1);
        // Scoped to node 2: the front (n3 head) is NOT node 2's line → it drops no scoped rows.
        assert_eq!(front_evicted_rows(&ring, &incoming, 20, Some(2)), 0);

        // Now a ring whose front IS the scoped node's line, wide enough to wrap.
        let mut ring2 = LogRing::new(3);
        ring2.push(entry(Some(2), 14, &"w".repeat(200)));
        ring2.push(entry(Some(2), 14, "n2 mid"));
        ring2.push(entry(Some(3), 14, "n3 line"));
        let wrap = wrap_rows_of(ring2.iter().next().unwrap(), 20);
        assert!(wrap > 1, "the long front line wraps into several rows");
        // Scoped to node 2, same-day next scoped survivor → the front's wrapped rows only.
        assert_eq!(
            front_evicted_rows(&ring2, &entry(Some(2), 14, "x"), 20, Some(2)),
            wrap
        );

        // A cross-day scoped front: the next in-scope survivor is a new civil day, so the
        // between-marker collapses into the head → wrapped rows + 1.
        let mut ring3 = LogRing::new(3);
        ring3.push(entry(Some(2), 14, "n2 day14"));
        ring3.push(entry(Some(3), 14, "n3 filler"));
        ring3.push(entry(Some(2), 15, "n2 day15"));
        assert_eq!(
            front_evicted_rows(&ring3, &entry(Some(2), 15, "x"), 80, Some(2)),
            1 + 1,
            "the front's one row plus the collapsed day-marker",
        );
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        topen(&mut m, "svc", 1, None, "run-one");
        topen(&mut m, "svc", 2, None, "run-two");
        m.apply_intent(UiIntent::TreeOpen); // cursor on root 1
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        m.apply_intent(UiIntent::TreeCollapseAll);
        assert_eq!(m.ui.tree_overrides.get(&1), Some(&true));
        assert_eq!(m.ui.tree_overrides.get(&2), Some(&true));
        assert_eq!(m.tree_rows().len(), 1, "collapse-all shows only the root");
        m.apply_intent(UiIntent::TreeExpandAll);
        // `L` records explicit expanded overrides (not a clear), so every row is back.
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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

    /// The frontier id `tree_frontier` resolves for `m`'s current tree rows (test-only).
    fn frontier_id(m: &DashboardModel) -> u64 {
        m.tree_frontier(&m.tree_rows()).unwrap().1
    }

    #[test]
    fn follow_rides_the_newest_tool_not_the_expanded_agent() {
        // An expanded agent's newly-opened tool-call becomes the frontier and the view
        // scrolls to it — follow does not stick on the still-running agent.
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(
            &mut m,
            "svc",
            2,
            Some(1),
            afkd_engine::trace::NodeKind::Agent,
            "agent",
        );
        topen(&mut m, "svc", 3, Some(2), "tool-3");
        tclose(&mut m, "svc", 3, afkd_engine::trace::NodeStatus::Ok);
        topen(&mut m, "svc", 4, Some(2), "tool-4");
        m.apply_intent(UiIntent::TreeOpen);
        m.ui.tree_overrides.insert(2, false); // expand the (default-collapsed) agent
        m.set_tree_viewport(4);
        assert_eq!(
            frontier_id(&m),
            4,
            "the frontier rides the newest tool, not the agent"
        );
        assert_ne!(frontier_id(&m), 2, "follow does not stick on the agent");
        let row = node_row(&m, 4);
        let (top, vp) = (m.tree_scroll_top(), 4);
        assert!(
            row >= top && row < top + vp,
            "the newest tool (row {row}) is inside the window [{top}, {})",
            top + vp
        );
    }

    #[test]
    fn follow_stays_on_a_closed_tool_with_no_snap_back() {
        // When the newest tool closes and no newer node has opened, the frontier stays
        // on that tool — it does not snap back up to the still-running agent.
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(
            &mut m,
            "svc",
            2,
            Some(1),
            afkd_engine::trace::NodeKind::Agent,
            "agent",
        );
        topen(&mut m, "svc", 3, Some(2), "tool-3");
        tclose(&mut m, "svc", 3, afkd_engine::trace::NodeStatus::Ok);
        m.apply_intent(UiIntent::TreeOpen);
        m.ui.tree_overrides.insert(2, false); // expand the agent
        m.set_tree_viewport(4);
        assert_eq!(
            frontier_id(&m),
            3,
            "the frontier holds on the closed tool (the greatest id)"
        );
        assert_ne!(
            frontier_id(&m),
            2,
            "no snap-back to the still-running agent"
        );
    }

    #[test]
    fn follow_advances_when_a_node_ends_and_the_next_opens() {
        // When the agent ends and the workflow opens the next node, follow advances to
        // it (its id is greater).
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(
            &mut m,
            "svc",
            2,
            Some(1),
            afkd_engine::trace::NodeKind::Agent,
            "agent",
        );
        topen(&mut m, "svc", 3, Some(2), "tool-3");
        tclose(&mut m, "svc", 3, afkd_engine::trace::NodeStatus::Ok);
        tclose(&mut m, "svc", 2, afkd_engine::trace::NodeStatus::Ok); // the agent ends
        topen(&mut m, "svc", 4, Some(1), "next-node");
        m.apply_intent(UiIntent::TreeOpen);
        m.ui.tree_overrides.insert(2, false); // expand the agent
        m.set_tree_viewport(4);
        assert_eq!(
            frontier_id(&m),
            4,
            "the frontier advances to the next node the workflow opens"
        );
    }

    #[test]
    fn follow_anchors_on_the_collapsed_ancestor_not_a_sibling() {
        // The newest node hidden under a collapsed agent anchors on that agent (the
        // nearest visible ancestor), never on an expanded sibling's visible tool.
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        // Agent A, collapsed, with hidden tools.
        topen_kind(
            &mut m,
            "svc",
            2,
            Some(1),
            afkd_engine::trace::NodeKind::Agent,
            "agent-A",
        );
        topen(&mut m, "svc", 3, Some(2), "a-tool-3");
        topen(&mut m, "svc", 4, Some(2), "a-tool-4");
        // Agent B, expanded, with a visible tool.
        topen_kind(
            &mut m,
            "svc",
            5,
            Some(1),
            afkd_engine::trace::NodeKind::Agent,
            "agent-B",
        );
        topen(&mut m, "svc", 6, Some(5), "b-tool-6");
        // The newest node opens under the collapsed A — the greatest id, but hidden.
        topen(&mut m, "svc", 7, Some(2), "a-tool-7");
        m.apply_intent(UiIntent::TreeOpen);
        m.ui.tree_overrides.insert(2, true); // collapse agent A
        m.ui.tree_overrides.insert(5, false); // expand agent B
        m.set_tree_viewport(6);
        assert_eq!(
            frontier_id(&m),
            2,
            "the frontier anchors on the collapsed ancestor of the newest node"
        );
        assert_ne!(
            frontier_id(&m),
            6,
            "never an unrelated sibling's visible tool"
        );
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
    fn tree_nav_drives_the_tree_cursor_and_the_log_nav_is_inert_under_tree_focus() {
        // AC (ADR-0071): with the tree pane shown, `TreeCursorDown` moves the tree cursor,
        // and `LogScrollUp` is a no-op — its pane guard reads the (now pane-focus) `is_log()`,
        // so a log key can't scroll the hidden log pane.
        let mut m = model();
        m.set_log_content_width(80);
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        for i in 0..40 {
            tpush(&mut m, "svc", Some(1), &format!("line {i}"));
        }
        m.set_log_viewport(5);
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        assert_eq!(m.ui.tree_cursor, Some(1));
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(
            m.ui.tree_cursor,
            Some(2),
            "the tree cursor moved under tree focus"
        );
        m.apply_intent(UiIntent::LogScrollUp);
        assert!(
            m.ui.log_scroll().is_following(),
            "a log key is inert while the tree pane is focused"
        );
    }

    #[test]
    fn log_nav_scrolls_the_log_and_the_tree_nav_is_inert_under_log_focus() {
        // AC (ADR-0071/ADR-0076): the run view opens on the log pane, so `LogScrollUp` scrolls
        // the log (disengaging follow) and `TreeCursorDown` is a no-op — the tree cursor holds.
        let mut m = model();
        m.set_log_content_width(80);
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        for i in 0..40 {
            tpush(&mut m, "svc", Some(1), &format!("line {i}"));
        }
        m.set_log_viewport(5);
        m.apply_intent(UiIntent::TreeOpen); // lands on the log pane
        let cursor = m.ui.tree_cursor;
        m.apply_intent(UiIntent::LogScrollUp);
        assert!(
            !m.ui.log_scroll().is_following(),
            "the log scrolled under log focus"
        );
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(
            m.ui.tree_cursor, cursor,
            "a tree key is inert while the log pane is focused"
        );
    }

    #[test]
    fn both_panes_keep_independent_scroll_across_focus_toggles() {
        // AC (ADR-0071): freeze the log while the tree follows its frontier; toggling focus
        // twice preserves both scroll states independently (each pane owns its own state).
        let mut m = model();
        m.set_log_content_width(80);
        topen(&mut m, "svc", 1, None, "greet");
        for i in 0..40 {
            tpush(&mut m, "svc", Some(1), &format!("line {i}"));
        }
        m.set_log_viewport(5);
        // The run view opens on the log (ADR-0076): freeze it, then `Tab` to the tree (which
        // is still following its frontier behind it).
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::LogScrollUp);
        let frozen = m.ui.log_scroll().clone();
        assert!(matches!(frozen, LogScroll::Frozen { .. }), "the log froze");
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        assert!(
            m.ui.tree_scroll().is_following(),
            "the tree keeps following its frontier"
        );
        assert_eq!(&frozen, m.ui.log_scroll(), "the frozen log scroll survives");
        m.apply_intent(UiIntent::RunFocusToggle); // Tab back to the log pane
        assert_eq!(&frozen, m.ui.log_scroll(), "still frozen where it was left");
    }

    #[test]
    fn entering_the_tree_view_clears_a_prior_collapse_set() {
        // The collapse set is node-id-keyed and per-service; re-entering the tree clears it
        // so one service's ids never bleed onto another's tree.
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
        m.apply_intent(UiIntent::TreeToggleCollapse);
        assert!(m.ui.tree_overrides.contains_key(&1));
        m.apply_intent(UiIntent::TreeExit);
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        topen_kind(&mut m, "svc", 4, Some(2), NodeKind::Tool, "Edit");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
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
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        // `L` reveals a default-collapsed agent's tools (overrides the default), and `H`
        // folds every parent to the root row.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle); // Tab to the tree pane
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
        // Two agent runs on `a` (a multi-agent run folds one event each), one on `b`.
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
    fn agent_finished_adds_to_a_daemon_seeded_baseline_without_reset() {
        // A card seeded from the daemon snapshot with a non-zero
        // baseline (what `seed_from_snapshot` stamps on attach) folds a *post-attach*
        // `AgentFinished` on top of that baseline — it neither resets to the delta nor
        // double-counts. The daemon broadcasts a finish only after the client registered
        // (host `emit`'s lock), so a live fold is always additive.
        let mut seeded = CardModel::seed("svc", "interval 30s", false);
        seeded.tokens_total = 500;
        seeded.cost_total = 0.25;
        seeded.turns_total = 4;
        let mut m = DashboardModel::seed("afkd.conf", Instant::now(), vec![seeded]);
        m.apply(
            ServiceEvent::AgentFinished {
                service: "svc".into(),
                turns: Some(1),
                tokens: Some(100),
                cost: Some(0.05),
            },
            m.started,
        );
        assert_eq!(card(&m, "svc").tokens_total, 600, "seed 500 + live 100");
        assert_eq!(card(&m, "svc").turns_total, 5, "seed 4 + live 1");
        assert!((card(&m, "svc").cost_total - 0.30).abs() < 1e-9);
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
    fn run_started_sets_busy_and_in_flight() {
        let mut m = model();
        let t = Instant::now();
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t,
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Busy);
        assert_eq!(c.in_flight_since, Some(t));
    }

    #[test]
    fn a_transition_off_idle_clears_the_next_run_deadline() {
        // ADR-0070: the seeded next-run deadline is authoritative only for the parked-Idle
        // snapshot it rode in on, so any real badge change (here a run, Idle→Busy) clears
        // it — a run-then-re-armed card then reads a blank `Next` (unknown until reattach),
        // never a stuck `0s`. A no-op re-apply must NOT clear it.
        let mut m = model();
        let t = Instant::now();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            t,
        );
        let deadline = t + Duration::from_secs(600);
        m.card_mut("svc").unwrap().next_run_at = Some(deadline);
        // A no-op transition (re-arm onto Idle) leaves the deadline intact.
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            t,
        );
        assert_eq!(card(&m, "svc").next_run_at, Some(deadline));
        // A real transition off Idle (a run begins) clears it.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t,
        );
        assert_eq!(card(&m, "svc").badge, Badge::Busy);
        assert_eq!(card(&m, "svc").next_run_at, None);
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
    fn run_ok_increments_counts_and_returns_to_idle() {
        let mut m = model();
        let start = Instant::now();
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            start,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "svc".into(),
                elapsed: Duration::ZERO,
            },
            start + Duration::from_millis(50),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Idle);
        assert_eq!((c.runs, c.fail), (1, 0));
        // Completing a run clears the in-flight marker.
        assert_eq!(c.in_flight_since, None);
    }

    #[test]
    fn run_failed_counts_the_failure_and_returns_to_idle() {
        // A transient run fault does NOT change service state (ADR-0030): the service
        // stays armed and returns to `idle`; only the fail count + breadcrumb record it.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "svc".into(),
                reason: "boom".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Idle);
        assert_eq!((c.runs, c.fail), (1, 1));
        assert_eq!(c.breadcrumb, "boom");
    }

    #[test]
    fn service_error_counts_an_error_without_changing_state_or_counting_a_fail() {
        // A swallowed trigger diagnostic (not a run, not a crash): it bumps `errors` and
        // the breadcrumb but leaves the service **state** untouched — `runs`/`fail` stay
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
        assert_eq!((c.runs, c.fail), (0, 0));
        assert_eq!(c.breadcrumb, "afkd: board unreachable");
    }

    #[test]
    fn service_error_does_not_clobber_an_in_flight_run() {
        // A diagnostic raised mid-run (e.g. an attempt-comment post failure) bumps
        // `errors` and the breadcrumb but leaves the busy badge intact.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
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
                poisoned: false,
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Crashed);
        assert!(c.badge.can_start());
        assert_eq!(c.errors, 1);
        assert_eq!((c.runs, c.fail), (0, 0));
        assert_eq!(c.last_error.as_deref(), Some("init failed: boom"));
        // An init-fault crash is NOT poisoned — it stays re-armable.
        assert!(!c.poisoned, "a plain init-fault crash is not poisoned");
    }

    #[test]
    fn the_park_s_re_announced_crash_un_strands_a_starting_card_and_counts_once() {
        // The engine announces one init crash twice: at the fault, and again when it has
        // joined the crashed thread and parked the service (the settle). Between the two an
        // operator can press `[s]` — `can_start()` admits `Crashed` — and the dashboard
        // stamps its optimistic `Starting`; that `Start` meets a still-`Running` entry and
        // is silently refused, so without the re-announcement the card sits in `Starting`
        // forever, where `[s]`/`[x]`/`[r]` are all gated off. The second announcement folds
        // it back to the startable `Crashed` — and must NOT bill the Errors column twice for
        // the one alarm.
        let reason = "init step 2 (docker start lunchbox-mongodb) failed: exit status 1";
        let mut m = model();
        let crash = || ServiceEvent::Crashed {
            service: "svc".into(),
            reason: reason.into(),
            poisoned: false,
        };
        m.apply(crash(), Instant::now());
        assert_eq!(card(&m, "svc").errors, 1);

        // The operator's `[s]`, applied optimistically front-end side.
        m.card_mut("svc")
            .unwrap()
            .enter(Badge::Starting, Instant::now());

        m.apply(crash(), Instant::now());
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Crashed, "the settle un-strands `Starting`");
        assert!(c.badge.can_start());
        assert_eq!(c.errors, 1, "one crash bills the Errors column once");
        assert_eq!(c.last_error.as_deref(), Some(reason));
    }

    #[test]
    fn a_crash_that_repeats_after_a_re_arm_is_counted_again() {
        // The dedupe is scoped to the *current* alarm, not to the reason: a service whose
        // `init` faults identically on the re-arm crashed twice and owes two errors. The
        // re-arm edge that re-opens the count is `Paused(false)` — a second faulting `init`
        // never reaches `Armed`, so keying only on that would lose the count.
        let reason = "init step 2 (docker start lunchbox-mongodb) failed: exit status 1";
        let mut m = model();
        let crash = || ServiceEvent::Crashed {
            service: "svc".into(),
            reason: reason.into(),
            poisoned: false,
        };
        m.apply(crash(), Instant::now());
        m.apply(crash(), Instant::now()); // the park's re-announcement
        assert_eq!(card(&m, "svc").errors, 1);

        // `[s]` → the engine re-arms (`service_paused(false)`) → the same `init` faults again.
        m.apply(
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: false,
            },
            Instant::now(),
        );
        m.apply(crash(), Instant::now());
        m.apply(crash(), Instant::now()); // and its park
        assert_eq!(
            card(&m, "svc").errors,
            2,
            "a second crash with an identical reason is a second alarm"
        );
    }

    #[test]
    fn a_poisoned_crash_is_terminal_and_marks_the_card_non_re_armable() {
        // A force-abandon (Decision 1/2) folds to the same terminal `Crashed` badge as a
        // plain crash, but sets `poisoned` — the flag the footer and dispatch read to gate
        // `[s]` off. The badge itself still reports `can_start` (badge-only); the poison is
        // the extra gate.
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Crashed);
        assert!(
            c.poisoned,
            "a poisoned abandon marks the card non-re-armable"
        );
        assert_eq!(
            c.last_error.as_deref(),
            Some("force-stopped; thread abandoned")
        );
    }

    #[test]
    fn only_the_reclaim_clears_the_poison_bit_never_a_later_plain_crash() {
        // Set-only *within the crash fold*: a plain `Crashed { poisoned: false }` says nothing
        // about the leaked thread, so it leaves the flag set. The one edge that does clear it
        // is `Paused { paused: true }` — the daemon's terminal-stop settle, which a poisoned
        // service reaches only once its abandoned thread has joined. Both halves over one
        // fixture, so the asymmetry cannot drift.
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "force-stopped; thread abandoned — it reclaims once the thread \
                         finishes (the fix is bounding the trigger I/O)"
                    .into(),
                poisoned: true,
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "again".into(),
                poisoned: false,
            },
            Instant::now(),
        );
        assert!(
            card(&m, "svc").poisoned,
            "poison is never cleared by a plain crash"
        );

        m.apply(
            ServiceEvent::Paused {
                service: "svc".into(),
                paused: true,
            },
            Instant::now(),
        );
        assert!(
            !card(&m, "svc").poisoned,
            "the reclaim lifts the poison: the abandoned thread finished",
        );
        assert_eq!(
            card(&m, "svc").badge,
            Badge::Stopped,
            "…and parks the card, which is re-armable",
        );
    }

    #[test]
    fn confirm_modal_captures_verb_and_targets_and_take_returns_them() {
        // The verb-carrying confirm surface (ADR-0026): `request_confirm` captures the verb and
        // target set (opening the modal), `is_confirming` reports it up, and `take_confirm`
        // hands the captured state back and closes the modal.
        let mut m = five();
        assert!(!m.is_confirming(), "no modal by default");
        m.request_confirm(
            ConfirmVerb::Force,
            vec!["deploy_stage".into(), "nightly_docs".into()],
        );
        assert!(m.is_confirming(), "request_confirm opens the modal");
        let pending = m.pending_confirm().expect("modal is up");
        assert_eq!(pending.verb, ConfirmVerb::Force);
        assert_eq!(
            pending.targets,
            ["deploy_stage".to_string(), "nightly_docs".to_string()]
        );
        let taken = m.take_confirm().expect("modal was up");
        assert_eq!(
            taken.targets,
            vec!["deploy_stage".to_string(), "nightly_docs".to_string()]
        );
        assert!(!m.is_confirming(), "take_confirm closes the modal");
    }

    #[test]
    fn run_verb_carries_its_skipped_count() {
        // The `Run` verb rides its own `skipped` count (force has none), so the modal can
        // render the bare `N skipped` line without a dead field on the force path.
        let mut m = five();
        m.request_confirm(
            ConfirmVerb::Run { skipped: 2 },
            vec!["groom_backlog".into(), "reindex".into()],
        );
        assert_eq!(
            m.pending_confirm().expect("modal is up").verb,
            ConfirmVerb::Run { skipped: 2 }
        );
    }

    #[test]
    fn request_confirm_with_no_targets_is_a_noop_and_cancel_closes_the_modal() {
        // The `is_confirming ⟺ Some` invariant: an empty request never opens the modal, and
        // `cancel_confirm` clears a raised one without acting.
        let mut m = five();
        m.request_confirm(ConfirmVerb::Force, Vec::new());
        assert!(!m.is_confirming(), "an empty request opens no modal");
        m.request_confirm(ConfirmVerb::Force, vec!["deploy_stage".into()]);
        assert!(m.is_confirming());
        m.cancel_confirm();
        assert!(!m.is_confirming(), "cancel_confirm clears the modal");
        assert!(m.pending_confirm().is_none());
    }

    #[test]
    fn begin_quitting_clears_a_raised_confirm_modal() {
        // The drain frame owns the screen: entering quitting drops the confirm modal (like the
        // help overlay), so a stale confirm never survives into the drain.
        let mut m = five();
        m.request_confirm(ConfirmVerb::Force, vec!["deploy_stage".into()]);
        assert!(m.is_confirming());
        m.begin_quitting(m.started);
        assert!(
            !m.is_confirming(),
            "begin_quitting clears the confirm modal"
        );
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
    fn an_in_flight_run_completing_does_not_unstick_a_stopping_card() {
        // If a `Stop` lands while a run is in flight, the run's own ok/fail completion
        // must NOT flip the draining card back to idle — it stays `stopping` until the
        // engine confirms `stopped`.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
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
            ServiceEvent::RunOk {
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
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Busy);
        // The engine drains it (a `q`): the transcription lands a real `Stopping`.
        m.begin_quitting(m.started);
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
    fn changed_overwrites_metadata_in_place_and_leaves_live_state_alone() {
        // A reconcile `Changed` overwrites only the config-derived metadata (trigger
        // label/detail, sandbox flag, group) of an existing card, moving it to its new
        // group — while its live badge and in-flight marker are untouched. This is
        // the client half of the reload-metadata fix (the daemon half is host.rs's merge).
        let mut m = model();
        let t = m.started;
        // Drive `svc` mid-run so it carries live state a metadata update must not disturb.
        m.apply(
            ServiceEvent::RunStarted {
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
                trigger_fields: Vec::new(),
                confined: true,
                group: "new".into(),
                icon: "🚀".into(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                is_poller: false,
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
    fn a_lane_frame_moves_every_card_on_that_lane_and_nothing_else() {
        // The lane fold is **lane-scoped**, not service-scoped: one frame re-stamps every
        // card whose `queue` matches, which is what makes the number the same whichever
        // member service the operator had selected when they pressed `+`.
        //
        // Over a realistic mixed board: three members of one wide-glyph, `::`-qualified lane
        // at different badges, one member of a *different* lane, and one lane-less card. Two
        // of the three arrive on their lane by different seams — a config `Changed` and a
        // live `Queued` husk fold — because the two are what a real board holds and the fold
        // must not care which one wrote the name.
        let lane = "ops::媒体-gpu";
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            ["render", "encode", "thumbs", "mailer", "solo"]
                .map(|n| CardModel::seed(n, "manual", false))
                .to_vec(),
        );
        let t = m.started;
        let on_lane =
            |m: &mut DashboardModel, service: &str, queue: &str, parallelism: Option<u32>| {
                m.apply(
                    ServiceEvent::Changed {
                        service: service.into(),
                        trigger_label: "manual".into(),
                        trigger_detail: String::new(),
                        trigger_fields: Vec::new(),
                        confined: false,
                        group: String::new(),
                        icon: String::new(),
                        description: String::new(),
                        queue: queue.into(),
                        queue_priority: "normal".into(),
                        queue_parallelism: parallelism,
                        is_poller: false,
                    },
                    t,
                );
            };
        on_lane(&mut m, "render", lane, Some(1));
        on_lane(&mut m, "encode", lane, Some(1));
        // `thumbs` learns the same lane from a live `Queued` event and never saw config
        // metadata, so its parallelism starts at the degraded `None`.
        m.apply(
            ServiceEvent::Queued {
                service: "thumbs".into(),
                queue: lane.into(),
            },
            t,
        );
        // A second lane, and a card on none at all — neither may move.
        on_lane(&mut m, "mailer", "ops::mail", Some(2));
        let badge_before: Vec<Badge> = m.cards.iter().map(|c| c.badge).collect();

        m.apply(
            ServiceEvent::QueueParallelism {
                queue: lane.into(),
                parallelism: 3,
            },
            t,
        );

        for name in ["render", "encode", "thumbs"] {
            assert_eq!(
                card(&m, name).queue_parallelism,
                Some(3),
                "`{name}` reads the lane's new parallelism"
            );
        }
        assert_eq!(
            card(&m, "mailer").queue_parallelism,
            Some(2),
            "a card on another lane is untouched"
        );
        assert_eq!(
            card(&m, "solo").queue_parallelism,
            None,
            "a lane-less card is untouched"
        );
        assert_eq!(
            m.cards.iter().map(|c| c.badge).collect::<Vec<_>>(),
            badge_before,
            "the lane fold is metadata only — no badge moves"
        );

        // A lane no card names folds to nothing — the absent-target tolerance every other
        // reducer arm has, and the shape a client on a board that dropped the lane sees.
        m.apply(
            ServiceEvent::QueueParallelism {
                queue: "ops::gone".into(),
                parallelism: 9,
            },
            t,
        );
        assert_eq!(card(&m, "render").queue_parallelism, Some(3));
        assert_eq!(m.cards.len(), 5, "no phantom card was created");

        // …and an empty lane name never matches the lane-less cards, which would otherwise be
        // the one string that folds onto every unqueued service at once.
        m.apply(
            ServiceEvent::QueueParallelism {
                queue: String::new(),
                parallelism: 7,
            },
            t,
        );
        assert_eq!(
            card(&m, "solo").queue_parallelism,
            None,
            "an empty lane name is not a wildcard over the unqueued"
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
                trigger_fields: Vec::new(),
                confined: true,
                group: "new".into(),
                icon: "🚀".into(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                is_poller: false,
            },
            m.started,
        );
        assert_eq!(m.cards.len(), 1, "no phantom card was created");
        assert!(m.cards.iter().all(|c| c.name != "ghost"));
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
            ServiceEvent::RunStarted {
                service: "prompt".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "prompt".into(),
                elapsed: Duration::from_millis(40),
            },
            t, // instant arrival
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "laggy".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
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
    fn badge_is_alive_gates_the_up_count() {
        // The single predicate `layout.rs` feeds to the header `up N/total` tally. The four
        // live/transitional states count as up; the terminal / not-running states do not.
        for badge in [Badge::Starting, Badge::Idle, Badge::Busy, Badge::Stopping] {
            assert!(badge.is_alive(), "{badge:?} is alive");
        }
        for badge in [Badge::Stopped, Badge::Crashed] {
            assert!(!badge.is_alive(), "{badge:?} is not alive");
        }
    }

    #[test]
    fn badge_labels_are_title_case() {
        // A status *state word* is a named status value (ADR-0032), so every `Badge::label`
        // leads with a capital — guarded by the one shared casing source `assert_title_case_labels`
        // that also guards `Column::label` and the info-view field labels, so a new label set has
        // an obvious guard to copy (see `docs/tui-style.md`).
        let labels: Vec<&str> = [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ]
        .into_iter()
        .map(Badge::label)
        .collect();
        crate::legend::assert_title_case_labels(&labels);
    }

    #[test]
    fn badge_can_run_only_when_idle() {
        // The shared predicate the `[t] trigger` footer hint and `run_selected` both
        // read: a run is live only on an armed, waiting (`Idle`) manual service. Every
        // other state — transitional, busy, or terminal — cannot run.
        assert!(Badge::Idle.can_run(), "an armed idle service can run");
        for badge in [
            Badge::Starting,
            Badge::Queued,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            assert!(!badge.can_run(), "{badge:?} cannot run");
        }
    }

    #[test]
    fn a_queued_badge_offers_stop_alone() {
        // The key gating a `Queued` card carries. `x` is offered: the card is a live
        // service with nothing in flight, and the stop is exactly what the lane's
        // stop-aware acquire abandons the wait on. `s` is not — the service is not
        // terminal — and neither is `t`, even though the state `Queued` displaced is the
        // runnable `Idle`: its run is already pending, waiting only on the lane, so a
        // second one would be a lie.
        assert!(Badge::Queued.can_stop(), "a queued service is stoppable");
        assert!(
            !Badge::Queued.can_start(),
            "a queued service is not stopped"
        );
        assert!(!Badge::Queued.can_run(), "its run is already pending");
        // And it counts as up: the operator's `up N/total` must not read a lane-blocked
        // service as down.
        assert!(Badge::Queued.is_alive(), "a queued service is up");
    }

    #[test]
    fn a_checking_badge_offers_stop_alone() {
        // The key gating a `Checking` card carries, identical to `Queued`'s: `x` is
        // offered (the service is live, nothing is in flight, and the stop cuts the check
        // the same way it cuts a lane wait), `s` is not (it is not terminal), and neither
        // is `t` — its beat is already awake and asking the board, so a second run would
        // be a lie.
        assert!(
            Badge::Checking.can_stop(),
            "a checking service is stoppable"
        );
        assert!(
            !Badge::Checking.can_start(),
            "a checking service is not stopped"
        );
        assert!(!Badge::Checking.can_run(), "its beat is already looking");
        // And it counts as up: the operator's `up N/total` must not read a service that is
        // mid-poll as down.
        assert!(Badge::Checking.is_alive(), "a checking service is up");
    }

    #[test]
    fn a_starting_badge_offers_stop_and_restart_but_not_start_or_run() {
        // The key gating a `Starting` card carries. `x` is offered: `rearm` spawns the
        // service thread with a live `StopToken` *before* it runs `init`, so a stop lands on
        // the supervisor's `Stop`/`Running` arm and drains the `init` — the wedged-`init`
        // case is exactly the one an operator needs it for. `r` is offered for the same
        // reason (its live arm is gated on `can_stop`). `s` is not — the service is not
        // terminal, it is already coming up — and neither is `t`: nothing is armed to run
        // until `init` returns.
        assert!(
            Badge::Starting.can_stop(),
            "a starting service is stoppable"
        );
        assert!(
            !Badge::Starting.can_start(),
            "a starting service is already coming up"
        );
        assert!(!Badge::Starting.can_run(), "nothing is armed to run yet");
        // And it counts as up: a service running its `init` is a live thread, so the
        // operator's `up N/total` must not read it as down.
        assert!(Badge::Starting.is_alive(), "a starting service is up");
    }

    #[test]
    fn a_lane_wait_hands_straight_over_to_the_check_that_closes_it() {
        // The pre-run window's two states in sequence, over one card: the wait, then the
        // check whose *open* is that wait's close, then the close of the check itself. The
        // row must never blink back through `Idle` between the two — `Queued` hands
        // directly to `Checking`, each dwell anchored where its own state began — and
        // neither may start a run clock: `in_flight_since` stays `None` throughout, so the
        // icon strip keeps the small 🔹 and the header's `(n busy)` counts nothing.
        let mut m = model();
        let t0 = m.started;
        m.apply(
            ServiceEvent::Queued {
                service: "svc".into(),
                queue: "ops::heavy".into(),
            },
            t0,
        );
        assert_eq!(card(&m, "svc").badge, Badge::Queued);

        let won = t0 + Duration::from_secs(11 * 60 + 4);
        m.apply(
            ServiceEvent::Checking {
                service: "svc".into(),
            },
            won,
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Checking, "the wait never handed over");
        assert_eq!(
            c.state_entered_at,
            Some(won),
            "the check's dwell anchors at the acquire, not at the wait"
        );
        assert_eq!(
            c.in_flight_since, None,
            "no run began: the row must not go 🔷"
        );
        assert!(!c.is_executing(), "looking at a board is not executing");
        assert_eq!(m.in_flight_count(), 0, "the header must not count it busy");

        let done = won + Duration::from_secs(22);
        m.apply(
            ServiceEvent::CheckDone {
                service: "svc".into(),
            },
            done,
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Idle, "the empty poll never closed");
        assert_eq!(
            c.state_entered_at,
            Some(done),
            "the idle dwell anchors at the close"
        );
    }

    #[test]
    fn a_checks_close_returns_to_idle_and_preserves_every_warning() {
        // The close a claim-bearing beat sends when its poll claims nothing — the only
        // thing that can free such a card. It settles the card `Idle` and touches NOTHING
        // else: routed through the `Armed` arm it would clear the `stale` sigil ("this
        // instance runs an old recipe"), the per-arm warning diamond and the crash count,
        // all of which are warnings the operator would never see disappear. Asserted
        // directly rather than by reading the fold.
        let mut m = model();
        let t0 = m.started;
        {
            let card = &mut m.cards[0];
            card.stale = true;
            card.faulted_since_arm = true;
            card.crash_counted = true;
        }
        m.apply(
            ServiceEvent::Checking {
                service: "svc".into(),
            },
            t0,
        );
        assert_eq!(card(&m, "svc").badge, Badge::Checking);

        m.apply(
            ServiceEvent::CheckDone {
                service: "svc".into(),
            },
            t0 + Duration::from_secs(35),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Idle, "the check never closed");
        assert!(c.stale, "the close cleared the stale sigil");
        assert!(
            c.faulted_since_arm,
            "the close cleared the per-arm warning diamond"
        );
        assert!(c.crash_counted, "the close re-opened the crash count");
    }

    #[test]
    fn a_checks_close_never_bounces_a_card_that_moved_on() {
        // The close-vs-anything race. The guard that raises the close spans the whole beat,
        // so it lands *after* whatever the check started: `x` may have minted an optimistic
        // `Stopping` locally, or the check's own claim may already be running as `Busy`.
        // Compare-and-set on the card still reading `Checking`, so neither is knocked back to
        // `Idle` by a close that no longer owns the row.
        for (moved_on, badge) in [
            (
                ServiceEvent::Stopping {
                    service: "svc".into(),
                },
                Badge::Stopping,
            ),
            (
                ServiceEvent::RunStarted {
                    service: "svc".into(),
                },
                Badge::Busy,
            ),
        ] {
            let mut m = model();
            let t0 = m.started;
            m.apply(
                ServiceEvent::Checking {
                    service: "svc".into(),
                },
                t0,
            );
            m.apply(moved_on, t0 + Duration::from_secs(1));
            m.apply(
                ServiceEvent::CheckDone {
                    service: "svc".into(),
                },
                t0 + Duration::from_secs(2),
            );
            assert_eq!(
                card(&m, "svc").badge,
                badge,
                "a late close bounced a {badge:?} card back to Idle"
            );
        }
    }

    #[test]
    fn an_init_fault_crashes_rather_than_staying_idle() {
        // An init fault now emits `service_crashed` (no `armed`, no run): the card lands
        // in the terminal `crashed` alarm — visibly distinct from a healthy idle service.
        let mut m = model();
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "on_start failed, skipping its work: boom".into(),
                poisoned: false,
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
        // Flip to the grouped board this legacy suite indexes over (the boot default is flat,
        // ADR-0066 amendment); the post-`seed` group stamp leaves the collapse set empty, so
        // expand the group and pin the selection to row 1 (the first member). Production boot
        // lands on the flat board's first *service* instead — proven by
        // `boot_selection_lands_on_the_first_service`, not here.
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("afkd.conf".to_string(), false);
        m.select_index(1);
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
        // The board boots **flat** (ADR-0066 amendment) and this suite is about the grouped
        // bucketing, so flip it. The groups were stamped after `seed`, so `seed_expanded_groups`
        // saw none of them and the collapse set is empty; the suite reads members and drives
        // explicit collapses from an expanded start, so expand both here. Collapse-default
        // behaviour is covered by its own fresh seeds.
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("web.conf".to_string(), false);
        m.ui.set_collapsed("workers.conf".to_string(), false);
        m.select_initial();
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
                depth: 0,
                last: true,
            }, VisibleRow::Service {
                card: s1,
                last: false,
                depth: 1,
            }, VisibleRow::Service {
                card: s2,
                last: true,
                depth: 1,
            }, VisibleRow::Group {
                name: "workers.conf",
                members: 1,
                collapsed: false,
                depth: 0,
                last: true,
            }, VisibleRow::Service {
                card: s3,
                last: true,
                depth: 1,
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
        // ADR-0066 amendment: a card with an empty group (bare, un-namespaced) is a top-level peer
        // row — a bare `VisibleRow::Service { depth: 0 }` with NO header above it, and
        // no synthetic `(ungrouped)` group anywhere in the tree.
        let mut m = grouped();
        m.cards.push(CardModel::seed("loose", "manual", false)); // group == "" (top level)
        let rows = m.visible_rows();
        match rows.last() {
            Some(VisibleRow::Service { card, depth: 0, .. }) => assert_eq!(card.name, "loose"),
            other => panic!("the top-level card is not last: {other:?}"),
        }
        // Only the two real groups appear as headers; no empty-keyed bucket survives.
        let groups: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                VisibleRow::Group { name, .. } => Some(*name),
                VisibleRow::Service { .. }
                | VisibleRow::Peek { .. }
                | VisibleRow::Queue { .. }
                | VisibleRow::Spacer
                | VisibleRow::QueuesHeader => None,
            })
            .collect();
        assert_eq!(groups, ["web.conf", "workers.conf"]);
    }

    #[test]
    fn top_level_row_sits_between_two_group_headers_in_config_order() {
        // ADR-0066 amendment: an un-namespaced service takes its own first-appearance slot, so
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
        // Grouped view (the boot default is flat — ADR-0066 amendment), and expand both groups
        // so members render (a post-`seed` group stamp leaves the collapse set empty).
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("A".to_string(), false);
        m.ui.set_collapsed("B".to_string(), false);
        m.select_initial();
        let rows = m.visible_rows();
        // Header A, its member a, the top-level loose, header B, its member b.
        match rows.as_slice() {
            [VisibleRow::Group { name: "A", .. }, VisibleRow::Service { card: a, .. }, VisibleRow::Service {
                card: loose,
                depth: 0,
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
    fn a_namespace_derived_group_renders_as_a_dashboard_header() {
        // ADR-0072 step 5: a service's namespace is derived into `Service.group`
        // at config lowering (see `afkd-lang`'s `a_services_namespace_becomes_its_group`),
        // then flows through the proto snapshot to `CardModel.group` unchanged. This asserts
        // the render end: a `group == "ops"` folds into a `VisibleRow::Group { name: "ops" }`
        // header with the two namespaced services nested under it — the derived value renders
        // as a dashboard group, not just a string on the struct. The render path itself is
        // untouched (ADR-0072 §4); only what feeds it changed.
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("ops::a", "manual", false),
                CardModel::seed("ops::b", "manual", false),
            ],
        );
        // Both services share the one namespace-derived bucket.
        m.cards[0].group = "ops".to_string();
        m.cards[1].group = "ops".to_string();
        // Grouped view (the boot default is flat — ADR-0066 amendment) with the one group open.
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("ops".to_string(), false);
        m.select_initial();
        let rows = m.visible_rows();
        match rows.as_slice() {
            [VisibleRow::Group { name: "ops", .. }, VisibleRow::Service { card: a, .. }, VisibleRow::Service { card: b, .. }] =>
            {
                assert_eq!(a.name, "ops::a");
                assert_eq!(b.name, "ops::b");
            }
            other => panic!("namespace group did not render as a header: {other:?}"),
        }
    }

    /// A readable one-line shape per row — kind, name, depth, member count, collapse and
    /// `last` flags — so a whole nested sequence is asserted as one value rather than a
    /// hand-unrolled `match` per row.
    fn shape(rows: &[VisibleRow<'_>]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                VisibleRow::Group {
                    name,
                    depth,
                    members,
                    collapsed,
                    last,
                } => format!(
                    "G {name} d{depth} ({members}){}{}",
                    if *collapsed { " collapsed" } else { "" },
                    if *last { " last" } else { "" }
                ),
                VisibleRow::Service { card, depth, last } => format!(
                    "S {} d{depth}{}",
                    card.name,
                    if *last { " last" } else { "" }
                ),
                VisibleRow::Peek {
                    line, depth, last, ..
                } => format!(
                    "P {} d{depth}{}",
                    line.map_or("<empty>", |l| l.label.as_str()),
                    if *last { " last" } else { "" }
                ),
                VisibleRow::Spacer => "Q <spacer>".to_string(),
                VisibleRow::QueuesHeader => "Q <header>".to_string(),
                VisibleRow::Queue {
                    lane,
                    parallelism,
                    held,
                    waiting,
                } => format!("Q {lane} p{} h{held} w{waiting}", lane_width(*parallelism)),
            })
            .collect()
    }

    /// Expand every group at every depth (`L`), the starting point for the nested tests that
    /// need the whole tree on screen.
    fn expand_every_group(m: &mut DashboardModel) {
        m.apply_intent(UiIntent::GroupExpandAll);
    }

    #[test]
    fn nested_namespaces_flatten_to_a_depth_tagged_tree() {
        // An `a::b::c` config flattens to a DFS pre-order tree — one header per segment,
        // children in first-appearance config order **per level** with a sub-namespace and a
        // direct service interleaved (`selfdev` before `top`), a bare service keeping its own
        // root slot between namespaces, and a three-level branch nesting all the way down.
        // `last` marks the final child at every depth (a root row is moot-`last`).
        let mut m = nested();
        expand_every_group(&mut m);
        assert_eq!(
            shape(&m.visible_rows()),
            [
                "G afkd d0 (3) last",
                "G afkd::selfdev d1 (2)",
                "S afkd::selfdev::builder d2",
                "S afkd::selfdev::critic d2 last",
                "S afkd::top d1 last",
                "S loose d0 last",
                "G ops d0 (1) last",
                "G ops::db d1 (1) last",
                "G ops::db::backup d2 (1) last",
                "S ops::db::backup::夜間 d3 last",
                "G selfdev d0 (1) last",
                "S selfdev::standalone d1 last",
            ]
        );
    }

    #[test]
    fn a_parent_header_counts_its_whole_subtree() {
        let mut m = nested();
        expand_every_group(&mut m);
        let counts: Vec<(&str, usize)> = m
            .visible_rows()
            .iter()
            .filter_map(|r| match r {
                VisibleRow::Group { name, members, .. } => Some((*name, *members)),
                _ => None,
            })
            .collect();
        assert_eq!(
            counts,
            [
                ("afkd", 3),
                ("afkd::selfdev", 2),
                ("ops", 1),
                ("ops::db", 1),
                ("ops::db::backup", 1),
                ("selfdev", 1),
            ]
        );
    }

    #[test]
    fn collapsing_a_parent_hides_its_whole_subtree() {
        // Folding a root header hides every descendant — sub-namespace headers included,
        // not just the services — and expanding it restores the subtree exactly. A re-render
        // is identical, so the shape is a function of the collapse set, not of how often it
        // was drawn.
        let mut m = nested();
        expand_every_group(&mut m);
        let open = shape(&m.visible_rows());
        m.ui.set_collapsed("afkd".to_string(), true);
        assert_eq!(
            shape(&m.visible_rows()),
            [
                "G afkd d0 (3) collapsed last",
                "S loose d0 last",
                "G ops d0 (1) last",
                "G ops::db d1 (1) last",
                "G ops::db::backup d2 (1) last",
                "S ops::db::backup::夜間 d3 last",
                "G selfdev d0 (1) last",
                "S selfdev::standalone d1 last",
            ],
            "a collapsed parent hides its descendant headers too"
        );
        // `visible_rows` is a pure read of `&self`, so the shape is a function of the collapse
        // set alone; that it does not depend on how often it was drawn is proven below by the
        // fold→unfold round trip landing back on `open`, not by comparing a call to itself.
        m.ui.set_collapsed("afkd".to_string(), false);
        assert_eq!(shape(&m.visible_rows()), open, "expanding restores exactly");
    }

    #[test]
    fn a_descendants_collapse_state_survives_its_ancestors_fold() {
        // Collapse state is per-node. Fold the child, fold the parent, re-open the
        // parent — the child is still folded (its own state was remembered, not reset by the
        // ancestor that hid it).
        let mut m = nested();
        expand_every_group(&mut m);
        m.ui.set_collapsed("afkd::selfdev".to_string(), true);
        m.ui.set_collapsed("afkd".to_string(), true);
        m.ui.set_collapsed("afkd".to_string(), false);
        assert_eq!(
            shape(&m.visible_rows())[..3],
            [
                "G afkd d0 (3) last",
                "G afkd::selfdev d1 (2) collapsed",
                "S afkd::top d1 last",
            ]
        );
    }

    #[test]
    fn collapse_keys_are_full_paths() {
        // The collapse set keys on the **path**, so the nested `afkd::selfdev` and the
        // root `selfdev` — same leaf, different nodes — fold independently.
        let mut m = nested();
        expand_every_group(&mut m);
        m.ui.set_collapsed("selfdev".to_string(), true);
        let rows = shape(&m.visible_rows());
        assert!(
            rows.contains(&"G afkd::selfdev d1 (2)".to_string()),
            "the nested namespace stays open: {rows:?}"
        );
        assert!(
            rows.contains(&"G selfdev d0 (1) collapsed last".to_string()),
            "the same-named root group folds: {rows:?}"
        );
        assert!(
            !rows.contains(&"S selfdev::standalone d1 last".to_string()),
            "the folded root's member is hidden: {rows:?}"
        );
    }

    #[test]
    fn expand_all_opens_every_depth() {
        // D5: `L` from the fully-collapsed boot state must open descendant headers too —
        // they are not in `visible_rows()` yet (their ancestors hide them), so sourcing the
        // names from the *fully expanded* row set is what keeps the tree from opening
        // half-way.
        let mut m = nested();
        assert_eq!(
            m.visible_rows().len(),
            4,
            "boot is fully collapsed: three root headers plus the bare service"
        );
        m.apply_intent(UiIntent::GroupExpandAll);
        assert_eq!(shape(&m.visible_rows()).len(), 12, "every depth is open");
        assert!(
            shape(&m.visible_rows()).contains(&"S ops::db::backup::夜間 d3 last".to_string()),
            "the depth-3 leaf is on screen"
        );
    }

    #[test]
    fn bulk_fold_settles_on_the_nearest_visible_ancestor() {
        // D6: `H` from a depth-3 leaf collapses everything, so neither the leaf nor its two
        // intermediate headers survive — the cursor walks the anchored path's prefixes
        // (`ops::db::backup`, `ops::db`, `ops`) and lands on the root header that is still on
        // screen, rather than on whatever row inherited the index.
        let mut m = nested();
        expand_every_group(&mut m);
        let leaf = m
            .visible_rows()
            .iter()
            .position(
                |r| matches!(r, VisibleRow::Service { card, .. } if card.name.ends_with("夜間")),
            )
            .expect("the depth-3 leaf is visible");
        m.select_index(leaf);
        m.apply_intent(UiIntent::GroupCollapseAll);
        assert!(
            matches!(
                m.visible_rows().get(m.selected_index()),
                Some(VisibleRow::Group { name: "ops", .. })
            ),
            "settled on {:?}",
            shape(&m.visible_rows())[m.selected_index()]
        );
    }

    #[test]
    fn rollup_is_transitive_over_the_whole_subtree() {
        // A crash (and the activity/in-flight/open-leaf facets) on a depth-2 member
        // surfaces on the depth-0 header that hides it, while a sibling subtree's header
        // stays clean — health is the one thing that must survive a collapse (ADR-0064).
        let mut m = nested();
        let now = Instant::now();
        let card = m.card_mut("afkd::selfdev::critic").unwrap();
        card.badge = Badge::Crashed;
        card.last_activity_at = Some(now);
        card.in_flight_since = Some(now);
        for path in ["afkd", "afkd::selfdev"] {
            let rollup = m.group_rollup(path);
            assert!(rollup.any_crashed, "{path} rolls up the crash");
            assert_eq!(
                rollup.latest_activity,
                Some(now),
                "{path} rolls up activity"
            );
            assert_eq!(
                rollup.oldest_in_flight_since,
                Some(now),
                "{path} rolls up the in-flight instant"
            );
        }
        let clean = m.group_rollup("ops");
        assert!(!clean.any_crashed, "a sibling subtree stays clean");
        assert_eq!(clean.latest_activity, None);
        // `ab` is not `a`'s child — the prefix test is on the `::` boundary, not on bytes.
        assert!(
            !in_subtree("afkdx::svc", "afkd"),
            "no bare-prefix false match"
        );
    }

    #[test]
    fn service_rows_are_every_visible_card_once_in_config_order_at_every_depth() {
        // The `#` column the criterion names was removed with the
        // number-jump (see `shell::digit_keys_are_no_ops`), but the ordering invariant it
        // projected is real — the service rows of the fully-open tree are exactly
        // `visible_cards()`, once each, in config order, with every group row at every depth
        // skipped.
        let mut m = nested();
        expand_every_group(&mut m);
        let rows = m.visible_rows();
        let services: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                VisibleRow::Service { card, .. } => Some(card.name.as_str()),
                _ => None,
            })
            .collect();
        let cards: Vec<&str> = m.visible_cards().map(|c| c.name.as_str()).collect();
        assert_eq!(services, cards);
        assert_eq!(
            services,
            [
                "afkd::selfdev::builder",
                "afkd::selfdev::critic",
                "afkd::top",
                "loose",
                "ops::db::backup::夜間",
                "selfdev::standalone",
            ]
        );
    }

    #[test]
    fn selected_targets_on_a_nested_header_is_the_whole_subtree() {
        // A group operator key on a nested header fans out over every descendant —
        // whether the subtree is expanded or collapsed (a collapse hides rows, never targets)
        // — and never leaks into a sibling or a same-named root group.
        let mut m = nested();
        expand_every_group(&mut m);
        for collapsed in [false, true] {
            m.ui.set_collapsed("afkd".to_string(), collapsed);
            let idx = m
                .visible_rows()
                .iter()
                .position(|r| matches!(r, VisibleRow::Group { name: "afkd", .. }))
                .expect("the root header is always visible");
            m.select_index(idx);
            let targets: Vec<&str> = m
                .selected_targets()
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            assert_eq!(
                targets,
                [
                    "afkd::selfdev::builder",
                    "afkd::selfdev::critic",
                    "afkd::top"
                ],
                "collapsed={collapsed}"
            );
        }
        // The same-named root group targets only its own member, not the nested namespace's.
        let idx = m
            .visible_rows()
            .iter()
            .position(|r| {
                matches!(
                    r,
                    VisibleRow::Group {
                        name: "selfdev",
                        ..
                    }
                )
            })
            .unwrap();
        m.select_index(idx);
        assert_eq!(
            m.selected_targets()
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["selfdev::standalone"]
        );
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
                                          // Grouped view (the boot default is flat — ADR-0066 amendment) with A expanded, so the
                                          // layout is `[A, a, loose]` and the top-level row sits at row 2.
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("A".to_string(), false);
        // Select the top-level row (header A row 0, member a row 1, loose row 2).
        m.select_index(2);
        assert!(matches!(
            m.visible_rows()[2],
            VisibleRow::Service { depth: 0, .. }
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
    fn group_rollup_latest_activity_is_the_most_recent_member() {
        // ADR-0030: the group Activity rollup is the **most-recent** member
        // `last_activity_at` (the max instant), not a sum — "this group was last alive X ago".
        // Three members active at t0 < t1 < t2 ⇒ the rollup is t2; an empty group is `None`.
        let mut m = grouped();
        for c in &mut m.cards {
            c.group = "lunchbox.conf".to_string();
        }
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(30);
        let t2 = t0 + Duration::from_secs(90);
        m.cards[0].last_activity_at = Some(t1);
        m.cards[1].last_activity_at = Some(t2); // the newest
        m.cards[2].last_activity_at = Some(t0);
        assert_eq!(m.group_rollup("lunchbox.conf").latest_activity, Some(t2));
        // A group with no ever-active member folds to `None` (blank cell).
        assert_eq!(m.group_rollup("absent.conf").latest_activity, None);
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
    fn group_row_run_and_info_toggles_are_inert() {
        // ADR-0064 (the `o`/`i` AC, reframed to the current bindings): with a group header
        // selected `selected_card()` is `None`, so `TreeOpen`/`InfoToggle` no-op — the view
        // stays `List` rather than opening a neighbouring card's run view/info.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst); // web.conf header
        assert!(m.selected_card().is_none());
        m.apply_intent(UiIntent::TreeOpen);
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
    fn toggle_on_a_service_row_peeks_it_not_the_group() {
        // The `enter`/`space` handler is row-kind-dispatched: on a **service** row it toggles
        // that service's activity peek (the third expand level), never the group. s1 has no
        // activity, so opening its peek adds the single dim `idle` placeholder row; the group
        // `expanded` set is untouched, and the selection stays on s1 (peek rows sit below it,
        // non-selectable).
        let mut m = grouped(); // [G web (expanded), s1, s2, G workers, s3]
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1, a service row
        assert_eq!(m.selected_card().unwrap().name, "s1");
        let before = m.visible_rows().len();
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(
            m.visible_rows().len(),
            before + 1,
            "s1's `idle` peek row appears"
        );
        assert_eq!(
            m.selected_card().unwrap().name,
            "s1",
            "the selection stays on the peeked service"
        );
        // Toggling again closes the peek — back to the prior row count.
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(m.visible_rows().len(), before, "the peek closed");
    }

    /// A single top-level (bare, un-namespaced) service, for the activity-peek tests — row 0 is the
    /// service itself (no group header), so `select_initial` lands on it and `ToggleCollapse`
    /// peeks it.
    fn peekable() -> DashboardModel {
        DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![CardModel::seed("svc", "manual", false)],
        )
    }

    /// The peek-row **labels** of `m`'s current flatten, in order — the `<glyph> <label>`
    /// text of each real peek line, and [`PEEK_EMPTY`] for the placeholder. The rail metadata
    /// (result/duration/output/cost) is a render-only concern the layout tests cover; these
    /// model tests assert the label window, so they read the label alone.
    fn peek_texts(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .iter()
            .filter_map(|r| match r {
                VisibleRow::Peek { line, .. } => Some(match line {
                    Some(pl) => pl.label.clone(),
                    None => PEEK_EMPTY.to_string(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Open `service`'s activity peek without needing the cursor on it — the fold a `Space`
    /// (or a restored [`ViewState`]) leaves — and refresh the snapshot, so its block renders.
    fn open_peek(m: &mut DashboardModel, service: &str) {
        m.ui.toggle_peek(service.to_string());
        m.refresh_peek();
    }

    /// Grow `service`'s peek block from the one-row [`PEEK_EMPTY`] placeholder to a full
    /// active branch, opening the peek first if it is closed: a workflow container over four
    /// leaves labelled the way a real `afkd` run labels them — wide CJK, emoji, a long
    /// Cyrillic step, and one **unlabelled** leaf — so the flatten is exercised against the
    /// spellings that break width math rather than a one-line `foo`.
    fn grow_peek(m: &mut DashboardModel, service: &str) {
        use afkd_engine::trace::NodeKind;
        if !m.ui.is_peeked(service) {
            m.ui.toggle_peek(service.to_string());
        }
        topen_kind(m, service, 1, None, NodeKind::Workflow, "reports 📈 début");
        topen(m, service, 2, Some(1), "夜間バックアップ を 実行");
        topen(m, service, 3, Some(1), "сверка расписаний — шаг 2");
        topen(
            m,
            service,
            4,
            Some(1),
            "curl -sS https://example.invalid/very/long/path",
        );
        topen(m, service, 5, Some(1), "");
        m.refresh_peek();
    }

    /// Shrink `service`'s peek back to the one-row placeholder by clearing the run it was
    /// showing — the empty half of the empty→N→empty cycle a heartbeat refresh walks when a
    /// service's run is replaced by a shorter one. The peek stays **open**.
    fn shrink_peek(m: &mut DashboardModel, service: &str) {
        m.card_mut(service).expect("a seeded service").trace = TraceTree::default();
        m.refresh_peek();
    }

    #[test]
    fn peek_shows_last_n_activity_lines_not_raw_stdout() {
        // The ancestor row is always shown; the 5-cap is the leaf level only.
        use afkd_engine::trace::NodeKind;
        let mut m = peekable();
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Cmd, "tools/bcx");
        topen_kind(&mut m, "svc", 3, Some(1), NodeKind::Fs, "Cargo.toml");
        topen_kind(&mut m, "svc", 4, Some(1), NodeKind::Tool, "Bash: cat");
        topen_kind(&mut m, "svc", 5, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 6, Some(1), NodeKind::Cmd, "cargo test");
        topen_kind(&mut m, "svc", 7, Some(1), NodeKind::Tool, "Edit");
        // A raw stdout line tagged to a node — it must NOT leak into the peek.
        tpush(&mut m, "svc", Some(4), "half a git diff fragment");

        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse); // peek svc (toggles + refreshes)

        let g = treeview::kind_glyph;
        let expected = vec![
            format!("{} wf", g(NodeKind::Workflow)),
            format!("{} Cargo.toml", g(NodeKind::Fs)),
            format!("{} Bash: cat", g(NodeKind::Tool)),
            format!("{} builder", g(NodeKind::Agent)),
            format!("{} cargo test", g(NodeKind::Cmd)),
            format!("{} Edit", g(NodeKind::Tool)),
        ];
        assert_eq!(
            peek_texts(&m),
            expected,
            "the wf ancestor row then the newest {PEEK_LINES} activity children, oldest→newest"
        );
        assert!(
            peek_texts(&m).iter().all(|p| !p.contains("git diff")),
            "raw stdout never leaks into the peek"
        );
    }

    #[test]
    fn peek_appends_the_node_detail_like_the_run_tree() {
        // A tool node puts "Bash" in `label` and the command in `detail`; the peek must append it
        // as `<glyph> <label> <detail>` (identical to the run tree, via the shared
        // `treeview::node_line`), while a detail-less node stays a bare `<glyph> <label>`.
        use afkd_engine::trace::NodeKind;
        let mut m = peekable();
        topen_detail(
            &mut m,
            "svc",
            1,
            None,
            NodeKind::Tool,
            "Bash",
            "cargo test -p afkd-lang",
        );
        // Both nodes belong to **one** run (the guard runs under the tool's run), so the tree
        // holds a single root — N parentless nodes would be N runs, which the peek no longer
        // rolls together.
        topen_kind(
            &mut m,
            "svc",
            2,
            Some(1),
            NodeKind::Guard,
            "test -f blocked",
        );

        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse); // peek svc (toggles + refreshes)

        let g = treeview::kind_glyph;
        let expected = vec![
            format!("{} Bash cargo test -p afkd-lang", g(NodeKind::Tool)),
            format!("{} test -f blocked", g(NodeKind::Guard)),
        ];
        assert_eq!(
            peek_texts(&m),
            expected,
            "the tool line shows its detail; the detail-less guard line is unchanged"
        );
    }

    #[test]
    fn peek_rows_are_non_selectable_cursor_skips_them() {
        // `j`/`k` jump over an expanded service's peek rows to the next service/group, and
        // the cursor never resolves onto a peek row.
        let mut m = grouped(); // [G web, s1, s2, G workers, s3]
        topen(&mut m, "s1", 1, None, "a");
        topen(&mut m, "s1", 2, None, "b");
        topen(&mut m, "s1", 3, None, "c");
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1
        assert_eq!(m.selected_card().unwrap().name, "s1");
        m.apply_intent(UiIntent::ToggleCollapse); // peek s1 (3 rows below it)

        // Down skips the three peek rows straight to s2.
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "s2");
        // Up skips back over them to s1.
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_card().unwrap().name, "s1");
        // The resting cursor is always a selectable (service/group) row, never a peek.
        let rows = m.visible_rows();
        assert!(matches!(
            rows[m.selected_index()],
            VisibleRow::Service { .. } | VisibleRow::Group { .. }
        ));
    }

    #[test]
    fn a_peek_growing_above_the_cursor_leaves_it_on_its_service() {
        // The row index must move every time (a peek that changed no row count would prove
        // nothing); the *service* under the cursor must not.
        let mut m = grouped(); // [G web, s1, s2, G workers, s3]
        m.select_index(2);
        assert_eq!(m.selected_card().unwrap().name, "s2");

        // The cursor's row after each edge, asserted as one sequence at the end so a peek
        // that failed to change the row count cannot pass this test silently.
        let mut rows = vec![m.selected_index()];
        let still_on_s2 = |m: &DashboardModel, rows: &mut Vec<usize>, edge: &str| {
            rows.push(m.selected_index());
            assert_eq!(
                m.selected_card().map(|c| c.name.as_str()),
                Some("s2"),
                "the cursor left its service on the {edge} edge: {:?}",
                row_labels(m)
            );
            assert!(
                matches!(
                    m.visible_rows()[m.selected_index()],
                    VisibleRow::Service { .. }
                ),
                "…and landed on a non-service row"
            );
        };

        // empty: the peek opens on a service that has never run — one placeholder row.
        open_peek(&mut m, "s1");
        assert_eq!(peek_texts(&m), [PEEK_EMPTY], "the placeholder row alone");
        still_on_s2(&m, &mut rows, "open");
        // N: a real run folds in — the workflow container plus its four wide/unicode leaves.
        grow_peek(&mut m, "s1");
        assert_eq!(
            peek_texts(&m).len(),
            5,
            "the full active branch: {:?}",
            peek_texts(&m)
        );
        still_on_s2(&m, &mut rows, "grow");
        // empty again: the run it was showing is gone, back to the placeholder.
        shrink_peek(&mut m, "s1");
        assert_eq!(peek_texts(&m), [PEEK_EMPTY]);
        still_on_s2(&m, &mut rows, "shrink");

        assert_eq!(
            rows,
            [2, 3, 7, 3],
            "the cursor's row index moved on every peek edge"
        );
    }

    #[test]
    fn opening_and_closing_a_peek_above_the_cursor_leaves_it_on_its_service() {
        // The same guarantee across the *toggle* edges, driven the way another client (or a
        // re-attach) drives them: the peek set is replaced wholesale by a restored
        // `ViewState`, never by a key on the selected row — `ToggleCollapse` can only peek the
        // row the cursor is on, which is exactly the row this test must not touch.
        let mut m = grouped();
        grow_peek(&mut m, "s1"); // a real run to show, then close the peek again
        m.ui.toggle_peek("s1".to_string());
        m.refresh_peek();
        m.select_index(2);
        assert_eq!(m.selected_card().unwrap().name, "s2");
        let closed = m.selected_index();

        let expanded: Vec<String> = m.view_state().expanded;
        m.restore_view_state(&ViewState {
            expanded: expanded.clone(),
            peeked: vec!["s1".to_string()],
            grouped: true,
            busy_only: false,
        });
        m.refresh_peek();
        assert!(
            m.selected_index() > closed,
            "the opened peek shifted the rows"
        );
        assert_eq!(
            m.selected_card().unwrap().name,
            "s2",
            "the cursor stayed on its service across the open edge"
        );

        m.restore_view_state(&ViewState {
            expanded,
            peeked: Vec::new(),
            grouped: true,
            busy_only: false,
        });
        m.refresh_peek();
        assert_eq!(
            m.selected_index(),
            closed,
            "the closed peek gave the rows back"
        );
        assert_eq!(
            m.selected_card().unwrap().name,
            "s2",
            "…and the cursor stayed on its service across the close edge"
        );
    }

    #[test]
    fn a_peek_growing_above_a_selected_group_header_leaves_it_there() {
        // The header leg of the same guarantee: a cursor parked on the `workers.conf` header
        // (where the group operator keys fan out to its members) must not slide when `s1`'s
        // peek grows two rows above it — and `j`/`k` must still step off the header exactly as
        // they did before.
        let mut m = grouped();
        let workers = row_labels(&m)
            .iter()
            .position(|l| l == "[workers.conf]")
            .expect("the workers header renders");
        m.select_index(workers);
        assert!(m.selected_card().is_none(), "a header selects no card");

        grow_peek(&mut m, "s1");
        assert_eq!(
            m.selected_index(),
            workers + 5,
            "the header's row moved by the five peek rows"
        );
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group {
                    name: "workers.conf",
                    ..
                }
            ),
            "…and the cursor is still on that header: {:?}",
            row_labels(&m)
        );
        assert_eq!(
            m.selected_targets()
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["s3"],
            "a group op still fans out to the header's members"
        );

        // Nav off the header is unchanged: down to its member, back up to the header.
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "s3");
        m.apply_intent(UiIntent::SelectUp);
        assert!(matches!(
            m.visible_rows()[m.selected_index()],
            VisibleRow::Group {
                name: "workers.conf",
                ..
            }
        ));
    }

    #[test]
    fn peeked_service_peek_moves_in_band_per_event() {
        // A busy **peeked** service rebuilds its peek in-band on every fold (the scoped
        // `refresh_peek_for` beside the age stamp), so a heartbeat no longer folds a backlog —
        // there is none.
        use afkd_engine::trace::NodeKind;
        let mut m = peekable();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Cmd, "first");
        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse); // open + refresh once
        assert_eq!(m.cards[0].peek.len(), 1);

        // Nineteen more activity events, no heartbeat between them — each rebuilds in-band. They
        // are one busy run, so they nest under the root that opened it; nineteen parentless
        // nodes would be nineteen runs, and the peek shows one run at a time.
        for id in 2..=20u64 {
            topen_kind(&mut m, "svc", id, Some(1), NodeKind::Cmd, &format!("n{id}"));
        }
        assert_eq!(
            m.cards[0].peek.len(),
            1 + PEEK_LINES,
            "the peek has already moved — no `refresh_peek` call needed"
        );
        assert_eq!(
            m.cards[0].peek.last().unwrap().label,
            format!("{} n20", treeview::kind_glyph(NodeKind::Cmd)),
            "the in-band peek reflects the newest event without a heartbeat"
        );

        // The heartbeat is now idempotent: no backlog to fold.
        let before = m.cards[0].peek.clone();
        m.refresh_peek();
        assert_eq!(
            m.cards[0].peek, before,
            "the heartbeat sweep is a no-op once the peek is already current"
        );
    }

    #[test]
    fn peeked_service_peek_reflects_new_node_in_the_same_fold() {
        // After a single trace fold for a **peeked** service, the rendered peek reflects
        // the new node in the same step its `Last Activity` age resets — no 1-frame/heartbeat
        // lag. Assert BOTH cells are current with NO `refresh_peek()` call between the fold and
        // the assertion.
        use afkd_engine::trace::NodeKind;
        let mut m = peekable();
        // A run is in flight, as it is whenever a peeked service's tree is actually growing —
        // the anchor only moves for output *from a run*, so the "both cells move together"
        // subject needs the card busy.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        topen_kind(
            &mut m,
            "svc",
            1,
            None,
            afkd_engine::trace::NodeKind::Workflow,
            "wf",
        );
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Tool, "Bash: seeded");
        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse); // open the peek
        assert!(
            !peek_texts(&m).iter().any(|p| p.contains("fresh-node")),
            "the fresh node is not in the peek before its fold"
        );

        // A single fresh event lands — no heartbeat after it.
        let before = card(&m, "svc").last_activity_at;
        topen_kind(&mut m, "svc", 3, Some(1), NodeKind::Agent, "fresh-node");

        // (a) The peek is current in-band — the new node's label is already rendered.
        assert!(
            peek_texts(&m).iter().any(|p| p.contains("fresh-node")),
            "the peek reflects the just-folded node with no refresh_peek() call"
        );
        // (b) The age anchor is freshly (re-)stamped in the same fold — both cells move together.
        let after = card(&m, "svc").last_activity_at;
        assert!(after.is_some(), "the fold stamps the activity anchor");
        assert!(
            after >= before,
            "the age anchor is re-stamped by the same fold that moved the peek"
        );
    }

    #[test]
    fn peeked_service_peek_refreshes_on_a_trailing_log_fold() {
        // The `apply_log` sibling call site: a log push never enters the trace-derived peek
        // (raw stdout lives in a separate ring), but it must not stall the peek either. Fold a
        // trace node, then a log line tagged to it, on a peeked service — the peek stays current
        // (reflects the trace node) across the log fold, no heartbeat needed.
        use afkd_engine::trace::NodeKind;
        let mut m = peekable();
        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse); // open the peek
        topen_kind(&mut m, "svc", 1, None, NodeKind::Cmd, "build");
        assert!(peek_texts(&m).iter().any(|p| p.contains("build")));

        // A raw stdout line tagged to the node — folds through `apply_log`'s scoped refresh.
        tpush(&mut m, "svc", Some(1), "half a git diff fragment");
        assert!(
            peek_texts(&m).iter().any(|p| p.contains("build")),
            "the trace-derived peek stays current across a log fold"
        );
        assert!(
            peek_texts(&m).iter().all(|p| !p.contains("git diff")),
            "raw stdout never leaks into the peek even via the log call site"
        );
    }

    #[test]
    fn busy_collapsed_service_peek_stays_empty_no_rebuild() {
        // The scoped refresh must NOT rebuild peeks for a non-peeked service. A busy
        // service folding many events while its peek is **collapsed** short-circuits on the
        // `is_peeked` gate and never builds a snapshot — its `card.peek` stays empty. (Contrast
        // `peeked_service_peek_moves_in_band_per_event`, where an open peek does move in-band.)
        use afkd_engine::trace::NodeKind;
        let mut m = peekable();
        m.select_initial(); // svc selected but NOT toggled open
        for id in 1..=20u64 {
            topen_kind(&mut m, "svc", id, None, NodeKind::Cmd, &format!("n{id}"));
        }
        assert!(
            m.cards[0].peek.is_empty(),
            "a collapsed service never builds its peek snapshot per event"
        );
        assert!(
            peek_texts(&m).is_empty(),
            "no peek rows render for a collapsed service"
        );
    }

    #[test]
    fn empty_service_peek_shows_the_empty_placeholder() {
        // Expanding a service with no captured activity shows exactly one placeholder row
        // (never an empty gap or a crash), reading `empty` — not `idle`, which would collide
        // with the `Idle` badge state.
        let mut m = peekable(); // svc has an empty trace
        m.select_initial();
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(peek_texts(&m), vec![PEEK_EMPTY.to_string()]);
        // The placeholder word must not collide with the `Idle` badge label (case-insensitive):
        // a busy-but-uncaptured service reads as an absence, not a lifecycle state.
        assert_ne!(
            PEEK_EMPTY.to_ascii_lowercase(),
            Badge::Idle.label().to_ascii_lowercase(),
            "the empty-peek word must not collide with the Idle badge"
        );
    }

    #[test]
    fn peek_rows_extend_the_selection_row_domain() {
        // Peek rows are just more `VisibleRow`s in the one flatten, so opening a peek
        // grows the selection domain (`visible_rows()`) by exactly the peek's rows.
        let mut m = grouped();
        topen(&mut m, "s1", 1, None, "a");
        topen(&mut m, "s1", 2, Some(1), "b"); // one run: root + its child, so the peek is 2 rows
        let base = m.visible_rows().len();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1
        m.apply_intent(UiIntent::ToggleCollapse); // peek s1 → +2 rows
        assert_eq!(
            m.visible_rows().len(),
            base + 2,
            "the peek's two rows join the one flatten"
        );
    }

    #[test]
    fn peek_rows_shrinking_across_runs_keep_the_selection() {
        // The peek's height changes when a service reruns — a six-row branch is replaced by the
        // fresh run's two rows the instant it nests — and the rows below it shift up by four.
        // The cursor is a row *identity*, so a selection parked below the peek must stay on the
        // same service rather than sliding onto whatever now occupies its old index.
        use afkd_engine::trace::NodeKind;
        let mut m = grouped(); // web.conf [s1, s2], workers.conf [s3]
        open_peek(&mut m, "s1");
        // Run A: a workflow over six leaves ⇒ the container row + the newest five.
        topen_kind(&mut m, "s1", 1, None, NodeKind::Workflow, "wf nightly");
        for id in 2..=7u64 {
            topen(&mut m, "s1", id, Some(1), &format!("шаг {id}"));
        }
        assert_eq!(peek_texts(&m).len(), 1 + PEEK_LINES, "run A's full branch");

        select_row(&mut m, "service s3 ");
        let before = m.selected_card().map(|c| c.name.clone());

        // Run B opens a bare container — nothing in it yet, so run A's tail stays on screen.
        topen_kind(&mut m, "s1", 8, None, NodeKind::Sandbox, "s1::sandbox");
        assert_eq!(
            peek_texts(&m).len(),
            1 + PEEK_LINES,
            "a childless fresh root shows nothing of its own"
        );
        // …then it nests, superseding run A: the block collapses from six rows to two.
        topen(&mut m, "s1", 9, Some(8), "restore --from=夜間");
        assert_eq!(peek_texts(&m).len(), 2, "run B's container + its one leaf");

        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            before,
            "the identity cursor stays on s3 across the four-row shrink above it"
        );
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
    fn bulk_fold_collapses_and_expands_every_group() {
        // `H` collapses every group (only headers left), `L` expands every group back.
        let mut m = grouped(); // web.conf {s1,s2} + workers.conf {s3}, both expanded (5 rows)
        m.apply_intent(UiIntent::GroupCollapseAll);
        let rows = m.visible_rows();
        assert!(
            rows.iter().all(|r| matches!(r, VisibleRow::Group { .. })),
            "collapse-all leaves only headers: {rows:?}",
        );
        assert_eq!(rows.len(), 2, "both group headers stay");
        m.apply_intent(UiIntent::GroupExpandAll);
        assert_eq!(m.visible_rows().len(), 5, "expand-all brings members back");
        assert!(
            !m.ui.is_collapsed("web.conf") && !m.ui.is_collapsed("workers.conf"),
            "every group is expanded",
        );
    }

    #[test]
    fn bulk_collapse_resettles_a_hidden_member_onto_its_header() {
        // A collapse-all that hides the cursor's member row re-settles onto the nearest
        // visible ancestor — its group header.
        let mut m = grouped();
        m.apply_intent(UiIntent::SelectFirst);
        m.apply_intent(UiIntent::SelectDown); // s1, a member under web.conf
        assert_eq!(m.selected_card().unwrap().name, "s1");
        m.apply_intent(UiIntent::GroupCollapseAll);
        assert!(
            m.selected_card().is_none(),
            "selection is no longer on a (now-hidden) member",
        );
        assert!(
            matches!(
                m.visible_rows().get(m.selected_index()),
                Some(VisibleRow::Group {
                    name: "web.conf",
                    collapsed: true,
                    ..
                })
            ),
            "selection fell back to the web.conf header",
        );
    }

    #[test]
    fn bulk_expand_keeps_the_selected_header_across_the_index_shift() {
        // A header selection survives an expand-all that opens groups above it,
        // shifting its row index — the re-anchor follows the header, not the raw index.
        let mut m = grouped();
        m.apply_intent(UiIntent::GroupCollapseAll); // rows: [web.conf, workers.conf]
        m.apply_intent(UiIntent::SelectDown); // workers.conf header, index 1
        assert!(matches!(
            m.visible_rows().get(m.selected_index()),
            Some(VisibleRow::Group {
                name: "workers.conf",
                ..
            })
        ));
        m.apply_intent(UiIntent::GroupExpandAll); // web.conf's members reappear above
        assert_eq!(m.selected_index(), 3, "workers.conf shifted down two rows");
        assert!(
            matches!(
                m.visible_rows().get(m.selected_index()),
                Some(VisibleRow::Group {
                    name: "workers.conf",
                    collapsed: false,
                    ..
                })
            ),
            "the selection still sits on the workers.conf header",
        );
    }

    #[test]
    fn a_vanished_selection_falls_back_by_the_documented_cascade() {
        // The other half of the identity story: what happens when the cursor's row is gone.
        // One test per leg of `resolve_selection`'s documented cascade, each asserting the
        // landing is in bounds, selectable (never a peek row), and the step the doc names.
        let selectable = |m: &DashboardModel| {
            let rows = m.visible_rows();
            assert!(m.selected_index() < rows.len(), "the landing is in bounds");
            assert!(
                is_selectable(&rows[m.selected_index()]),
                "the landing is selectable, not a peek row: {:?}",
                shape(&rows)[m.selected_index()]
            );
        };

        // (a) Step 4, positional — a `/` needle filters the selected service out. A
        // filtered-out row is *gone*, not folded, so the cursor holds its place rather than
        // climbing to its (still-rendered) group header. Driven with a peek block open above
        // the cursor, so the stored row hint is stale when the needle lands.
        let mut m = grouped();
        grow_peek(&mut m, "s1");
        m.select_index(m.visible_rows().len() - 1); // s3, under workers.conf
        assert_eq!(m.selected_card().unwrap().name, "s3");
        type_needle(&mut m, "web"); // s3 vanishes; web.conf + s1 + its peek + s2 remain
        selectable(&m);
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("s2".to_string()),
            "the positional snap lands on a visible card: {:?}",
            shape(&m.visible_rows())
        );

        // (b) Step 2, the ancestor walk from a *service* key — `H` hides the cursor's member
        // under its group header, and the cursor renders there without forgetting the member.
        let mut m = grouped();
        m.select_index(1); // s1
        m.apply_intent(UiIntent::GroupCollapseAll);
        selectable(&m);
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group {
                    name: "web.conf",
                    ..
                }
            ),
            "a hidden member resolves onto its visible ancestor header"
        );

        // (c) Step 2, the ancestor walk from a *group* key — the leg a service-only walk
        // would drop: the cursor is on the **nested** `ops::db` header, `H` hides it under
        // `ops`, and it must land on `ops` rather than snapping positionally.
        let mut m = nested();
        expand_every_group(&mut m);
        select_row(&mut m, "group ops::db d");
        m.apply_intent(UiIntent::GroupCollapseAll);
        selectable(&m);
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group { name: "ops", .. }
            ),
            "a hidden nested header resolves onto its visible ancestor: {:?}",
            shape(&m.visible_rows())[m.selected_index()]
        );

        // (d) Step 4 again, via a removal — a reload drops the selected service.
        let mut m = grouped();
        m.select_index(2); // s2
        m.apply(
            ServiceEvent::Dropped {
                service: "s2".to_string(),
            },
            Instant::now(),
        );
        selectable(&m);
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group {
                    name: "workers.conf",
                    ..
                }
            ),
            "the dropped card's cursor holds its place — the row that slid into it: {:?}",
            shape(&m.visible_rows())
        );
        // …and the stronger half: a drop *above* the cursor leaves it on its own service.
        let mut m = grouped();
        m.select_index(2); // s2
        m.apply(
            ServiceEvent::Dropped {
                service: "s1".to_string(),
            },
            Instant::now(),
        );
        selectable(&m);
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("s2".to_string()),
            "a drop above the cursor does not move it off its service"
        );
    }

    #[test]
    fn bulk_fold_touches_only_the_group_set_not_per_service_state() {
        // `L`/`H` write only the group `expanded` set — never the per-service
        // run-tree overrides a future service-activity peek would use. Guards against a bulk
        // fold fighting the peek.
        let mut m = grouped();
        m.apply_intent(UiIntent::GroupExpandAll);
        m.apply_intent(UiIntent::GroupCollapseAll);
        assert!(
            m.ui.tree_overrides.is_empty() && m.ui.tree_body_expanded.is_empty(),
            "bulk group fold left the run-tree state untouched",
        );
    }

    #[test]
    fn collapsed_group_never_mis_resolves_the_selected_card() {
        // With a group collapsed, for EVERY starting row
        // `selected_card()` is either `None` (a group row) or exactly the card that row
        // carried — never a neighbour shifted by hidden rows. Driven against the mechanism
        // that can actually shift them now: after the cursor is placed, a peek block **grows
        // on the first service**, pushing every row below it down.
        let mut m = grouped();
        m.select_index(3); // the trailing `workers.conf` header
        m.apply_intent(UiIntent::ToggleCollapse); // collapse it, hiding `s3`
        assert_eq!(
            shape(&m.visible_rows()),
            [
                "G web.conf d0 (2) last",
                "S s1 d1",
                "S s2 d1 last",
                "G workers.conf d0 (1) collapsed last"
            ],
            "the fixture is a header, its two members, then a collapsed group"
        );
        // Snapshot the expected per-row card (owned, ending the borrow of `m`) so the loop
        // can place the cursor on each row in turn.
        let expected: Vec<Option<String>> = m
            .visible_rows()
            .iter()
            .map(|r| match r {
                VisibleRow::Group { .. }
                | VisibleRow::Peek { .. }
                | VisibleRow::Queue { .. }
                | VisibleRow::Spacer
                | VisibleRow::QueuesHeader => None,
                VisibleRow::Service { card, .. } => Some(card.name.clone()),
            })
            .collect();
        for (i, want) in expected.iter().enumerate() {
            let mut m = m.clone();
            m.select_index(i);
            let before = m.selected_index();
            grow_peek(&mut m, "s1");
            assert_eq!(
                i <= 1,
                m.selected_index() == before,
                "only the rows at/above the grown peek keep their index (row {i})"
            );
            assert_eq!(
                m.selected_card().map(|c| c.name.clone()),
                *want,
                "row {i} must still resolve to its own card (or none for a group)",
            );
        }
    }

    /// A grouped seed the fixture itself parks **collapsed**: the group stamps land after
    /// `DashboardModel::seed`, so `seed_expanded_groups` saw no groups and the `ViewToggle`
    /// below enters the tree on an empty collapse set. The collapse is therefore the fixture's
    /// own, not a boot default — the board boots flat (ADR-0066 amendment). Boot-in-grouped
    /// lands on the leading header.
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
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial();
        m
    }

    #[test]
    fn boot_selection_lands_on_the_first_group_header_in_grouped_view() {
        // With the groups collapsed the members are hidden, so a boot into grouped view
        // lands on row 0 — the leading group header — not a member. The header is actionable: a
        // group hotkey (`ToggleCollapse`) expands it and reveals its members. (The *default*
        // boot is flat and lands on the first service — `boot_selection_lands_on_the_first_service`.)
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
    fn boot_renders_flat_over_a_namespaced_config() {
        // The *first frame* of a namespaced config — no intent applied, no key pressed — is
        // the flat board (ADR-0066 amendment): one `depth: 0` service row per card, in config
        // order, spelled fully qualified, with no group header anywhere. Over the production boot
        // path (`namespaced_boot` stamps `group` before `seed`) and an adversarial name set: two
        // leaves that collide across namespaces (`lunchbox::refine` / `internal::refine`, which a
        // leaf-only spelling could not tell apart), a bare service between namespaces, and a
        // three-level wide-CJK name.
        let m = namespaced_boot();
        let rows = m.visible_rows();
        assert!(
            rows.iter().all(|row| matches!(
                row,
                VisibleRow::Service {
                    depth: 0,
                    last: true,
                    ..
                }
            )),
            "every boot row is a bare top-level service: {rows:?}"
        );
        assert_eq!(
            service_names(&m),
            [
                "lunchbox::refine",
                "lunchbox::promo",
                "internal::refine",
                "standalone",
                "ops::db::backup::夜間",
            ],
            "config order, fully qualified — the colliding `refine`s are distinguishable",
        );
    }

    #[test]
    fn boot_selection_lands_on_the_first_service() {
        // The boot cursor lands on a **service**, not a group header, so `selected_card()`
        // answers in frame one and every per-service key works without a navigation step.
        let m = namespaced_boot();
        assert_eq!(m.selected_index(), 0);
        assert_eq!(
            m.selected_card().map(|c| c.name.as_str()),
            Some("lunchbox::refine"),
            "boot selects the first config service",
        );
    }

    #[test]
    fn view_toggle_enters_an_expanded_grouped_tree() {
        // One `v` on the boot board gives the grouped tree with **every** group already open
        // — headers *and* their members on screen, including the depth-3 `ops::db::backup` branch
        // — with no `L`, because `seed` seeded `expanded` with every group path the cards imply. A
        // second `v` returns to the flat board, and the selected service is the same one
        // throughout.
        let mut m = namespaced_boot();
        let flat_rows = fold_shape(&m);
        let selected = m.selected_card().map(|c| c.name.clone());
        assert!(selected.is_some(), "boot selects a service");

        m.apply_intent(UiIntent::ViewToggle);
        assert!(!m.is_flat(), "one press enters the grouped tree");
        let labels = row_labels(&m);
        assert_eq!(
            labels,
            vec![
                "[lunchbox]",
                "lunchbox::refine",
                "lunchbox::promo",
                "[internal]",
                "internal::refine",
                "standalone",
                "[ops]",
                "[ops::db]",
                "[ops::db::backup]",
                "ops::db::backup::夜間",
            ],
            "every group opens on the first entry — headers and members both, three levels deep",
        );
        assert!(
            m.visible_rows().iter().all(|row| !matches!(
                row,
                VisibleRow::Group {
                    collapsed: true,
                    ..
                }
            )),
            "no header comes up folded: {labels:?}",
        );
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            selected,
            "the cursor rides its service into the tree",
        );

        m.apply_intent(UiIntent::ViewToggle);
        assert!(m.is_flat(), "a second press returns to the flat board");
        assert_eq!(fold_shape(&m), flat_rows, "…the same flat board it left");
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            selected,
            "…with the same service still selected",
        );
    }

    #[test]
    fn collapse_all_survives_a_view_round_trip() {
        // The operator's own fold outlives a trip out to flat and back — `H` in the grouped
        // tree collapses everything, and a `v` out plus a `v` back finds the board still
        // collapsed, with `expanded` byte-identical across the round trip. The toggle neither
        // reads nor writes the collapse set (the 2026-07-22 invariant), and the boot seed does not
        // come back to re-open what `H` closed.
        let mut m = namespaced_boot();
        m.apply_intent(UiIntent::ViewToggle);
        m.apply_intent(UiIntent::GroupCollapseAll);
        let collapsed = row_labels(&m);
        assert_eq!(
            collapsed,
            vec!["[lunchbox]", "[internal]", "standalone", "[ops]"],
            "`H` folds the tree to its top-level headers plus the bare service",
        );
        let expanded = m.view_state().expanded;
        assert!(expanded.is_empty(), "`H` clears the set: {expanded:?}");

        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            m.view_state().expanded,
            expanded,
            "the flip out to flat neither reads nor writes the collapse set",
        );
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(row_labels(&m), collapsed, "and back is still collapsed");
        assert_eq!(m.view_state().expanded, expanded);
    }

    #[test]
    fn an_empty_collapse_set_renders_every_group_collapsed() {
        // With nothing in the `expanded` set the grouped tree renders every group collapsed —
        // only the group headers (and any top-level un-namespaced row) appear, no grouped member.
        // (The board itself boots flat and pre-expanded, ADR-0066 amendment; this is the empty-set
        // state a fixture or an `H` produces.) Drift 1: there is no synthetic ungrouped bucket; an
        // un-namespaced service is a visible top-level row.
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
        m.cards[2].group = String::new(); // empty group — a top-level row
        m.cards[3].group = "workers.conf".to_string();
        // Grouped view over a post-`seed` group stamp: the collapse set is empty, which is the
        // all-collapsed state this test is about.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial();
        let rows = m.visible_rows();
        match rows.as_slice() {
            [VisibleRow::Group {
                name: "web.conf",
                collapsed: true,
                ..
            }, VisibleRow::Service { card, depth: 0, .. }, VisibleRow::Group {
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
        // fold (an `Added`, not a reconnect reseed — a reseed builds a fresh `UiState`, whose
        // fold is restored separately by `restore_view_state`). Expand web.conf, fold a new
        // service in a new group, and assert web.conf is still expanded with its member visible.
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
                trigger_fields: Vec::new(),
                confined: false,
                group: "new.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                is_poller: false,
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

    /// A realistic grouped board for the fold-state tests: a nested namespace three levels
    /// deep, a unicode/emoji group path with a non-ascii member, an implausibly long path,
    /// and a bare (un-namespaced) top-level service whose collapse key is inert — the shapes
    /// that break a naive name round-trip, not `foo`/`bar`. Parks **grouped and collapsed**:
    /// it stamps `group` after `seed`, so `seed_expanded_groups` saw no groups and the
    /// `ViewToggle` below finds an empty collapse set — the fixture's own choice, not the
    /// (flat) boot default.
    fn folded_fixture() -> DashboardModel {
        let names = [
            ("api", "infra"),
            ("replica-01", "infra::db::replicas"),
            ("wörker", "研究 · агенты 🧪"),
            (
                "nightly",
                "a-very-long-group-path-an-operator-actually-typed::with::three::levels",
            ),
            ("loose", ""),
        ];
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            names
                .iter()
                .map(|(name, _)| CardModel::seed(*name, "manual", false))
                .collect(),
        );
        for (card, (_, group)) in m.cards.iter_mut().zip(names.iter()) {
            card.group = (*group).to_string();
        }
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial();
        m
    }

    /// The board's fold **shape**: one line per visible row, carrying exactly what the fold
    /// decides (which headers are open, which members and peek rows are emitted, at what
    /// depth). Derived from `visible_rows()` on both sides of a parity assertion, so neither
    /// side is a hand-written expectation — and clock-free, so two separately-seeded models
    /// compare equal when their folds agree.
    fn fold_shape(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .iter()
            .map(|row| match row {
                VisibleRow::Group {
                    name,
                    depth,
                    members,
                    collapsed,
                    last,
                } => format!("group {name} d{depth} n{members} collapsed={collapsed} last={last}"),
                VisibleRow::Spacer => "spacer".to_string(),
                VisibleRow::QueuesHeader => "queues".to_string(),
                VisibleRow::Queue {
                    lane,
                    parallelism,
                    held,
                    waiting,
                } => format!(
                    "queue {lane} p{} h{held} w{waiting}",
                    lane_width(*parallelism)
                ),
                VisibleRow::Service { card, depth, last } => {
                    format!("service {} d{depth} last={last}", card.name)
                }
                VisibleRow::Peek { line, depth, .. } => {
                    format!("peek {:?} d{depth}", line.map(|l| l.label.clone()))
                }
            })
            .collect()
    }

    /// Move the selection onto the visible row whose [`fold_shape`] line starts with
    /// `prefix` (`"group <path> d"` / `"service <name> d"`), by real `SelectDown` steps from
    /// the top — so the fold tests drive the board through the same intents the keys do
    /// rather than poking `ui` directly.
    fn select_row(m: &mut DashboardModel, prefix: &str) {
        m.apply_intent(UiIntent::SelectFirst);
        for _ in 0..m.visible_rows().len() {
            if fold_shape(m)[m.selected_index()].starts_with(prefix) {
                return;
            }
            m.apply_intent(UiIntent::SelectDown);
        }
        panic!("no visible row matching {prefix}");
    }

    #[test]
    fn view_state_round_trips_the_fold_across_a_reseed() {
        // Model A does the expanding and peeking by intent; model B is seeded from the same
        // cards and only restores A's `view_state()`. The two boards must then be the same
        // board.
        let mut a = folded_fixture();
        // Expand the nested namespace all the way down (each level is its own key), open the
        // unicode group, and open a peek on a member and on the bare top-level service.
        for path in [
            "infra",
            "infra::db",
            "infra::db::replicas",
            "研究 · агенты 🧪",
        ] {
            select_row(&mut a, &format!("group {path} d"));
            a.apply_intent(UiIntent::ToggleCollapse);
        }
        select_row(&mut a, "service wörker d");
        a.apply_intent(UiIntent::ToggleCollapse); // a service row toggles its peek
        select_row(&mut a, "service loose d");
        a.apply_intent(UiIntent::ToggleCollapse);

        let view = a.view_state();
        assert_eq!(
            view.expanded,
            vec![
                "infra",
                "infra::db",
                "infra::db::replicas",
                "研究 · агенты 🧪"
            ],
            "the expanded set carries full group paths, sorted",
        );
        assert_eq!(view.peeked, vec!["loose", "wörker"]);

        let mut b = folded_fixture();
        assert_ne!(
            fold_shape(&b),
            fold_shape(&a),
            "a fresh fixture parks fully collapsed — the state under test is real"
        );
        b.restore_view_state(&view);
        assert_eq!(
            fold_shape(&b),
            fold_shape(&a),
            "a restored fold renders the same board, unicode paths and peeks included",
        );
        assert_eq!(
            b.view_state(),
            view,
            "and the restored model reports the same state back for the next push"
        );

        // The view flag rides the same blob (2026-07-22 amendment): flip A back to flat, lift
        // the state again, and a *third* fresh model restores into flat view — then toggles back
        // to reproduce the grouped board A built, folds and all.
        a.apply_intent(UiIntent::ViewToggle);
        let flat_view = a.view_state();
        assert_eq!(
            (flat_view.grouped, &flat_view.expanded, &flat_view.peeked),
            (false, &view.expanded, &view.peeked),
            "the flip changes the flag and nothing else",
        );
        let mut c = folded_fixture();
        c.restore_view_state(&flat_view);
        assert!(c.is_flat(), "the third model restores flat, not grouped");
        c.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            fold_shape(&c),
            fold_shape(&b),
            "and grouped again is the board the fold restore already pinned",
        );
    }

    #[test]
    fn restored_unknown_names_are_inert() {
        // A service (or group) the config dropped between attaches is dead weight in
        // the restored set — it can never emit a row, because both sets are lookup-only. The
        // board a restore of "one real name + four ghosts" renders is byte-identical to the
        // board the real name alone renders, and nothing panics on the way.
        let known = ViewState {
            expanded: vec!["infra".into()],
            peeked: Vec::new(),
            grouped: true,
            busy_only: false,
        };
        let with_ghosts = ViewState {
            expanded: vec![
                "infra".into(),
                "deleted.conf".into(),
                "研究 · агенты 🧪::gone".into(),
                "x".repeat(4096),
            ],
            peeked: vec!["a-service-the-config-dropped".into(), "🧪".into()],
            grouped: true,
            busy_only: false,
        };

        let mut expected = folded_fixture();
        expected.restore_view_state(&known);
        let mut ghosted = folded_fixture();
        ghosted.restore_view_state(&with_ghosts);
        assert_eq!(
            fold_shape(&ghosted),
            fold_shape(&expected),
            "unknown names add no row and change no row",
        );
        // They are *stored*, not pruned: if the service comes back, its fold comes back with
        // it (and the daemon never has to validate the blob it holds). The restored state
        // comes back in `BTreeSet` order — the normalization the push dedupe relies on, which
        // an unsorted blob from the wire lands in on the way through.
        let mut sorted = with_ghosts.clone();
        sorted.expanded.sort();
        sorted.peeked.sort();
        assert_eq!(ghosted.view_state(), sorted);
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
        // Grouped view (the boot default is flat — ADR-0066 amendment); reload adds no
        // expansion, which is the point.
        m.apply_intent(UiIntent::ViewToggle);
        m.select_initial();
        m.apply(
            ServiceEvent::Added {
                service: "s2".into(),
                trigger_label: "manual".into(),
                trigger_detail: String::new(),
                trigger_fields: Vec::new(),
                confined: false,
                group: "new.conf".into(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                is_poller: false,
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

    /// The name of every service row of `m`'s current flatten, in order — the sequence the
    /// flat view's "one row per service, config order" property reads.
    fn service_names(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Service { card, .. } => Some(card.name.clone()),
                VisibleRow::Group { .. }
                | VisibleRow::Peek { .. }
                | VisibleRow::Queue { .. }
                | VisibleRow::Spacer
                | VisibleRow::QueuesHeader => None,
            })
            .collect()
    }

    #[test]
    fn view_toggle_round_trips() {
        // The toggle flips the overview both directions, repeatably — and the row set at
        // each step is the one that view owns (grouped: headers; flat: none).
        let mut m = ambiguous_leaves();
        assert!(!m.is_flat(), "the fixture parks grouped");
        let grouped = fold_shape(&m);
        assert!(grouped.iter().any(|line| line.starts_with("group ")));

        m.apply_intent(UiIntent::ViewToggle);
        assert!(m.is_flat());
        let flat = fold_shape(&m);
        assert!(
            !flat.iter().any(|line| line.starts_with("group ")),
            "flat view renders no header: {flat:?}"
        );

        m.apply_intent(UiIntent::ViewToggle);
        assert!(!m.is_flat());
        assert_eq!(fold_shape(&m), grouped, "back to the grouped board");
        // Repeatable: a second flip lands on the same flat board, not a drifted one.
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(fold_shape(&m), flat);
    }

    #[test]
    fn flat_rows_are_every_service_at_top_level_in_config_order() {
        // One row per service, in config order, every one of them top-level (`depth: 0`,
        // which is what makes the layout spell it fully qualified) — including the members of
        // groups that are *collapsed*, since flat view ignores the collapse set entirely.
        let m = {
            let mut m = ambiguous_leaves();
            m.apply_intent(UiIntent::ViewToggle);
            m
        };
        let rows = m.visible_rows();
        assert!(
            rows.iter().all(|row| matches!(
                row,
                VisibleRow::Service {
                    depth: 0,
                    last: true,
                    ..
                }
            )),
            "every flat row is a bare top-level service: {rows:?}"
        );
        assert_eq!(
            service_names(&m),
            [
                "lunchbox::refine",
                "lunchbox::promo",
                "internal::refine",
                "standalone",
                "ops::db::backup::夜間",
            ]
        );
    }

    #[test]
    fn a_peeked_service_keeps_its_peek_rows_in_flat_view() {
        // The third expand level is untouched by the flip — the same peek block,
        // in the same order, still sits directly beneath the service that owns it.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);
        topen(
            &mut m,
            "ops::db::backup::夜間",
            1,
            None,
            "夜間 バックアップ",
        );
        // One run (the vacuum runs inside the nightly backup), so the peek is root + leaf.
        topen(&mut m, "ops::db::backup::夜間", 2, Some(1), "vacuum --full");
        select_row(&mut m, "service ops::db::backup::夜間 d");
        m.apply_intent(UiIntent::ToggleCollapse); // a service row toggles its peek
        let peeks = peek_texts(&m);
        assert_eq!(peeks.len(), 2, "the fixture peek really has lines");

        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(peek_texts(&m), peeks, "the same peek block, flat");
        let rows = m.visible_rows();
        let at = rows
            .iter()
            .position(
                |row| matches!(row, VisibleRow::Service { card, .. } if card.name.ends_with("夜間")),
            )
            .expect("the peeked service's row");
        assert!(
            rows[at + 1..=at + 2]
                .iter()
                .all(|row| matches!(row, VisibleRow::Peek { .. })),
            "the peek rows follow their own service row: {rows:?}"
        );
    }

    #[test]
    fn a_flat_round_trip_restores_the_grouped_view_exactly() {
        // The grouped board after a round trip is the board from before it — same
        // collapse state, same peeks, same row order, same cursor. The toggle neither reads
        // nor writes the collapse set, so there is nothing for it to lose.
        let mut m = nested();
        for path in ["afkd", "afkd::selfdev"] {
            select_row(&mut m, &format!("group {path} d"));
            m.apply_intent(UiIntent::ToggleCollapse);
        }
        select_row(&mut m, "service afkd::selfdev::critic d");
        topen(&mut m, "afkd::selfdev::critic", 1, None, "cargo test");
        m.apply_intent(UiIntent::ToggleCollapse); // peek it
        let (shape, view, selected) = (fold_shape(&m), m.view_state(), m.selected_index());

        m.apply_intent(UiIntent::ViewToggle);
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(fold_shape(&m), shape, "the same rows, in the same order");
        assert_eq!(m.view_state(), view, "the same collapse/peek sets");
        assert_eq!(m.selected_index(), selected, "the cursor came home");
    }

    #[test]
    fn flat_toggle_keeps_the_selected_service() {
        // The card's "decide the selection and prove it", case 1: a selected service survives
        // the flip by name, in both directions — including one whose *leaf* is ambiguous
        // (`internal::refine` vs `lunchbox::refine`), which a leaf-keyed settle would confuse.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);
        select_row(&mut m, "service internal::refine d");

        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(m.selected_card().unwrap().name, "internal::refine");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(m.selected_card().unwrap().name, "internal::refine");
    }

    #[test]
    fn flat_toggle_lands_a_selected_header_on_its_first_member() {
        // Case 2: a group header has no flat counterpart, so the cursor lands on that group's
        // **first member** in config order — the row that sat directly beneath the header.
        let mut m = ambiguous_leaves();
        select_row(&mut m, "group lunchbox d");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(m.selected_card().unwrap().name, "lunchbox::refine");
    }

    #[test]
    fn a_fold_round_trip_returns_the_cursor_to_its_row() {
        // The behaviour the identity storage buys, and the single-vs-bulk asymmetry it makes
        // deliberate: `H`/`L` and `f`/`f` merely reshape the rows under a resting cursor, so
        // they never re-stamp it and the round trip is lossless. `h`/`l` are documented cursor
        // *moves* onto the header, so they do re-stamp — and stay there.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);

        // `H` then `L`: the member is hidden onto its header, then comes back to itself.
        select_row(&mut m, "service ops::db::backup::夜間 d");
        m.apply_intent(UiIntent::GroupCollapseAll);
        assert!(
            m.selected_card().is_none(),
            "H parked the cursor on a header"
        );
        m.apply_intent(UiIntent::GroupExpandAll);
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("ops::db::backup::夜間".to_string()),
            "L returned the cursor to the member H folded away"
        );

        // `v` then `v` from a selected **header**: flat view has no headers, so the cursor
        // shows on the group's first member; coming home it is the header again.
        select_row(&mut m, "group lunchbox d");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("lunchbox::refine".to_string()),
            "flat view lands the header on its first member"
        );
        m.apply_intent(UiIntent::ViewToggle);
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group {
                    name: "lunchbox",
                    ..
                }
            ),
            "…and grouped view gives the header back: {:?}",
            fold_shape(&m)[m.selected_index()]
        );

        // `h` is the contrast: it *moves* the cursor onto the parent header and re-stamps, so
        // a following `l` leaves it there rather than diving back to the member.
        select_row(&mut m, "service lunchbox::refine d");
        m.apply_intent(UiIntent::GroupCollapse);
        m.apply_intent(UiIntent::GroupExpand);
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group {
                    name: "lunchbox",
                    ..
                }
            ),
            "h/l park the cursor on the header: {:?}",
            fold_shape(&m)[m.selected_index()]
        );
    }

    #[test]
    fn returning_to_grouped_falls_back_to_a_visible_ancestor_header() {
        // Case 3: flat view shows services their collapsed groups hide, so coming back the
        // anchored service may have no row. It settles on the nearest **visible ancestor
        // header** (`ops`, three levels up) — and the collapse set is not rewritten to make
        // the service visible instead.
        let mut m = ambiguous_leaves();
        let collapsed = m.view_state();
        m.apply_intent(UiIntent::ViewToggle);
        select_row(&mut m, "service ops::db::backup::夜間 d");

        m.apply_intent(UiIntent::ViewToggle);
        assert!(m.selected_card().is_none(), "the cursor is on a header");
        assert!(
            matches!(
                m.visible_rows().get(m.selected_index()),
                Some(VisibleRow::Group { name: "ops", .. })
            ),
            "the nearest visible ancestor: {:?}",
            fold_shape(&m)
        );
        assert_eq!(m.view_state(), collapsed, "the collapse set is untouched");
    }

    #[test]
    fn a_group_name_needle_surfaces_its_members_in_flat_view() {
        // The card's "decide the filter and say so": `/` keeps matching service **and group**
        // names in flat view — a display toggle must not make a matched card vanish — so a
        // needle that matches only a group name surfaces that group's members, headerless.
        let mut m = grouped(); // group names (`web.conf`) are not name prefixes here
        m.apply_intent(UiIntent::ViewToggle);
        m.apply_intent(UiIntent::FilterBegin);
        for c in "workers".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert_eq!(service_names(&m), ["s3"], "the matched group's member");
        assert!(
            !fold_shape(&m).iter().any(|line| line.starts_with("group ")),
            "still no header in flat view"
        );
    }

    #[test]
    fn a_pascal_case_service_renders_as_authored_and_still_matches_a_lowercase_needle() {
        // The dashboard is the one surface that must keep the **authored** spelling: the run
        // dir, the branch and every registry fold case, but a card names its service as the
        // config wrote it, buckets under the namespace as the config wrote it, and the `/`
        // needle keeps matching case-insensitively across both. Pinned against a PascalCase
        // fixture so the fold cannot quietly reach the display.
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("Afkd::Develop", "manual", false),
                CardModel::seed("Afkd::Discuss", "manual", false),
                CardModel::seed("MÜNCHEN::Bereitstellung", "manual", false),
            ],
        );
        m.cards[0].group = "Afkd".to_string();
        m.cards[1].group = "Afkd".to_string();
        m.cards[2].group = "MÜNCHEN".to_string();
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("Afkd".to_string(), false);
        m.ui.set_collapsed("MÜNCHEN".to_string(), false);
        m.select_initial();

        // The authored spellings, under the authored group headers.
        assert_eq!(
            fold_shape(&m),
            [
                "group Afkd d0 n2 collapsed=false last=true",
                "service Afkd::Develop d1 last=false",
                "service Afkd::Discuss d1 last=true",
                "group MÜNCHEN d0 n1 collapsed=false last=true",
                "service MÜNCHEN::Bereitstellung d1 last=true",
            ]
        );

        // A lowercase needle matches the PascalCase service name…
        type_needle(&mut m, "develop");
        assert_eq!(service_names(&m), ["Afkd::Develop"]);

        // …and a lowercase needle matches the group name, surfacing both its members.
        m.apply_intent(UiIntent::FilterClear);
        type_needle(&mut m, "afkd");
        assert_eq!(service_names(&m), ["Afkd::Develop", "Afkd::Discuss"]);

        // …including a non-ASCII one, which an ASCII-only lowercase would miss.
        m.apply_intent(UiIntent::FilterClear);
        type_needle(&mut m, "münchen");
        assert_eq!(service_names(&m), ["MÜNCHEN::Bereitstellung"]);
    }

    #[test]
    fn group_folds_are_inert_in_flat_view() {
        // Decision: with no header on screen, the four group folds do nothing rather than
        // silently rewriting a collapse set nothing reflects (the `?` legend drops their rows
        // there, so no surface advertises a dead key). Enter/Space is *not* inert: it still
        // toggles the selected service's peek.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll); // a non-trivial set to preserve
        m.apply_intent(UiIntent::ViewToggle);
        let (shape, view) = (fold_shape(&m), m.view_state());
        for intent in [
            UiIntent::GroupCollapse,
            UiIntent::GroupExpand,
            UiIntent::GroupCollapseAll,
            UiIntent::GroupExpandAll,
        ] {
            m.apply_intent(intent.clone());
            assert_eq!(m.view_state(), view, "{intent:?} left the collapse set");
            assert_eq!(fold_shape(&m), shape, "{intent:?} moved a row");
        }
    }

    #[test]
    fn the_view_flag_rides_the_pushed_view_state_beside_the_fold() {
        // The view flag is daemon-held across a reconnect just like the
        // collapse/peek sets it sits beside (ADR-0066 2026-07-22 amendment), and restoring it
        // never clobbers those sets — a client that reconnects into flat view still carries
        // the folds it left, so toggling back to grouped lands on the board it left.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);
        select_row(&mut m, "service lunchbox::promo d");
        m.apply_intent(UiIntent::ToggleCollapse); // a service row toggles its peek
        let (grouped_shape, grouped_view) = (fold_shape(&m), m.view_state());
        assert!(grouped_view.grouped);

        m.apply_intent(UiIntent::ViewToggle);
        let flipped = m.view_state();
        assert_ne!(flipped, grouped_view, "the flip is a pushable change");
        assert!(!flipped.grouped);
        assert_eq!(
            (&flipped.expanded, &flipped.peeked),
            (&grouped_view.expanded, &grouped_view.peeked),
            "and it carries the untouched fold along with it",
        );

        let mut fresh = ambiguous_leaves();
        fresh.restore_view_state(&flipped);
        assert!(fresh.is_flat(), "the re-attached board comes back flat");
        assert_eq!(
            fresh.view_state(),
            flipped,
            "folds and flag both intact for the next push"
        );

        fresh.apply_intent(UiIntent::ViewToggle);
        assert!(
            fresh.view_state().grouped,
            "and the flip back is pushed too"
        );
        assert_eq!(
            fold_shape(&fresh),
            grouped_shape,
            "toggling back lands on the same expanded groups and open peek",
        );
    }

    /// A post-reload config order that a reorder pass can get wrong: the
    /// `afkd` group, then a `lunchbox` group written **between** it and the bare top-level
    /// `printouts`. Its members are deliberately awkward — a wide/emoji name and a long one —
    /// so the ordering pass is exercised on real names rather than `s1`/`s2`.
    const RELOADED_ORDER: [&str; 6] = [
        "afkd::selfdev",
        "afkd::prune_runs",
        "lunchbox::develop",
        "lunchbox::reports_📈_début",
        "lunchbox::print_weekly_résumé_for_every_subscribers",
        "printouts",
    ];

    /// The model **before** that reload: the `lunchbox` include does not exist yet, so the
    /// cards are `afkd`'s two members and the bare `printouts`, in config order. Both groups
    /// are expanded, so a member's position is visible in [`DashboardModel::visible_rows`].
    fn pre_reload_dashboard() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd::selfdev", "interval 30s", false),
                CardModel::seed("afkd::prune_runs", "cron 0 4 * * *", false),
                CardModel::seed("printouts", "manual", false),
            ],
        );
        m.cards[0].group = "afkd".to_string();
        m.cards[1].group = "afkd".to_string();
        // Grouped view, so the reorder is visible as headers over members (the boot default is
        // flat — ADR-0066 amendment); the post-`seed` stamp leaves the collapse set empty, so
        // both groups are expanded explicitly (`lunchbox` before it exists — the reload adds it).
        m.apply_intent(UiIntent::ViewToggle);
        m.ui.set_collapsed("afkd".to_string(), false);
        m.ui.set_collapsed("lunchbox".to_string(), false);
        m.select_initial();
        m
    }

    /// Fold the reload's three `lunchbox` adds — the whole new group — into `m`, exactly as
    /// the `Meta::Reloaded` fold does (which appends them past `printouts`).
    fn add_lunchbox(m: &mut DashboardModel) {
        for service in &RELOADED_ORDER[2..5] {
            m.apply(
                ServiceEvent::Added {
                    service: (*service).into(),
                    trigger_label: "interval 1h".into(),
                    trigger_detail: "interval · every 1h".into(),
                    trigger_fields: Vec::new(),
                    confined: true,
                    group: "lunchbox".into(),
                    icon: String::new(),
                    description: String::new(),
                    queue: String::new(),
                    queue_priority: String::new(),
                    queue_parallelism: None,
                    is_poller: false,
                },
                Instant::now(),
            );
        }
    }

    /// The flattened row sequence as labels — `[group]` for a header, the service name for a
    /// service row — so an ordering assertion reads as the screen does.
    fn row_labels(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .iter()
            .map(|row| match row {
                VisibleRow::Group { name, .. } => format!("[{name}]"),
                VisibleRow::Service { card, .. } => card.name.clone(),
                VisibleRow::Peek { .. } => "<peek>".to_string(),
                VisibleRow::Spacer => "<spacer>".to_string(),
                VisibleRow::QueuesHeader => "<queues>".to_string(),
                VisibleRow::Queue { lane, .. } => format!("<lane {lane}>"),
            })
            .collect()
    }

    #[test]
    fn a_reload_added_service_lands_at_its_config_position() {
        // The `Added` fold appends, so a reload that adds the mid-list `lunchbox`
        // group leaves it past the bare `printouts`; `apply_config_order` puts the whole
        // group back where its first member sits in config order — before `printouts`.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        assert_eq!(
            row_labels(&m).last().map(String::as_str),
            Some("lunchbox::print_weekly_résumé_for_every_subscribers"),
            "the fold appended the added group past the top-level service",
        );

        let order: Vec<String> = RELOADED_ORDER.iter().map(|n| (*n).to_string()).collect();
        m.apply_config_order(&order);

        assert_eq!(
            row_labels(&m),
            vec![
                "[afkd]",
                "afkd::selfdev",
                "afkd::prune_runs",
                "[lunchbox]",
                "lunchbox::develop",
                "lunchbox::reports_📈_début",
                "lunchbox::print_weekly_résumé_for_every_subscribers",
                "printouts",
            ],
            "the reload-added group renders at its config position, not appended",
        );
    }

    #[test]
    fn a_reload_reorder_enumerates_every_service_exactly_once() {
        // The `#` column is gone, the enumeration invariant it exposed is
        // not): after the reorder the flattened rows still enumerate the service set — one
        // row per card, no duplicate, and every group's members contiguous under its header.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        let order: Vec<String> = RELOADED_ORDER.iter().map(|n| (*n).to_string()).collect();
        m.apply_config_order(&order);

        let rows = m.visible_rows();
        let services: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Service { card, .. } => Some(card.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(services.len(), m.cards.len(), "one service row per card");
        let unique: std::collections::HashSet<&str> = services.iter().copied().collect();
        assert_eq!(unique.len(), services.len(), "no service row is duplicated");

        // Each group's member rows form one unbroken run: the row indices of a group's
        // members are consecutive, so nothing was interleaved by the sort.
        for group in ["afkd", "lunchbox"] {
            let idx: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| match row {
                    VisibleRow::Service { card, .. } if card.group == group => Some(i),
                    _ => None,
                })
                .collect();
            assert!(
                idx.windows(2).all(|w| w[1] == w[0] + 1),
                "{group}'s members are contiguous: {idx:?}",
            );
        }
    }

    #[test]
    fn a_reload_reorder_keeps_the_selection_on_its_service() {
        // The cursor follows the *service* across the reorder, not the index — `printouts` is
        // row 3 before the added group lands and row 7 after it.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        grow_peek(&mut m, "afkd::selfdev");
        let printouts = row_labels(&m)
            .iter()
            .position(|l| l == "printouts")
            .expect("printouts renders");
        m.select_index(printouts);

        let order: Vec<String> = RELOADED_ORDER.iter().map(|n| (*n).to_string()).collect();
        m.apply_config_order(&order);

        assert_eq!(
            m.selected_card().map(|c| c.name.as_str()),
            Some("printouts"),
            "the selection stayed on its service across the reorder",
        );
        assert_eq!(
            m.selected_index(),
            12,
            "…at its row shifted by both the reorder and the five open peek rows"
        );
    }

    #[test]
    fn a_reload_reorder_keeps_the_selection_on_its_group_header() {
        // A selected **group header** is re-found by name, so a
        // cursor resting on `[afkd]`'s header does not slide onto the inserted group's.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        m.apply_intent(UiIntent::SelectFirst); // the `[afkd]` header
                                               // Put a group *before* it in config order, so the header genuinely moves.
        let order: Vec<String> = ["printouts"]
            .iter()
            .chain(RELOADED_ORDER[..5].iter())
            .map(|n| (*n).to_string())
            .collect();
        m.apply_config_order(&order);

        let rows = m.visible_rows();
        assert!(
            matches!(
                rows[m.selected_index()],
                VisibleRow::Group { name: "afkd", .. }
            ),
            "the selection stayed on its group header: {:?}",
            row_labels(&m),
        );
        assert_ne!(m.selected_index(), 0, "…which the reorder moved down");
    }

    #[test]
    fn a_card_the_config_no_longer_names_sorts_last() {
        // The documented rule for a card with no config position — an orphan (removed from
        // config but still running, ADR-0028): it cannot be placed among the configured
        // names, so it sorts after them, keeping its relative order. Both the client fold and
        // the daemon's snapshot registry state it the same way (`config_order_rank`).
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        // `printouts` was removed from the config but is still running: it is absent from
        // the order the reload sends.
        let order: Vec<String> = RELOADED_ORDER[..5]
            .iter()
            .map(|n| (*n).to_string())
            .collect();
        m.apply_config_order(&order);

        assert_eq!(
            row_labels(&m).last().map(String::as_str),
            Some("printouts"),
            "the orphan sorts after every configured service",
        );
    }

    #[test]
    fn an_empty_config_order_leaves_the_cards_alone() {
        // A no-change/failed reload (and an older daemon) states no order: the pass is a
        // no-op rather than a sort that would drop every card into the "unnamed" bucket.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        let before = row_labels(&m);
        m.apply_config_order(&[]);
        assert_eq!(row_labels(&m), before);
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
        // The row identity is preserved, so re-growing puts the cursor back on its service.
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
        // `move_selection` and `resolve_selection`).
        let mut m = five();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        assert!(m.visible_rows().is_empty(), "nothing matches the needle");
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
        assert!(m.visible_rows().is_empty());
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
    fn visible_rows_count_group_headers_as_rows() {
        // `visible_rows()` is the selection domain — the flattened tree rows, not the
        // service count (ADR-0066). The `five()` seed stamps one `afkd.conf` group, so it
        // renders one leading header: five services + one header = six rows.
        let mut m = five();
        assert_eq!(m.visible_rows().len(), m.visible_cards().count() + 1);
        assert_eq!(m.visible_rows().len(), 6);
        m.apply_intent(UiIntent::FilterBegin);
        for c in "doc".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        // Two matches under the header → three rows.
        assert_eq!(m.visible_rows().len(), 3);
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
                depth: 0,
                last: true,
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
                depth: 0,
                last: true,
            }, VisibleRow::Service {
                card,
                last: true,
                depth: 1,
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
                depth: 0,
                last: true,
            }, VisibleRow::Service {
                card,
                last: true,
                depth: 1,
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
                depth: 0,
                last: true,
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
        assert!(m.visible_rows().is_empty());
    }

    /// A board carrying **all eight** badges at once, over the names a real config produces:
    /// nested namespaces, a wide-CJK leaf, an emoji/Cyrillic group, a long Swedish service
    /// name, and one bare top-level service. Config order is deliberately neither alphabetical
    /// nor badge-ordered, so a lens that quietly re-sorted the board would be visible. Parks
    /// **grouped**, with every group expanded, because the lens's group behaviour is half of
    /// what it does; a test that wants folds collapses what it needs.
    fn every_badge_board() -> DashboardModel {
        let cards = [
            ("lunchbox::reports_📈_début", "lunchbox", Badge::Idle),
            ("ops::db::backup::夜間", "ops::db::backup", Badge::Busy),
            ("afkd::selfdev::builder", "afkd::selfdev", Badge::Queued),
            ("internal::refine", "internal", Badge::Checking),
            ("printouts", "", Badge::Crashed),
            (
                "lunchbox::print_weekly_résumé_for_every_subscribers",
                "lunchbox",
                Badge::Stopping,
            ),
            (
                "研究 · агенты 🧪::wörker",
                "研究 · агенты 🧪",
                Badge::Starting,
            ),
            ("internal::deploy", "internal", Badge::Stopped),
        ];
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            cards
                .iter()
                .map(|(name, _, _)| CardModel::seed(*name, "Every 1h", false))
                .collect(),
        );
        for (card, (_, group, badge)) in m.cards.iter_mut().zip(cards.iter()) {
            card.group = group.to_string();
            card.badge = *badge;
        }
        m.apply_intent(UiIntent::ViewToggle); // the grouped board
        m.apply_intent(UiIntent::GroupExpandAll);
        m.select_initial();
        m
    }

    /// The names `m` currently shows, in config order — owned, so a snapshot taken before a
    /// toggle can be compared with one taken after it.
    fn visible_names(m: &DashboardModel) -> Vec<String> {
        m.visible_cards().map(|c| c.name.clone()).collect()
    }

    #[test]
    fn the_busy_lens_keeps_only_the_services_running_something_and_the_alarm() {
        // `b` keeps exactly the services with a command **of their own** in flight —
        // `Starting` (its `init`), `Busy` (its run), `Stopping` (its `cleanup`) — **plus**
        // `Crashed`, which is the board's alarm and may never be lensed away. Driven over a
        // board that carries all eight badges at once, so the rule is exercised on every
        // variant in one pass rather than on a chosen pair.
        let mut m = every_badge_board();
        let whole = visible_names(&m);
        assert_eq!(
            whole.len(),
            8,
            "the fixture shows the whole board: {whole:?}"
        );

        m.apply_intent(UiIntent::FilterBusyToggle);
        assert!(m.is_busy_only(), "the lens is on");
        assert_eq!(
            visible_names(&m),
            [
                "ops::db::backup::夜間",                               // Busy
                "printouts",                                           // Crashed
                "lunchbox::print_weekly_résumé_for_every_subscribers", // Stopping
                "研究 · агенты 🧪::wörker",                            // Starting
            ],
            "the lens keeps the four services running something plus the alarm, in config \
             order",
        );
        assert!(
            visible_names(&m).iter().any(|n| n == "printouts"),
            "a Crashed service stays visible: a lens that can hide an alarm is a trap",
        );
        // Its mirror, the two states this lens exists to drop: neither burns a run clock and
        // neither is running anything of the service's own — the builder is parked at its
        // `queue NAME` lane's door promising a turn, not a run, and `refine` is asking its
        // vendor whether there is any work at all. A board of pollers lives in these two, so
        // keeping them is what made the lens separate nothing.
        for (parked, why) in [
            ("afkd::selfdev::builder", "Queued: waiting at a lane's door"),
            ("internal::refine", "Checking: a vendor poll, not its work"),
        ] {
            assert!(
                !visible_names(&m).iter().any(|n| n == parked),
                "{parked} is gone under the lens ({why})",
            );
        }

        m.apply_intent(UiIntent::FilterBusyToggle);
        assert!(!m.is_busy_only(), "a second press clears the lens");
        assert_eq!(
            visible_names(&m),
            whole,
            "and the whole board comes back, in the order it left in",
        );
    }

    #[test]
    fn is_working_names_exactly_the_states_a_command_of_the_services_own_is_in_flight_in() {
        // The lens's single predicate, pinned over **every** `Badge` variant. The
        // **exhaustive `match`** below is the load-bearing construct: a ninth badge would
        // redden production's own `match`es (`label`, `glyph`, …) but neither the `matches!`
        // in the predicate nor a hand-written array here would mention it, so the lens test
        // would pass without ever seeing it — and under a keep-predicate the silent default
        // is the *hidden* side. The `match` stops this file compiling until someone assigns
        // the new variant a side, which is the point.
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
            let want = match badge {
                Badge::Starting | Badge::Busy | Badge::Stopping => true,
                Badge::Idle | Badge::Queued | Badge::Checking | Badge::Stopped | Badge::Crashed => {
                    false
                }
            };
            assert_eq!(
                badge.is_working(),
                want,
                "{badge:?} runs a command of the service's own iff it is Starting, Busy or \
                 Stopping",
            );
        }
        // …and as the lens's *keep*-predicate (the alarm exception included) it parts from
        // `is_alive` both ways round, on four variants — the reason `is_working` is its own
        // function rather than a negation of the header's aliveness tally.
        let part: Vec<Badge> = [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ]
        .into_iter()
        .filter(|b| (b.is_working() || *b == Badge::Crashed) != b.is_alive())
        .collect();
        assert_eq!(
            part,
            [Badge::Idle, Badge::Queued, Badge::Checking, Badge::Crashed],
            "`is_alive` would keep all three of Idle, Queued and Checking — the rows the lens \
             exists to get out of the way — and hide the Crashed alarm",
        );
    }

    #[test]
    fn the_busy_lens_and_the_needle_intersect() {
        // The two axes are independent and a card must satisfy **both**. The needle
        // `lunchbox` matches a group whose two members straddle the lens (`reports` is
        // `Idle`, the promo is `Stopping`), so the intersection is strictly smaller than
        // either axis alone — a fixture where one axis subsumed the other would prove nothing.
        let mut m = every_badge_board();
        type_needle(&mut m, "lunchbox");
        m.apply_intent(UiIntent::FilterConfirm);
        assert_eq!(
            visible_names(&m),
            [
                "lunchbox::reports_📈_début",
                "lunchbox::print_weekly_résumé_for_every_subscribers",
            ],
            "the needle alone keeps both members",
        );
        let needle = m.ui.filter().clone();

        m.apply_intent(UiIntent::FilterBusyToggle);
        assert_eq!(
            visible_names(&m),
            ["lunchbox::print_weekly_résumé_for_every_subscribers"],
            "with the lens on, a card must match the needle *and* be working",
        );
        assert_eq!(
            m.ui.filter(),
            &needle,
            "the lens toggle left the needle exactly as it found it",
        );

        // Esc clears the needle and leaves the lens standing.
        m.apply_intent(UiIntent::FilterClear);
        assert_eq!(m.ui.filter(), &Filter::Off, "the needle is gone");
        assert!(m.is_busy_only(), "and the lens is not");
        assert_eq!(
            visible_names(&m).len(),
            4,
            "so the whole board's four working-or-crashed services are back",
        );
    }

    #[test]
    fn the_busy_lens_force_expands_surviving_groups_and_drops_empty_ones() {
        // Over a **collapsed** grouped board, the lens emits no header for a group with
        // no surviving member, and force-expands the ones that survive so a working member
        // inside a folded group is actually shown — display-only, so clearing the lens gives
        // the folds back. `lunchbox` straddles the lens (an `Idle` `reports` and a `Stopping`
        // promo); `internal` (`Checking` + `Stopped`) and both `afkd` levels (`Queued`) drop
        // out whole; the ops and 研究 groups survive whole.
        let mut m = every_badge_board();
        m.apply_intent(UiIntent::GroupCollapseAll);
        for path in ["lunchbox", "internal", "研究 · агенты 🧪"] {
            assert!(m.ui.is_collapsed(path), "{path} parks collapsed");
        }
        // Collapsed, every group shows a header and no member.
        assert!(
            m.visible_rows().iter().all(
                |row| !matches!(row, VisibleRow::Service { card, .. } if !card.group.is_empty())
            ),
            "the folded board hides every grouped member: {:?}",
            m.visible_rows()
        );

        m.apply_intent(UiIntent::FilterBusyToggle);
        let rows = m.visible_rows();
        let groups: Vec<(&str, usize, bool)> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Group {
                    name,
                    members,
                    collapsed,
                    ..
                } => Some((*name, *members, *collapsed)),
                _ => None,
            })
            .collect();
        assert_eq!(
            groups,
            [
                ("ops", 1, false),
                ("ops::db", 1, false),
                ("ops::db::backup", 1, false),
                ("lunchbox", 1, false),
                ("研究 · агенты 🧪", 1, false),
            ],
            "every surviving group is force-expanded and rolls up only its survivors",
        );
        let services: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Service { card, .. } => Some(card.name.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            services.contains(&"lunchbox::print_weekly_résumé_for_every_subscribers"),
            "the working member inside the folded group is on screen: {services:?}",
        );
        assert!(
            !services.contains(&"lunchbox::reports_📈_début"),
            "its idle group-mate is not: {services:?}",
        );

        // The override is display-only, exactly as a needle's is.
        for path in ["lunchbox", "internal", "研究 · агенты 🧪"] {
            assert!(
                m.ui.is_collapsed(path),
                "the lens did not mutate {path}'s collapse state",
            );
        }
        m.apply_intent(UiIntent::FilterBusyToggle);
        assert!(
            m.visible_rows().iter().all(
                |row| !matches!(row, VisibleRow::Service { card, .. } if !card.group.is_empty())
            ),
            "clearing the lens gives the folds back: {:?}",
            m.visible_rows()
        );
    }

    #[test]
    fn a_group_with_no_surviving_member_emits_no_header_under_the_lens() {
        // The fixture must be a group that **would otherwise have survived**, or the test
        // passes with its own setup deleted, so it re-badges the board's lone `Busy` card
        // `Idle` and watches its whole ancestor chain go with it — not just the leaf group.
        let mut m = every_badge_board();
        for card in &mut m.cards {
            if card.name == "ops::db::backup::夜間" {
                card.badge = Badge::Idle;
            }
        }
        m.apply_intent(UiIntent::FilterBusyToggle);
        let headers: Vec<&str> = m
            .visible_rows()
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Group { name, .. } => Some(*name),
                _ => None,
            })
            .collect();
        for path in ["ops", "ops::db", "ops::db::backup"] {
            assert!(
                !headers.contains(&path),
                "a group with no survivor emits no header, {path} included: {headers:?}",
            );
        }
    }

    #[test]
    fn the_busy_lens_rides_the_pushed_view_state_beside_the_fold() {
        // The lens is daemon-held across a reconnect exactly like the folds
        // and the flat/grouped flag it sits beside, and restoring it clobbers neither. A fresh
        // model — the reconnect reseed — comes back lensed, and a second toggle is itself a
        // pushable change.
        let mut m = every_badge_board();
        select_row(&mut m, "service 研究 · агенты 🧪::wörker d");
        m.apply_intent(UiIntent::ToggleCollapse); // a service row toggles its peek
        let unlensed = m.view_state();
        assert!(!unlensed.busy_only, "the board starts on the whole set");

        m.apply_intent(UiIntent::FilterBusyToggle);
        let lensed = m.view_state();
        assert_ne!(lensed, unlensed, "the lens is a pushable change");
        assert!(lensed.busy_only);
        assert_eq!(
            (&lensed.expanded, &lensed.peeked, lensed.grouped),
            (&unlensed.expanded, &unlensed.peeked, unlensed.grouped),
            "and it carries the untouched fold and view flag along with it",
        );

        let mut fresh = every_badge_board();
        assert!(!fresh.is_busy_only(), "a fresh model boots unlensed");
        fresh.restore_view_state(&lensed);
        assert!(
            fresh.is_busy_only(),
            "the re-attached board comes back lensed"
        );
        assert_eq!(
            fresh.view_state(),
            lensed,
            "lens, folds and flag all intact for the next push",
        );
        assert_eq!(
            visible_names(&fresh).len(),
            4,
            "and it renders the lensed board, not merely the flag",
        );

        fresh.apply_intent(UiIntent::FilterBusyToggle);
        assert!(
            !fresh.view_state().busy_only,
            "and clearing the lens is pushed too",
        );
    }

    #[test]
    fn expand_all_groups_under_the_lens_leaves_no_group_collapsed() {
        // `L` sources its paths from `expanded_rows`, which reads the **needle** axis alone
        // since the column measurement moved off the lens — so `L` under the lens expands the
        // all-quiet groups too, and dropping the lens reveals a fully open tree rather than the
        // half-open one the lensed set used to leave. Deliberate: the lens is display-only
        // everywhere else in the model, so it has no business shaping a persistent write.
        let mut m = every_badge_board();
        m.apply_intent(UiIntent::GroupCollapseAll);
        m.apply_intent(UiIntent::FilterBusyToggle);
        m.apply_intent(UiIntent::GroupExpandAll);

        // Every group path on the board, the ancestors of a deep namespace included. `afkd`,
        // `afkd::selfdev` (its only member is `Queued`) and `internal` (`Checking` + `Stopped`)
        // have no member the lens keeps — they are the ones the old set never reached.
        for path in [
            "lunchbox",
            "ops",
            "ops::db",
            "ops::db::backup",
            "afkd",
            "afkd::selfdev",
            "internal",
            "研究 · агенты 🧪",
        ] {
            assert!(
                !m.ui.is_collapsed(path),
                "`L` under the lens expanded {path} too",
            );
        }

        m.apply_intent(UiIntent::FilterBusyToggle);
        let services: Vec<&str> = m
            .visible_rows()
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Service { card, .. } => Some(card.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            services.len(),
            8,
            "dropping the lens shows a fully open tree, not a half-open one: {services:?}",
        );
    }

    #[test]
    fn quitting_clears_the_needle_and_leaves_the_lens_alone() {
        // `begin_quitting` drops in-progress filter typing (the shell must
        // not route keys into a needle while the daemon drains) but the lens is a pure display
        // choice and survives — so a lensed board that starts quitting stays lensed, showing
        // exactly the services that have not yet settled `Stopped`.
        let mut m = every_badge_board();
        m.apply_intent(UiIntent::FilterBusyToggle);
        type_needle(&mut m, "internal");
        m.begin_quitting(m.started);
        assert_eq!(
            m.ui.filter(),
            &Filter::Off,
            "the needle went with the drain"
        );
        assert!(m.is_busy_only(), "the lens did not");
        // As each thread joins the engine settles its card `Stopped`, and the lens drops it
        // the moment it does — a service still tearing down reads `Stopping` and stays.
        let draining = "lunchbox::print_weekly_résumé_for_every_subscribers";
        assert!(
            visible_names(&m).iter().any(|n| n == draining),
            "a service still draining is on the lensed quitting board",
        );
        for card in &mut m.cards {
            if card.badge == Badge::Stopping {
                card.badge = Badge::Stopped;
            }
        }
        assert!(
            !visible_names(&m).iter().any(|n| n == draining),
            "and drops off the instant it settles Stopped",
        );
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
        assert!(m.selected_index() < m.visible_rows().len());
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

    // ---- ADR-0068 served-log backfill fold (remote log amendment) -------------------

    /// An **already-sanitized** served `run.log` tail — the ring texts the daemon puts on the
    /// wire (it sanitizes on its read), oldest→newest. Adversarial: a narration-tagged line, a
    /// wide/unicode path, a very long line, an empty line, and a killed run's final line.
    fn served_tail() -> Vec<String> {
        vec![
            "[web] cargo build --release".to_string(),
            "🚀 部署 /home/marisa/Projects/afkd/target/release/afkd".to_string(),
            format!("warning: unused variable `{}`", "x".repeat(400)),
            String::new(),
            "[web] cat wedge.fifo".to_string(),
        ]
    }

    /// Fold `tail` into `m`'s `service` ring via [`apply_served_log`](DashboardModel::apply_served_log),
    /// with `busy` on every line and `last` on the final one — the wire client's drain of a served
    /// `Frame::BackfillLog` burst.
    fn serve_tail(m: &mut DashboardModel, service: &str, tail: &[String], busy: bool) {
        let last = tail.len().saturating_sub(1);
        for (i, text) in tail.iter().enumerate() {
            m.apply_served_log(service, stamp(), text.clone(), busy, i == last);
        }
    }

    fn ring_texts(m: &DashboardModel, service: &str) -> Vec<String> {
        card(m, service)
            .log
            .iter()
            .map(|e| e.text.clone())
            .collect()
    }

    #[test]
    fn a_served_log_burst_seeds_the_ring_oldest_to_newest() {
        // The served tail folds into the ring in order, and an unknown service
        // is ignored (like every other fold) rather than faulting.
        let mut m = model();
        let tail = served_tail();
        serve_tail(&mut m, "svc", &tail, false);
        assert_eq!(
            ring_texts(&m, "svc"),
            tail,
            "the served tail seeds the ring in order"
        );

        // A frame for a card we were not seeded with is a no-op.
        m.apply_served_log("ghost", stamp(), "unseen".into(), false, true);
        assert_eq!(
            ring_texts(&m, "svc"),
            tail,
            "an unknown service's served line is ignored"
        );
    }

    #[test]
    fn a_busy_served_tail_then_live_overlap_folds_once() {
        // Serve the tail busy, then replay its last three lines **through the live path's
        // shape** (a fresh `LogLine` with a *different* stamp and a `node`, as the wire fold
        // mints — so only the text can match), then two genuinely new lines. The ring must read
        // exactly `tail ++ new`.
        let mut m = model();
        let tail = served_tail();
        serve_tail(&mut m, "svc", &tail, true);

        let live = |text: &str| LogLine {
            service: "svc".into(),
            stream: LogStream::Stdout,
            stamp: StampTime {
                second: 59,
                millis: 999,
                ..stamp()
            },
            line: text.to_string(),
            node: Some(3),
        };
        let new = ["EOF on wedge.fifo".to_string(), "[web] done".to_string()];
        for text in tail[tail.len() - 3..].iter().chain(new.iter()) {
            m.apply_log(live(text));
        }

        let want: Vec<String> = tail.iter().chain(new.iter()).cloned().collect();
        assert_eq!(
            ring_texts(&m, "svc"),
            want,
            "the replayed overlap folded once — nothing doubled, nothing lost, order kept",
        );
    }

    #[test]
    fn a_not_busy_served_tail_arms_no_seam() {
        // A not-busy service's served
        // `run.log` is final and can never re-stream, so it arms nothing — a live line whose text
        // equals a served one is a *genuine* repeat and is admitted, never swallowed.
        let mut m = model();
        let tail = vec!["[web] hello".to_string(), "[web] bye".to_string()];
        serve_tail(&mut m, "svc", &tail, false);
        m.apply_log(log_line("svc", "[web] hello"));

        assert_eq!(
            ring_texts(&m, "svc"),
            vec!["[web] hello", "[web] bye", "[web] hello"],
            "the not-busy served path arms no guard, so a genuine repeat survives",
        );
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
        m.apply_intent(UiIntent::TreeOpen); // open the run view — it lands on the log pane
        m
    }

    #[test]
    fn o_opens_the_run_view_on_the_log_and_tab_shows_the_tree_pane() {
        // ADR-0076: `o` opens the combined run view on the **log**; `Tab` swaps to
        // the tree. `is_log_view()` means "the log pane is the shown one", and `log_service()`
        // resolves the run service under either focus (the hidden pane still builds).
        let mut m = five(); // selection on row 0 = deploy_stage
        assert!(!m.is_run_view());
        m.apply_intent(UiIntent::TreeOpen);
        assert!(m.is_run_view());
        assert!(m.is_log_view(), "the log pane is the one shown");
        assert_eq!(m.ui.view().log_service(), Some("deploy_stage"));
        m.apply_intent(UiIntent::RunFocusToggle);
        assert!(!m.is_log_view(), "Tab shows the tree pane");
        assert_eq!(m.ui.view().tree_service(), Some("deploy_stage"));
        // Leaving the run view returns whole to the list.
        m.apply_intent(UiIntent::TreeExit);
        assert!(!m.is_run_view());
    }

    #[test]
    fn esc_exits_the_run_view() {
        let mut m = five();
        m.apply_intent(UiIntent::TreeOpen);
        assert!(m.is_run_view());
        m.apply_intent(UiIntent::TreeExit);
        assert!(!m.is_run_view());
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
        m.apply_intent(UiIntent::TreeOpen); // view deploy_stage's run view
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
        // Not in the run view: scroll/follow intents do nothing (no panic, no state) — their
        // guards read the pane-focus `is_log()`, false in the list.
        let before = m.ui.log_scroll().clone();
        m.apply_intent(UiIntent::LogScrollUp);
        m.apply_intent(UiIntent::LogFollowToggle);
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
    fn folds_stamp_activity_only_while_a_run_is_in_flight() {
        // ADR-0030 as amended: the list `Activity` anchor is the age of a service's last output
        // **from a run**. So the `apply_log`/`apply_trace` folds stamp it only while a run is
        // in flight (`in_flight_since.is_some()`) — the client twin of the daemon's own
        // `run_started_at` gate on its broadcast sinks. Output outside a run is real (the boot
        // lifecycle's sandbox narration, `init`/`cleanup`), and it still reaches the ring and
        // the tree; it just is not a run, so it must not re-anchor the column.
        use afkd_engine::trace::{NodeKind, NodeStatus};
        let mut m = five();

        // --- Not in flight: the boot lifecycle's own narration, on both fold paths. ---
        // A seeded-from-the-wire card holds the daemon's disk-derived age (here ~8h, a `daily`
        // service that ran last night and has not run since the restart).
        let seeded = Instant::now() - Duration::from_secs(8 * 3600 + 28 * 60);
        m.seed_activity("poll_inbox", Some(seeded));
        assert!(
            card(&m, "deploy_stage").last_activity_at.is_none(),
            "a bare seeded card is never active"
        );

        // The exact shape a boot sandbox enter/leave takes: the `[sbox]` narration line, and
        // the `Sandbox` node the lifecycle opens and closes under id 1.
        m.apply_log(log_line("poll_inbox", "[sbox] enter lunchbox::sandbox"));
        topen_kind(&mut m, "poll_inbox", 1, None, NodeKind::Sandbox, "sbox");
        tclose(&mut m, "poll_inbox", 1, NodeStatus::Ok);
        m.apply_log(log_line("poll_inbox", "[sbox] leave lunchbox::sandbox"));
        assert_eq!(
            card(&m, "poll_inbox").last_activity_at,
            Some(seeded),
            "boot narration leaves the seeded age untouched — it is not a run",
        );
        assert!(
            !card(&m, "poll_inbox").log.is_empty() && !card(&m, "poll_inbox").trace.is_empty(),
            "the narration still lands in the ring and the tree; only the anchor is gated",
        );

        // The same narration on a never-seeded card leaves it blank, not `0s`.
        m.apply_log(log_line("deploy_stage", "[sbox] enter afkd::sandbox"));
        topen_kind(&mut m, "deploy_stage", 1, None, NodeKind::Sandbox, "sbox");
        assert!(
            card(&m, "deploy_stage").last_activity_at.is_none(),
            "a service whose only output is boot narration reads blank, not the boot age",
        );

        // --- In flight: the same two folds stamp. ---
        m.apply(
            ServiceEvent::RunStarted {
                service: "poll_inbox".into(),
            },
            Instant::now(),
        );
        m.apply_log(log_line("poll_inbox", "🚀 部署 build --release"));
        let after_log = card(&m, "poll_inbox").last_activity_at;
        assert!(
            after_log.is_some_and(|at| at > seeded),
            "an in-run log line moves the anchor to now",
        );

        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        topen(
            &mut m,
            "deploy_stage",
            2,
            None,
            "set -e; \\\n    git pull --ff-only",
        );
        assert!(
            card(&m, "deploy_stage").last_activity_at.is_some(),
            "an in-run trace event stamps the anchor — the structural sibling path",
        );

        // An unknown service is ignored by the trace fold too (no panic, no stray stamp).
        tclose(&mut m, "ghost", 1, NodeStatus::Ok);
    }

    #[test]
    fn apply_replayed_trace_grows_the_tree_without_stamping_activity() {
        // The remote backfill's fold (ADR-0068 decision 5's remote amendment): the daemon serves
        // a TCP client its persisted run tree, which is **history** — minutes old — not output
        // now. The tree must grow exactly as the live fold grows it, while the list `Activity`
        // anchor keeps the value the attach snapshot seeded from the daemon's own last-emit
        // stamp; stamping it would make every remote card read `0s` on attach and tick up from
        // the attach instant.
        let mut m = five();
        let seeded = Instant::now() - Duration::from_secs(1312);
        m.seed_activity("deploy_stage", Some(seeded));

        // A replayed subtree: an ancestor and the child that hangs off it, as the wire serves
        // them, plus the close that settles the child.
        m.apply_replayed_trace(
            "deploy_stage",
            afkd_engine::trace::TraceEvent::Opened {
                node: afkd_engine::trace::TraceNode {
                    id: 1,
                    parent: None,
                    kind: afkd_engine::trace::NodeKind::Workflow,
                    label: "🚀 部署 selfdev".into(),
                    detail: String::new(),
                },
                at: tstamp(),
            },
        );
        m.apply_replayed_trace(
            "deploy_stage",
            afkd_engine::trace::TraceEvent::Opened {
                node: afkd_engine::trace::TraceNode {
                    id: 2,
                    parent: Some(1),
                    kind: afkd_engine::trace::NodeKind::Cmd,
                    label: "set -e; \\\n    git pull --ff-only".into(),
                    detail: String::new(),
                },
                at: tstamp(),
            },
        );
        m.apply_replayed_trace(
            "deploy_stage",
            afkd_engine::trace::TraceEvent::Closed {
                id: 2,
                status: afkd_engine::trace::NodeStatus::Ok,
                elapsed_ms: 120,
                out: Some(afkd_engine::trace::OutSize::Lines(0)),
                cost: None,
                turns: None,
                tokens: None,
            },
        );

        let replayed = card(&m, "deploy_stage");
        assert_eq!(
            replayed.trace.roots(),
            vec![1],
            "the replayed root is folded"
        );
        assert_eq!(
            replayed.trace.get(2).expect("the replayed child").parent,
            Some(1),
            "the replayed child hangs off its replayed ancestor",
        );
        assert_eq!(
            replayed.trace.get(2).expect("the replayed child").status,
            crate::tracetree::NodeStatus::Ok,
            "a replayed `Closed` settles the node, exactly as the live fold does",
        );
        assert_eq!(
            replayed.last_activity_at,
            Some(seeded),
            "replayed history must not restamp the activity anchor",
        );

        // The live fold, by contrast, does stamp — the two differ only there. (Live output is
        // output *from a run*, so put a run in flight first, as production does before any
        // step speaks.)
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        topen(&mut m, "deploy_stage", 3, Some(1), "cat wedge.fifo");
        assert_ne!(
            card(&m, "deploy_stage").last_activity_at,
            Some(seeded),
            "a live event still stamps the anchor",
        );
    }

    #[test]
    fn begin_quitting_sets_the_flag_and_is_idempotent() {
        // `q` enters quitting mode (ADR-0026); a second `q` is a no-op here — the force
        // path is the confirm modal's `y`, not a distinct key. The stored badges are
        // untouched — the quit frame reads them, it never folds a distinct quit state
        // into a card.
        let mut m = five();
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert!(!m.is_quitting());
        m.begin_quitting(m.started);
        assert!(m.is_quitting());
        assert_eq!(m.run_state, RunState::Quitting { since: m.started });
        // Idempotent — and **first write wins** on the stamp: a second call (a live
        // `Meta::Quitting` landing after a snapshot already seeded the drain) must not
        // rewind the drain's age to zero.
        m.begin_quitting(m.started + Duration::from_secs(90));
        assert!(m.is_quitting());
        assert_eq!(
            m.run_state,
            RunState::Quitting { since: m.started },
            "a second begin_quitting keeps the original drain stamp"
        );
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
        assert!(matches!(m.run_state, RunState::Quitting { .. }));
        assert!(m.is_quitting());

        // A second QuitRequested is idempotent (via begin_quitting's idempotence).
        m.apply(
            ServiceEvent::QuitRequested {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert!(matches!(m.run_state, RunState::Quitting { .. }));
        assert!(m.is_quitting());
    }

    #[test]
    fn quitting_returns_to_the_list_view_so_the_drain_frame_shows() {
        // If `q` is pressed inside the run view, quitting drops back to the list so the
        // ADR-0026 drain-progress frame is visible.
        let mut m = five();
        m.apply_intent(UiIntent::TreeOpen); // open a service's run view
        assert!(m.is_run_view());
        m.begin_quitting(m.started);
        assert!(!m.is_run_view(), "quitting returns to the list view");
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
        m.begin_quitting(m.started);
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
    fn in_flight_count_counts_every_busy_card() {
        // The drain count folds *every* busy (in-flight) service, not just the first —
        // the work a forced shutdown would interrupt.
        let mut m = five();
        m.apply(
            ServiceEvent::RunStarted {
                service: "poll_inbox".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            Instant::now(),
        );
        assert_eq!(m.in_flight_count(), 2);
    }

    #[test]
    fn stopping_with_live_run_counts_as_in_flight() {
        // A service stopped mid-run wears `Badge::Stopping` but keeps its `in_flight_since`
        // stamp — a forced shutdown would still interrupt its running agent, so it counts.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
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
    }

    #[test]
    fn stopping_without_a_run_does_not_count() {
        // An idle/armed service stopped without ever running also passes through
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
    }

    #[test]
    fn is_executing_means_running_service_code_not_merely_alive() {
        // The icon-size predicate (`card_icon` grows the default diamond while this holds):
        // large means service code is running now (init/run/cleanup), never just a non-terminal
        // badge. Walk every state and pin the activity axis the icon draws from.

        // `Starting` — its `init` executes — is large without any run clock yet.
        let mut c = CardModel::seed("svc", "manual", false);
        assert_eq!(c.badge, Badge::Starting);
        assert!(c.in_flight_since.is_none());
        assert!(c.is_executing(), "Starting: init executes ⇒ large");

        // The terminal / parked states never execute service code — including the poller's
        // two pre-run states, which are awake and waiting on something remote but run no
        // body of their own.
        for badge in [
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            c.badge = badge;
            c.in_flight_since = None;
            assert!(!c.is_executing(), "{badge:?} ⇒ small");
        }

        // A live run executes: `in_flight_since.is_some()` carries it (byte-identical to
        // `liveness_cell`'s in-flight notion, which gates its leaf-freeze).
        c.badge = Badge::Busy;
        c.in_flight_since = Some(Instant::now());
        assert!(c.is_executing(), "Busy + live run ⇒ large");

        // Drain executes throughout, symmetric with Starting: Stopping mid-run (live marker)
        // and a settling Stopping whose run already cleared both run cleanup ⇒ large.
        c.badge = Badge::Stopping;
        assert!(c.is_executing(), "Stopping + live run ⇒ large");
        c.in_flight_since = None;
        assert!(
            c.is_executing(),
            "settling Stopping: cleanup executes ⇒ large"
        );
    }

    #[test]
    fn stopping_stays_executing_through_the_whole_drain() {
        // Drive a real drain from folded events — the "wedged Stopping shows large the whole
        // time" proof. `RunStarted → Stopping → RunOk` is the sequence a control `Stop` lands
        // mid-run: the run settles (`in_flight_since` cleared) while the badge stays
        // `Stopping` (its `Paused` confirmation hasn't arrived yet). `is_executing()` — hence the
        // large icon — must hold across *every* step, including after the run clears.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Busy);
        assert!(card(&m, "svc").is_executing(), "Busy + live run ⇒ large");

        m.apply(
            ServiceEvent::Stopping {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        assert!(card(&m, "svc").in_flight_since.is_some());
        assert!(card(&m, "svc").is_executing(), "Stopping mid-run ⇒ large");

        m.apply(
            ServiceEvent::RunOk {
                service: "svc".into(),
                elapsed: Duration::from_secs(1),
            },
            Instant::now(),
        );
        // The run cleared but the drain is still going: badge stays `Stopping`, marker gone.
        assert_eq!(card(&m, "svc").badge, Badge::Stopping);
        assert!(card(&m, "svc").in_flight_since.is_none());
        assert!(
            card(&m, "svc").is_executing(),
            "settling Stopping after the run clears ⇒ still large"
        );
    }

    #[test]
    fn busy_always_carries_the_in_flight_marker() {
        // The chosen predicate would render a hypothetical `Busy`-without-`in_flight_since`
        // small, but that state is unreachable: `RunStarted` is the sole `Busy` writer and
        // sets both together. Lock the invariant so a future `Busy` writer can't silently go
        // small.
        let mut m = model();
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert_eq!(c.badge, Badge::Busy);
        assert!(
            c.in_flight_since.is_some(),
            "RunStarted sets in_flight_since with Busy",
        );
        assert!(c.is_executing());
    }

    #[test]
    fn stopping_badge_always_settles_to_stopped() {
        // The TUI half of the strand fix, and the optimistic transitional flow of
        // ADR-0026: the optimistic `Stopping` badge (applied the instant a Stop control
        // is sent) is cleared ONLY by `Paused { paused: true }`.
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

    /// A model holding one card under the real namespaced name the strand was reported
    /// against (`lunchbox::develop`), seeded at `at` so the timing anchors are known.
    fn no_op_model(at: Instant) -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            at,
            vec![CardModel::seed("lunchbox::develop", "interval 30s", false)],
        )
    }

    #[test]
    fn control_refused_reverts_the_optimistic_edge_and_flashes() {
        // ADR-0026 (2026-10-07): a quitting daemon refuses `[s]` on a service its quit has
        // already stopped. No settle event is coming, so the optimistic `Starting` badge is
        // taken back to the stopped card the press found, and the daemon's reason flashes.
        let stopped_at = Instant::now();
        let mut m = no_op_model(stopped_at);
        m.apply(
            ServiceEvent::Paused {
                service: "lunchbox::develop".into(),
                paused: true,
            },
            stopped_at,
        );
        m.begin_quitting(stopped_at);
        let before = card(&m, "lunchbox::develop").clone();
        assert_eq!(before.badge, Badge::Stopped);

        let pressed_at = stopped_at + Duration::from_secs(95);
        m.apply(
            ServiceEvent::Starting {
                service: "lunchbox::develop".into(),
            },
            pressed_at,
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Starting);
        m.apply(
            ServiceEvent::ControlRefused {
                service: "lunchbox::develop".into(),
                message: "The daemon is shutting down".into(),
            },
            pressed_at + Duration::from_millis(4),
        );
        let after = card(&m, "lunchbox::develop");
        assert_eq!(
            after.badge,
            Badge::Stopped,
            "the pre-press state is restored"
        );
        assert_eq!(after.state_entered_at, before.state_entered_at);
        assert_eq!(after.started_at, before.started_at);
        assert_eq!(
            m.flash_message(pressed_at + Duration::from_millis(4))
                .as_deref(),
            Some("✕ The daemon is shutting down"),
        );
        assert!(m.is_quitting(), "the refusal leaves the drain as it was");
    }

    #[test]
    fn a_no_op_reverts_the_optimistic_starting_badge() {
        // The general strand fix: `[s]` mints `Starting` optimistically, and a daemon that
        // no-op'd the `Start` sends no event at all — so without the revert the card ticks
        // `Starting` forever (11m 21s against a daemon reading `crashed`, as reported).
        // The `ControlNoOp` frame puts the card back where the press found it.
        let crashed_at = Instant::now();
        let mut m = no_op_model(crashed_at);
        m.apply(
            ServiceEvent::Crashed {
                service: "lunchbox::develop".into(),
                reason: "on_start faulted: test -f ready".into(),
                poisoned: false,
            },
            crashed_at,
        );
        let before = card(&m, "lunchbox::develop").clone();
        assert_eq!(before.badge, Badge::Crashed);

        // The keypress lands eleven minutes later, so a revert that re-`enter`ed the badge
        // (rather than restoring it) would be caught by the anchors below.
        let pressed_at = crashed_at + Duration::from_secs(681);
        m.apply(
            ServiceEvent::Starting {
                service: "lunchbox::develop".into(),
            },
            pressed_at,
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Starting);

        m.apply(
            ServiceEvent::ControlNoOp {
                service: "lunchbox::develop".into(),
            },
            pressed_at + Duration::from_millis(3),
        );
        let after = card(&m, "lunchbox::develop");
        assert_eq!(
            after.badge,
            Badge::Crashed,
            "the pre-press state is restored"
        );
        assert_eq!(
            after.state_entered_at, before.state_entered_at,
            "a restore, not a fresh enter: duration-in-state resumes from the crash",
        );
        assert_eq!(
            after.started_at, before.started_at,
            "the `Started` row must not claim a restart that never happened",
        );
        // …and the status line says why the row flickered back: the restored badge, the one
        // fact the `{ service }` frame leaves the reducer.
        assert_eq!(
            m.flash_message(pressed_at + Duration::from_millis(3))
                .as_deref(),
            Some("✕ lunchbox::develop is already crashed"),
        );
    }

    #[test]
    fn a_no_op_reverts_the_optimistic_stopping_badge() {
        // The `[x]`/`[r]` mirror, from a parked `Idle` card carrying a live `Next`
        // countdown — the deadline `enter` clears is restored too, so a command that did
        // nothing costs the card nothing.
        let armed_at = Instant::now();
        let mut m = no_op_model(armed_at);
        m.apply(
            ServiceEvent::Armed {
                service: "lunchbox::develop".into(),
            },
            armed_at,
        );
        let next = armed_at + Duration::from_secs(30);
        m.stamp_next_run("lunchbox::develop", Some(next));
        let before = card(&m, "lunchbox::develop").clone();
        assert_eq!(before.badge, Badge::Idle);

        let pressed_at = armed_at + Duration::from_secs(7);
        m.apply(
            ServiceEvent::Stopping {
                service: "lunchbox::develop".into(),
            },
            pressed_at,
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Stopping);
        assert_eq!(card(&m, "lunchbox::develop").next_run_at, None);

        m.apply(
            ServiceEvent::ControlNoOp {
                service: "lunchbox::develop".into(),
            },
            pressed_at + Duration::from_millis(3),
        );
        let after = card(&m, "lunchbox::develop");
        assert_eq!(after.badge, Badge::Idle);
        assert_eq!(after.state_entered_at, before.state_entered_at);
        assert_eq!(
            after.next_run_at,
            Some(next),
            "the `Next` countdown survives a command that did nothing",
        );
        assert_eq!(
            m.flash_message(pressed_at + Duration::from_millis(3))
                .as_deref(),
            Some("✕ lunchbox::develop is already idle"),
        );
    }

    #[test]
    fn a_no_op_that_arrives_after_a_real_edge_does_not_revert() {
        // The two seams are independent — the reporter broadcast and the per-client outcome
        // frame — so a `Stop` the engine settles with `service_paused(true)` may be followed
        // by the `ControlNoOp` for the same command. The real edge won: the late frame is
        // inert and must not drag the card back to `Idle`.
        let at = Instant::now();
        let mut m = no_op_model(at);
        m.apply(
            ServiceEvent::Armed {
                service: "lunchbox::develop".into(),
            },
            at,
        );
        m.apply(
            ServiceEvent::Stopping {
                service: "lunchbox::develop".into(),
            },
            at + Duration::from_secs(1),
        );
        m.apply(
            ServiceEvent::Paused {
                service: "lunchbox::develop".into(),
                paused: true,
            },
            at + Duration::from_secs(2),
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Stopped);

        m.apply(
            ServiceEvent::ControlNoOp {
                service: "lunchbox::develop".into(),
            },
            at + Duration::from_secs(3),
        );
        assert_eq!(
            card(&m, "lunchbox::develop").badge,
            Badge::Stopped,
            "a settled card keeps the daemon's truth",
        );
        // The stop *did* happen, so the inert frame posts no refusal claiming otherwise.
        assert_eq!(m.flash_message(at + Duration::from_secs(3)), None);
    }

    #[test]
    fn a_no_op_with_no_pending_edge_is_inert() {
        // A `Restart` on a stopped/crashed card mints no optimistic edge, and an unknown
        // service names no card at all: neither may move anything.
        let at = Instant::now();
        let mut m = no_op_model(at);
        m.apply(
            ServiceEvent::Armed {
                service: "lunchbox::develop".into(),
            },
            at,
        );
        let before = card(&m, "lunchbox::develop").clone();
        m.apply(
            ServiceEvent::ControlNoOp {
                service: "lunchbox::staging".into(),
            },
            at + Duration::from_secs(1),
        );
        assert_eq!(
            m.flash_message(at + Duration::from_secs(1)),
            None,
            "an unknown service names no card, so nothing is said about it"
        );
        m.apply(
            ServiceEvent::ControlNoOp {
                service: "lunchbox::develop".into(),
            },
            at + Duration::from_secs(1),
        );
        let after = card(&m, "lunchbox::develop");
        assert_eq!(after.badge, before.badge);
        assert_eq!(after.state_entered_at, before.state_entered_at);
        // With no edge there is no badge to name: the line says the daemon found nothing to
        // do, stamped at the frame's instant.
        assert_eq!(
            m.flash_message(at + Duration::from_secs(1)).as_deref(),
            Some("✕ lunchbox::develop has nothing to do"),
        );
    }

    #[test]
    fn a_no_op_with_no_pending_edge_leaves_a_ran_or_forced_card_untouched() {
        // The dashboard half of ADR-0079 §2a: `fire`/`force` now earn a `Meta::ControlNoOp`
        // of their own, so the frame can land on a card the operator reached with `[t]` or
        // the force confirm. Neither mints an optimistic edge, so neither has anything to
        // revert — and this asserts the *whole* card, not only its badge: `CardModel` has no
        // `PartialEq`, so the `{:?}` renderings are compared, which covers every field
        // including the private `optimistic`.
        let at = Instant::now();
        for badge in [Badge::Busy, Badge::Stopping] {
            let mut m = no_op_model(at);
            let event = match badge {
                Badge::Busy => ServiceEvent::RunStarted {
                    service: "lunchbox::develop".into(),
                },
                _ => ServiceEvent::Draining {
                    service: "lunchbox::develop".into(),
                },
            };
            m.apply(event, at);
            let before = format!("{:?}", card(&m, "lunchbox::develop"));
            assert_eq!(card(&m, "lunchbox::develop").badge, badge);
            m.apply(
                ServiceEvent::ControlNoOp {
                    service: "lunchbox::develop".into(),
                },
                at + Duration::from_secs(4),
            );
            assert_eq!(
                format!("{:?}", card(&m, "lunchbox::develop")),
                before,
                "the {badge:?} card moved under a no-op it has no edge for"
            );
        }
        // Non-vacuity: the same fixture *does* move when the event carries real news, so
        // the equality above is not passing on an inert model.
        let mut m = no_op_model(at);
        let before = format!("{:?}", card(&m, "lunchbox::develop"));
        m.apply(
            ServiceEvent::Draining {
                service: "lunchbox::develop".into(),
            },
            at,
        );
        assert_ne!(format!("{:?}", card(&m, "lunchbox::develop")), before);
    }

    #[test]
    fn a_no_op_reverts_whichever_edge_is_pending_and_the_settle_heals_it() {
        // The cross-verb revert the widened ack set is accepted against (ADR-0079 §2a) —
        // reproduced here with **today's three edge-minting verbs and no widening at all**,
        // which is the point: it is a pre-existing property of a frame that carries no verb,
        // not something `fire`/`force` introduce.
        //
        // `x` mints a `Stopping` edge; the daemon's `paused(true)` settles the badge to
        // `Stopped` while that edge is still pending; `s` is now offered, and overwrites the
        // pending edge with a `Starting` one. The stop's late `ControlNoOp` then reverts the
        // **start**'s edge.
        let at = Instant::now();
        let mut m = no_op_model(at);
        let svc = || "lunchbox::develop".to_string();
        m.apply(ServiceEvent::Armed { service: svc() }, at);
        m.apply(
            ServiceEvent::Stopping { service: svc() },
            at + Duration::from_secs(1),
        );
        m.apply(
            ServiceEvent::Paused {
                service: svc(),
                paused: true,
            },
            at + Duration::from_secs(2),
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Stopped);
        m.apply(
            ServiceEvent::Starting { service: svc() },
            at + Duration::from_secs(3),
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Starting);
        m.apply(
            ServiceEvent::ControlNoOp { service: svc() },
            at + Duration::from_secs(4),
        );
        assert_eq!(
            card(&m, "lunchbox::develop").badge,
            Badge::Stopped,
            "the stop's late no-op took the start's optimistic badge back",
        );
        // …and it is self-healing, which is the reason it is tolerated: the other command's
        // own settle edges put the card where it really is, with no user action.
        m.apply(
            ServiceEvent::Paused {
                service: svc(),
                paused: false,
            },
            at + Duration::from_secs(5),
        );
        m.apply(
            ServiceEvent::Armed { service: svc() },
            at + Duration::from_secs(6),
        );
        assert_eq!(card(&m, "lunchbox::develop").badge, Badge::Idle);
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
        m.begin_quitting(m.started);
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
            ServiceEvent::RunOk {
                service: "ghost".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        // The known card is untouched; no panic on the unknown one.
        assert_eq!(card(&m, "svc").runs, 0);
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
        assert!(m.visible_rows().is_empty());
        m.apply_intent(UiIntent::InfoToggle);
        assert!(
            !m.is_info_view(),
            "info toggle is a no-op with nothing selected"
        );
    }

    #[test]
    fn info_and_run_views_are_independent() {
        // Opening the info view does not enter the run view, and vice-versa; the two
        // view states are mutually exclusive (the second open replaces the first).
        let mut m = five();
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view() && !m.is_run_view());
        // Exit info, then open the run view: info is gone.
        m.apply_intent(UiIntent::InfoExit);
        m.apply_intent(UiIntent::TreeOpen);
        assert!(m.is_run_view() && !m.is_info_view());
    }

    #[test]
    fn quitting_drops_the_info_view() {
        // `begin_quitting` forces the list view, so an open info view is dropped onto the
        // ADR-0026 drain frame (the existing reset covers the new variant).
        let mut m = five();
        m.apply_intent(UiIntent::InfoToggle);
        assert!(m.is_info_view());
        m.begin_quitting(m.started);
        assert!(!m.is_info_view(), "quitting returns to the list view");
        assert!(m.is_quitting());
    }

    #[test]
    fn busy_total_accumulates_completed_run_durations() {
        let mut m = model();
        let t = Instant::now();
        // First run: 50ms.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "svc".into(),
                elapsed: Duration::from_millis(50),
            },
            t + Duration::from_millis(50),
        );
        assert_eq!(card(&m, "svc").busy_total, Duration::from_millis(50));
        // Second run: +30ms (a failed run still counts its wall time).
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t + Duration::from_millis(100),
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "svc".into(),
                reason: "boom".into(),
                elapsed: Duration::from_millis(30),
            },
            t + Duration::from_millis(130),
        );
        assert_eq!(card(&m, "svc").busy_total, Duration::from_millis(80));
        // An in-flight (not-yet-completed) run does not count toward the total.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t + Duration::from_millis(200),
        );
        assert_eq!(
            card(&m, "svc").busy_total,
            Duration::from_millis(80),
            "in-flight time is excluded until the run completes"
        );
    }

    #[test]
    fn last_error_is_set_by_run_failed_and_errored_and_none_before() {
        let mut m = model();
        assert_eq!(card(&m, "svc").last_error, None);
        m.apply(
            ServiceEvent::RunFailed {
                service: "svc".into(),
                reason: "run boom".into(),
                elapsed: Duration::ZERO,
            },
            Instant::now(),
        );
        assert_eq!(card(&m, "svc").last_error.as_deref(), Some("run boom"));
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

    // ---- ADR-0034 info-view timing: started_at / state_entered_at / last_run ----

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
            ServiceEvent::RunStarted {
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
            ServiceEvent::RunOk {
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
    fn seed_fills_a_missing_state_anchor_but_keeps_a_back_dated_one() {
        // `DashboardModel::seed` is the *fallback* layer for the state anchor, not its
        // authority: a caller that already resolved a truer one — `top::seed_from_snapshot`
        // back-dating from the snapshot's `state_ms`, so a service draining since long before
        // the attach keeps its real dwell — keeps it, while a plain card still lands on the
        // attach instant (the ADR-0034 invariant: a card in a model always has the anchor).
        let started = Instant::now();
        let entered = started - Duration::from_secs(6_780); // 1h 53m before the attach
        let mut back_dated = CardModel::seed("drained", "interval 30s", false);
        back_dated.state_entered_at = Some(entered);
        let m = DashboardModel::seed(
            "afkd.conf",
            started,
            vec![CardModel::seed("plain", "interval 30s", false), back_dated],
        );
        assert_eq!(
            card(&m, "plain").state_entered_at,
            Some(started),
            "an unresolved anchor is filled with the attach instant"
        );
        assert_eq!(
            card(&m, "drained").state_entered_at,
            Some(entered),
            "a back-dated anchor survives the seed"
        );
        // Both cards' launch anchor is stamped unconditionally, as before.
        assert!(m.cards.iter().all(|c| c.started_at == Some(started)));
    }

    #[test]
    fn a_live_transition_re_stamps_a_back_dated_state_anchor() {
        // Back-dating is an *attach-time* seed, not a lock. Once the client is attached,
        // a real transition stamps the anchor at the event instant as it always has — so a
        // long-`Stopping` service that finally settles reads its new dwell from the settle,
        // not from the stale pre-attach anchor.
        let started = Instant::now();
        let mut back_dated = CardModel::seed("svc", "interval 30s", false);
        back_dated.state_entered_at = Some(started - Duration::from_secs(6_780));
        let mut m = DashboardModel::seed("afkd.conf", started, vec![back_dated]);
        m.apply(
            ServiceEvent::Crashed {
                service: "svc".into(),
                reason: "boom".into(),
                poisoned: false,
            },
            started + Duration::from_secs(5),
        );
        assert_eq!(card(&m, "svc").badge, Badge::Crashed);
        assert_eq!(
            card(&m, "svc").state_entered_at,
            Some(started + Duration::from_secs(5)),
            "the live transition owns the anchor once the client is attached"
        );
    }

    #[test]
    fn last_run_records_outcome_and_duration_on_ok_and_failed() {
        let mut m = model();
        let t = m.started;
        assert_eq!(card(&m, "svc").last_run, None);
        // An ok run of 4s.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "svc".into(),
                elapsed: Duration::from_secs(4),
            },
            t + Duration::from_secs(4),
        );
        let run = card(&m, "svc").last_run.expect("a completed run");
        assert_eq!(run.outcome, LastRunOutcome::Ok);
        assert_eq!(run.duration, Duration::from_secs(4));
        assert_eq!(run.at, t + Duration::from_secs(4));
        // A later failed run overwrites it with the fresher outcome + duration.
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            t + Duration::from_secs(10),
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "svc".into(),
                reason: "boom".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(13),
        );
        let run = card(&m, "svc").last_run.expect("a completed run");
        assert_eq!(run.outcome, LastRunOutcome::Failed);
        assert_eq!(run.duration, Duration::from_secs(3));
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
                trigger_fields: Vec::new(),
                confined: true,
                group: "grp".into(),
                icon: "📁".into(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                is_poller: false,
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
            ServiceEvent::RunStarted {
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
    fn staled_sets_the_flag_and_keeps_the_running_badge() {
        // ADR-0028: a changed running service is staged, not bounced — `Staled` flags the
        // card without touching its badge (it keeps running on the old recipe).
        let mut m = model();
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "svc".into(),
            },
            Instant::now(),
        );
        m.apply(
            ServiceEvent::Staled {
                service: "svc".into(),
            },
            Instant::now(),
        );
        let c = card(&m, "svc");
        assert!(c.stale, "staled sets the flag");
        assert_eq!(
            c.badge,
            Badge::Busy,
            "the stale card keeps its running badge"
        );
    }

    #[test]
    fn a_rearm_clears_stale() {
        // The operator restarted to adopt the staged recipe: the re-arm (`Armed`) clears the
        // stale sigil — drift is now zero. (A plain run ok/fail is NOT `Armed`, so it never
        // clears it while the instance still runs the old recipe.)
        let mut m = model();
        m.apply(
            ServiceEvent::Staled {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert!(card(&m, "svc").stale);
        m.apply(
            ServiceEvent::Armed {
                service: "svc".into(),
            },
            Instant::now(),
        );
        assert!(
            !card(&m, "svc").stale,
            "the re-arm adopts the staged recipe → stale cleared"
        );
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
        let lane = || Notice::Lane {
            queue: "ops::heavy".into(),
            parallelism: 0,
        };
        m.flash(lane(), t0);
        // Live for the whole window, gone at the boundary (R1: boundary behaviour, not a
        // hard-coded duration literal).
        assert_eq!(
            m.flash_message(t0).as_deref(),
            Some("Queue ops::heavy paused")
        );
        assert_eq!(
            m.flash_message(t0 + FLASH_TIMEOUT - Duration::from_millis(1)),
            Some(lane().text())
        );
        assert_eq!(m.flash_message(t0 + FLASH_TIMEOUT), None);

        // Posting again resets the window: a flash at t0+2s is still live well past the
        // first post's expiry (A5).
        let t1 = t0 + Duration::from_secs(2);
        let verdict = Notice::Reload {
            message: "Config reloaded · no changes".into(),
            failed: false,
        };
        m.flash(verdict, t1);
        assert_eq!(
            m.flash_message(t0 + FLASH_TIMEOUT).as_deref(),
            Some("Config reloaded · no changes")
        );
        assert_eq!(m.flash_message(t1 + FLASH_TIMEOUT), None);
        // Once expired it never resurrects, however far ahead the read is: there is no
        // never-expiring flash left for a stale post to be mistaken for.
        assert_eq!(m.flash_message(t1 + FLASH_TIMEOUT * 1000), None);
    }
    /// A lane row's width as the three flatteners below spell it: the number, or the `?` the
    /// `Queues` section's own `Parallelism` cell paints when no member reported one.
    fn lane_width(parallelism: Option<u32>) -> String {
        parallelism.map_or_else(|| "?".to_string(), |n| n.to_string())
    }

    /// The lane rows of `m`'s flatten, as `lane p{parallelism} h{held} w{waiting}` — read off
    /// the rows themselves, so no assertion below hand-writes what the fold produced.
    fn lane_rows(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Queue {
                    lane,
                    parallelism,
                    held,
                    waiting,
                } => Some(format!(
                    "{lane} p{} h{held} w{waiting}",
                    lane_width(*parallelism)
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_queues_section_lists_every_lane_under_the_services_in_both_views() {
        // One header plus one row per distinct lane, sorted by canonical name, after the
        // last service/group row — and the same section in the grouped tree and the flat list,
        // since the fold reads the cards, not the row set.
        let mut m = queue_board();
        for view in ["grouped", "flat"] {
            let rows = m.visible_rows();
            // The section is a contiguous tail: everything before the header is a
            // service/group row, everything after it is a lane.
            let header = rows
                .iter()
                .position(|r| matches!(r, VisibleRow::QueuesHeader))
                .unwrap_or_else(|| panic!("{view}: the board grows a Queues header"));
            // The section opens on its blank separator, and the row above *that* is the last
            // row of the service tree — so exactly one blank body row sits between them.
            assert!(
                matches!(rows[header - 1], VisibleRow::Spacer),
                "{view}: the header opens on a blank separator: {:?}",
                shape(&rows)
            );
            assert!(
                matches!(
                    rows[header - 2],
                    VisibleRow::Service { .. } | VisibleRow::Group { .. }
                ),
                "{view}: the separator sits under the last service/group row: {:?}",
                shape(&rows)
            );
            assert_eq!(
                rows.iter()
                    .filter(|r| matches!(r, VisibleRow::Spacer))
                    .count(),
                1,
                "{view}: exactly one blank row on the board"
            );
            assert!(
                rows[..header]
                    .iter()
                    .all(|r| !matches!(r, VisibleRow::Queue { .. })),
                "{view}: no lane row precedes the header"
            );
            assert!(
                rows[header + 1..]
                    .iter()
                    .all(|r| matches!(r, VisibleRow::Queue { .. })),
                "{view}: the section is the board's tail"
            );
            // Sorted by name; the stale `0` member does not blank `ops::gpu`'s width (the
            // lane's `max` holds it at 3), a `Checking` mate counts held beside the `Busy`
            // one, and the `Queued` one waits.
            assert_eq!(
                lane_rows(&m),
                ["ops::gpu p3 h2 w1", "ops::io p1 h0 w0", "wide p12 h0 w0",],
                "{view}"
            );
            m.apply_intent(UiIntent::ViewToggle);
        }
    }

    #[test]
    fn a_lane_less_board_grows_no_queues_section() {
        // With no card naming a lane the flatten appends nothing at all —
        // not even the header — so the row set is exactly the services it always was. (The
        // byte-for-byte half of the promise is carried by the existing lane-less render
        // goldens, which this change leaves untouched.)
        for m in [nested(), ambiguous_leaves(), namespaced_boot(), model()] {
            assert!(m.queue_lanes().is_empty(), "the fixture names no lane");
            let rows = m.visible_rows();
            assert!(
                !rows
                    .iter()
                    .any(|r| matches!(r, VisibleRow::QueuesHeader | VisibleRow::Queue { .. })),
                "a lane-less board grows no section: {:?}",
                rows.len()
            );
            assert!(
                rows.iter().all(|r| matches!(
                    r,
                    VisibleRow::Service { .. } | VisibleRow::Group { .. } | VisibleRow::Peek { .. }
                )),
                "every row is still one the flatten emitted before the section existed"
            );
            assert!(
                !rows.iter().any(|r| matches!(r, VisibleRow::Spacer)),
                "and no blank separator either — the section is the only thing that emits one"
            );
        }
    }

    #[test]
    fn a_lane_mate_stopped_mid_run_holds_its_slot_until_the_run_settles() {
        // `held` counts a `Stopping` member whose run is still in flight, drops it the moment
        // the run settles (ok or failed), and never counts a stop that had no run at all.
        // Both stop paths land the same `Stopping`: the operator's optimistic `x` and the
        // engine's quit drain.
        let lane = "shared.develop";
        let svc = |name: &str| name.to_string();
        let stops: [fn(String) -> ServiceEvent; 2] = [
            |service| ServiceEvent::Stopping { service },
            |service| ServiceEvent::Draining { service },
        ];
        let settles: [fn(String) -> ServiceEvent; 2] = [
            |service| ServiceEvent::RunOk {
                service,
                elapsed: Duration::from_secs(461),
            },
            |service| ServiceEvent::RunFailed {
                service,
                reason: "attempt 2/3: claude exited 143 (SIGTERM) mid-tool-call".into(),
                elapsed: Duration::from_secs(461),
            },
        ];
        for stop in stops {
            for settle in settles {
                let at = Instant::now();
                let cards = ["website.develop", "webshop.develop", "selfdev.develop"]
                    .into_iter()
                    .map(|name| {
                        let mut card = CardModel::seed(name, "Every 5m", false);
                        card.queue = lane.to_string();
                        card.queue_parallelism = Some(4);
                        card
                    })
                    .collect();
                let mut m = DashboardModel::seed("afkd.conf", at, cards);
                m.apply(
                    ServiceEvent::RunStarted {
                        service: svc("website.develop"),
                    },
                    at,
                );
                m.apply(
                    ServiceEvent::RunStarted {
                        service: svc("webshop.develop"),
                    },
                    at,
                );
                m.apply(
                    ServiceEvent::Armed {
                        service: svc("selfdev.develop"),
                    },
                    at,
                );
                assert_eq!(lane_rows(&m), [format!("{lane} p4 h2 w0")]);

                // Stopped mid-run: the run still holds the slot while the card drains.
                m.apply(stop(svc("webshop.develop")), at + Duration::from_secs(1));
                let webshop = card(&m, "webshop.develop");
                assert_eq!(webshop.badge, Badge::Stopping);
                assert!(
                    webshop.in_flight_since.is_some(),
                    "its run is still in flight"
                );
                assert_eq!(
                    lane_rows(&m),
                    [format!("{lane} p4 h2 w0")],
                    "the draining run still holds its slot"
                );

                // The run settles: the card keeps draining (its cleanup), the slot is free.
                m.apply(settle(svc("webshop.develop")), at + Duration::from_secs(5));
                let webshop = card(&m, "webshop.develop");
                assert_eq!(webshop.badge, Badge::Stopping);
                assert_eq!(webshop.in_flight_since, None);
                assert_eq!(
                    lane_rows(&m),
                    [format!("{lane} p4 h1 w0")],
                    "a settled run holds nothing, Stopping or not"
                );

                // An armed mate stopped without ever running holds nothing either.
                m.apply(stop(svc("selfdev.develop")), at + Duration::from_secs(6));
                let selfdev = card(&m, "selfdev.develop");
                assert_eq!(selfdev.badge, Badge::Stopping);
                assert_eq!(selfdev.in_flight_since, None);
                assert_eq!(
                    lane_rows(&m),
                    [format!("{lane} p4 h1 w0")],
                    "a stop with no run in flight holds no slot"
                );
            }
        }
    }

    #[test]
    fn a_board_with_no_visible_service_row_opens_on_the_header_not_a_blank_line() {
        // The section folds over every card, not the visible ones, so a `/` needle that
        // matches no service leaves the lanes standing — and the board must then open on the
        // bold word, never on a leading blank line with nothing above it to separate.
        let mut m = queue_board();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz-matches-nothing".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        let rows = m.visible_rows();
        assert!(
            matches!(rows.first(), Some(VisibleRow::QueuesHeader)),
            "the board opens on the header: {:?}",
            shape(&rows)
        );
        assert!(
            !rows.iter().any(|r| matches!(r, VisibleRow::Spacer)),
            "no separator with nothing above it to separate: {:?}",
            shape(&rows)
        );
        assert_eq!(
            lane_rows(&m),
            ["ops::gpu p3 h2 w1", "ops::io p1 h0 w0", "wide p12 h0 w0"],
            "the needle does not reach the lanes"
        );
    }

    #[test]
    fn the_cursor_steps_over_the_queues_header_onto_the_first_lane() {
        // `j` from the last service row lands on the first LANE row (the header is not
        // selectable and is skipped), `k` comes back, `g` reaches the first service and `G`
        // the last lane.
        let mut m = queue_board();
        let rows = m.visible_rows();
        let header = rows
            .iter()
            .position(|r| matches!(r, VisibleRow::QueuesHeader))
            .expect("the header");
        assert!(
            !is_selectable(&rows[header]),
            "the header is not selectable"
        );
        assert!(
            matches!(rows[header - 1], VisibleRow::Spacer) && !is_selectable(&rows[header - 1]),
            "nor is the blank separator above it — `is_selectable` is a `matches!`, so this \
             is the only thing holding it"
        );
        // The last selectable row above the section.
        let last_service = (0..header)
            .rev()
            .find(|&i| is_selectable(&rows[i]))
            .expect("a service row");
        m.select_index(last_service);
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(
            m.selected_index(),
            header + 1,
            "`j` steps over the header onto the first lane"
        );
        assert_eq!(m.selected_queue().map(|(l, _)| l), Some("ops::gpu"));
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_index(), last_service, "`k` steps back over it");
        assert!(m.selected_queue().is_none(), "a service row names no lane");
        assert_eq!(
            last_service,
            header - 2,
            "`j` and `k` stepped over two rows: the blank separator and the header"
        );
        // Landing on the separator by index is impossible too — the cursor settles on a
        // selectable neighbour, exactly as it does on the header below it.
        m.select_index(header - 1);
        assert_ne!(m.selected_index(), header - 1);

        m.apply_intent(UiIntent::SelectLast);
        assert_eq!(
            m.selected_queue().map(|(l, _)| l),
            Some("wide"),
            "`G` lands on the last lane"
        );
        m.apply_intent(UiIntent::SelectFirst);
        assert!(
            matches!(
                m.visible_rows()[m.selected_index()],
                VisibleRow::Group { .. } | VisibleRow::Service { .. }
            ),
            "`g` lands at the top of the services, not in the section"
        );
        // Landing on the header by index is impossible: the cursor settles on a selectable
        // neighbour instead.
        m.select_index(header);
        assert_ne!(m.selected_index(), header);
    }

    #[test]
    fn every_operator_verb_is_inert_on_a_lane_row() {
        // A lane row is not a card and names no set of services, so the
        // fan-out targets nothing (no confirm modal can open), no card resolves, no group
        // resolves, and `Enter` changes nothing.
        let mut m = queue_board();
        m.apply_intent(UiIntent::SelectLast);
        assert!(m.selected_queue().is_some(), "the cursor is on a lane");
        assert!(m.selected_targets().is_empty(), "no fan-out target");
        assert!(m.selected_card().is_none(), "a lane is not a card");
        assert_eq!(m.selected_group_target(), None, "a lane is in no group");
        let before = m.visible_rows().len();
        let selected = m.selected_index();
        m.apply_intent(UiIntent::ToggleCollapse);
        assert_eq!(m.visible_rows().len(), before, "`Enter` folds nothing");
        assert_eq!(m.selected_index(), selected, "…and moves nothing");
    }

    #[test]
    fn the_needle_and_the_busy_lens_leave_the_lane_rows_untouched() {
        // The section reads the cards, not the filtered set — hiding `ops::gpu` because
        // no *service* name matched would hide the very lever the operator went looking for.
        // A needle matching nothing therefore leaves the section as the only thing on board.
        let mut m = queue_board();
        let all = lane_rows(&m);
        m.apply_intent(UiIntent::FilterBusyToggle);
        assert_eq!(lane_rows(&m), all, "the busy lens leaves the lanes");
        m.apply_intent(UiIntent::FilterBusyToggle);

        m.apply_intent(UiIntent::FilterBegin);
        for c in "zzz".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        m.apply_intent(UiIntent::FilterConfirm);
        assert_eq!(m.visible_cards().count(), 0, "the needle matches nothing");
        assert_eq!(lane_rows(&m), all, "…and the section still stands");
        assert_eq!(
            m.visible_rows().len(),
            all.len() + 1,
            "the section is the only thing on the board"
        );
    }

    #[test]
    fn the_cursor_holds_its_lane_across_a_reload_and_a_broadcast_moves_the_row() {
        // The cursor is an identity, so a reload that adds and removes services keeps it on
        // `ops::io` — and a `QueueParallelism` frame arriving with no keypress here (a second
        // dashboard pressing `l`) re-stamps every member, so the row the fold derives from
        // them moves too.
        let mut m = queue_board();
        m.apply_intent(UiIntent::SelectLast);
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_queue(), Some(("ops::io", Some(1))));

        let now = m.started;
        m.apply(
            ServiceEvent::Dropped {
                service: "lonely".to_string(),
            },
            now,
        );
        m.apply(
            ServiceEvent::Added {
                service: "shipping::io-drain".to_string(),
                trigger_label: "Every 1m".to_string(),
                trigger_detail: String::new(),
                trigger_fields: Vec::new(),
                confined: false,
                group: "shipping".to_string(),
                icon: String::new(),
                description: String::new(),
                queue: String::new(),
                queue_priority: String::new(),
                queue_parallelism: None,
                is_poller: false,
            },
            now,
        );
        assert_eq!(
            m.selected_queue(),
            Some(("ops::io", Some(1))),
            "the cursor holds the lane, not the row index"
        );

        m.apply(
            ServiceEvent::QueueParallelism {
                queue: "ops::io".to_string(),
                parallelism: 4,
            },
            now,
        );
        assert_eq!(
            m.selected_queue(),
            Some(("ops::io", Some(4))),
            "a broadcast moves the row with no keypress here"
        );
        // …and every member moved with it — the row is derived from them, never stamped apart.
        for card in m.cards.iter().filter(|c| c.queue == "ops::io") {
            assert_eq!(card.queue_parallelism, Some(4), "{} moved too", card.name);
        }
    }

    #[test]
    fn a_lane_whose_last_member_leaves_drops_its_row_and_settles_the_cursor() {
        // The `RowKey::Queue` fall-through: a lane has no header to climb to and no subtree to
        // descend into, so a cursor whose lane is gone lands positionally — never on nothing,
        // and never wedged on a row that no longer exists.
        let mut m = queue_board();
        m.apply_intent(UiIntent::SelectLast);
        assert_eq!(m.selected_queue().map(|(l, _)| l), Some("wide"));
        m.apply(
            ServiceEvent::Dropped {
                service: "ops::db::backup::夜間".to_string(),
            },
            m.started,
        );
        assert!(
            !lane_rows(&m).iter().any(|r| r.starts_with("wide ")),
            "the lane went with its last member: {:?}",
            lane_rows(&m)
        );
        let rows = m.visible_rows();
        assert!(
            is_selectable(&rows[m.selected_index()]),
            "the cursor settled on a selectable row"
        );
    }

    // ---- ADR-0047 #8 (amended 2026-10-20): a multi-copy service is one row ----------------

    use super::testkit::family_board;

    /// The service rows' names, in order.
    fn service_row_names(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .into_iter()
            .filter_map(|row| match row {
                VisibleRow::Service { card, .. } => Some(card.name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Put the cursor on the service row named `name`, as `g` then `j` presses would.
    fn select_service(m: &mut DashboardModel, name: &str) {
        m.apply_intent(UiIntent::SelectFirst);
        for _ in 0..m.visible_rows().len() {
            if m.selected_card().is_some_and(|c| c.name == name) {
                return;
            }
            m.apply_intent(UiIntent::SelectDown);
        }
        panic!("no row named {name}");
    }

    /// A card `name` in `group`, wearing `badge`.
    fn fam_card(name: &str, group: &str, badge: Badge) -> CardModel {
        let mut c = CardModel::seed(name, "Every 1h", false);
        c.group = group.to_string();
        c.badge = badge;
        c
    }

    /// An `Opened` for a `Cmd` node at a given start.
    fn topen_at(
        m: &mut DashboardModel,
        service: &str,
        id: u64,
        parent: Option<u64>,
        label: &str,
        at: StampTime,
    ) {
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
                at,
            },
        );
    }

    /// `tstamp` moved to `second`.`millis`.
    fn tstamp_at(second: u8, millis: u16) -> StampTime {
        StampTime {
            second,
            millis,
            ..tstamp()
        }
    }

    #[test]
    fn a_fixed_family_is_one_row_named_by_its_base() {
        // An `instances 3` pool is one row, named by its base, in flat and grouped view alike —
        // never `develop.0` — and it sits where the service's own row would.
        let mut m = family_board();
        let rows = [
            "selfdev.discuss",
            "selfdev.develop",
            "selfdev.review",
            "harbour.夜間_backup",
        ];
        assert_eq!(service_row_names(&m), rows, "flat");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(service_row_names(&m), rows, "grouped");
        let develop = m.row_card("selfdev.develop").expect("the family row");
        let count = develop.family.as_ref().expect("a family count");
        assert_eq!((count.copies, count.busy), (3, 2));
        // The group header counts the family as one service.
        let members = m.visible_rows().into_iter().find_map(|row| match row {
            VisibleRow::Group {
                name: "selfdev",
                members,
                ..
            } => Some(members),
            _ => None,
        });
        assert_eq!(members, Some(3));
        // A service with `instances 1` is no family: its own card is its row.
        let single = DashboardModel::seed(
            "daemon.afkd",
            Instant::now(),
            vec![fam_card("selfdev.develop", "selfdev", Badge::Idle)],
        );
        assert_eq!(service_row_names(&single), ["selfdev.develop"]);
        assert!(single.cards[0].family.is_none());
        assert!(!single.has_families());
    }

    #[test]
    fn the_family_badge_is_its_most_urgent_copy() {
        // The card's order, most urgent first — and the badge of every two-state family is the
        // more urgent one, whichever copy wears it.
        let order = [
            Badge::Crashed,
            Badge::Busy,
            Badge::Queued,
            Badge::Checking,
            Badge::Starting,
            Badge::Stopping,
            Badge::Idle,
            Badge::Stopped,
        ];
        let mut sorted = order;
        sorted.sort_by_key(|b| b.urgency());
        assert_eq!(sorted, order);
        let fold = |badges: &[Badge]| {
            let cards = badges
                .iter()
                .enumerate()
                .map(|(i, b)| fam_card(&format!("w.{i}"), "", *b))
                .collect();
            let m = DashboardModel::seed("daemon.afkd", Instant::now(), cards);
            let row = m.row_card("w").expect("the family row").clone();
            row
        };
        for (i, urgent) in order.iter().enumerate() {
            for calm in &order[i..] {
                for badges in [[*calm, *urgent, *calm], [*urgent, *calm, *calm]] {
                    assert_eq!(fold(&badges).badge, *urgent, "{badges:?}");
                }
            }
        }
        // A crash is never hidden behind busy siblings…
        assert_eq!(
            fold(&[Badge::Busy, Badge::Crashed, Badge::Busy]).badge,
            Badge::Crashed
        );
        // …and two of three busy is `Busy`, with its share.
        let busy = fold(&[Badge::Busy, Badge::Busy, Badge::Idle]);
        assert_eq!(busy.badge, Badge::Busy);
        let count = busy.family.expect("a family count");
        assert_eq!((count.busy, count.copies), (2, 3));
        assert_eq!(count.states, [(Badge::Busy, 2), (Badge::Idle, 1)]);
    }

    #[test]
    fn a_pool_mint_and_retire_never_move_the_row_or_the_cursor() {
        // An `auto` pool down to `develop.0`, beside `zulu`. A mint and a retire move the
        // family's count in place: no row is added or dropped, nothing reorders, the cursor stays
        // where it was — on a neighbour or on the family itself — and the family's peek stays
        // open, keyed by the base.
        let mut m = DashboardModel::seed(
            "daemon.afkd",
            Instant::now(),
            vec![
                fam_card("develop.0", "", Badge::Busy),
                fam_card("zulu", "", Badge::Idle),
            ],
        );
        let added = |service: &str| ServiceEvent::Added {
            service: service.to_string(),
            trigger_label: "Every 1h".to_string(),
            trigger_detail: String::new(),
            trigger_fields: Vec::new(),
            confined: false,
            group: String::new(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_parallelism: None,
            is_poller: false,
        };
        let order = ["develop.0", "develop.1", "zulu"].map(String::from);
        let copies = |m: &DashboardModel| {
            m.row_card("develop")
                .unwrap()
                .family
                .as_ref()
                .unwrap()
                .copies
        };
        for on in ["zulu", "develop"] {
            select_service(&mut m, on);
            if on == "develop" {
                m.apply_intent(UiIntent::ToggleCollapse);
            }
            let rows = service_row_names(&m);
            let at = m.selected_index();
            assert_eq!(copies(&m), 1);
            m.apply(added("develop.1"), m.started);
            m.apply_config_order(&order);
            assert_eq!(copies(&m), 2, "the mint moved the count");
            assert_eq!(service_row_names(&m), rows, "no row added for the mint");
            assert_eq!(m.selected_index(), at, "the cursor did not jump");
            assert_eq!(m.selected_card().unwrap().name, on);
            m.apply(
                ServiceEvent::Dropped {
                    service: "develop.1".to_string(),
                },
                m.started,
            );
            assert_eq!(copies(&m), 1, "the retire moved the count back");
            assert_eq!(service_row_names(&m), rows, "no row dropped for the retire");
            assert_eq!(m.selected_index(), at);
            assert_eq!(m.selected_card().unwrap().name, on);
        }
        assert!(m.ui.is_peeked("develop"), "the peek is keyed by the base");
    }

    #[test]
    fn a_needle_on_one_copy_keeps_the_family_row() {
        // `/develop.1` names one copy; the dashboard has no copy rows, so it keeps the family's.
        let mut m = family_board();
        m.apply_intent(UiIntent::FilterBegin);
        for c in "develop.1".chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
        assert_eq!(service_row_names(&m), ["selfdev.develop"]);
        // A needle no copy matches still filters the family out.
        m.apply_intent(UiIntent::FilterPush('9'));
        assert!(service_row_names(&m).is_empty());
    }

    #[test]
    fn targets_on_a_family_row_are_every_copy_and_the_lane_is_one() {
        let mut m = family_board();
        select_service(&mut m, "selfdev.develop");
        let targets: Vec<&str> = m
            .selected_targets()
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            targets,
            [
                "selfdev.develop.0",
                "selfdev.develop.1",
                "selfdev.develop.2"
            ]
        );
        // The lane keys read the row's one lane…
        let row = m.selected_card().unwrap();
        assert_eq!(
            (row.queue.as_str(), row.queue_parallelism),
            ("selfdev.gpu", Some(2))
        );
        // …while the Queues section keeps counting slots per copy: two copies hold it.
        let lanes = m.queue_lanes();
        assert_eq!(lanes.len(), 1);
        assert_eq!((lanes[0].held, lanes[0].waiting), (2, 0));
        // A group header reaches every copy of the family under it, and its other members.
        m.apply_intent(UiIntent::ViewToggle);
        m.apply_intent(UiIntent::SelectFirst);
        assert_eq!(m.selected_group(), Some("selfdev"));
        assert_eq!(m.selected_targets().len(), 5);
    }

    #[test]
    fn a_family_folds_counters_and_newest_runs_across_copies() {
        let mut m = family_board();
        let t = m.started;
        let secs = Duration::from_secs;
        m.apply(
            ServiceEvent::RunOk {
                service: "selfdev.develop.0".into(),
                elapsed: secs(40),
            },
            t + secs(300),
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "selfdev.develop.1".into(),
                reason: "exit 2: cargo test — 3 failures in 解析".into(),
                elapsed: secs(15),
            },
            t + secs(310),
        );
        m.apply(
            ServiceEvent::Errored {
                service: "selfdev.develop.2".into(),
                reason: "poll: forge unreachable".into(),
            },
            t + secs(320),
        );
        // A later breadcrumb on another copy writes through, and leaves the last error alone.
        m.apply(
            ServiceEvent::StepEntered {
                service: "selfdev.develop.0".into(),
                breadcrumb: "review › lint".into(),
            },
            t + secs(330),
        );
        m.stamp_next_run("selfdev.develop.0", Some(t + secs(900)));
        m.stamp_next_run("selfdev.develop.2", Some(t + secs(600)));
        let row = m.row_card("selfdev.develop").unwrap();
        assert_eq!((row.runs, row.fail, row.errors), (2, 1, 1));
        assert_eq!(row.busy_total, secs(55));
        assert_eq!(row.ok_busy_total, secs(40));
        let last = row.last_run.expect("a last run");
        assert_eq!(
            (last.at, last.outcome),
            (t + secs(310), LastRunOutcome::Failed)
        );
        assert_eq!(row.last_error.as_deref(), Some("poll: forge unreachable"));
        assert_eq!(row.breadcrumb, "review › lint");
        assert_eq!(row.next_run_at, Some(t + secs(600)), "the soonest copy's");
        assert_eq!(row.badge, Badge::Idle, "every copy settled");
        // The copies keep their own counts.
        assert_eq!(card(&m, "selfdev.develop.0").runs, 1);
    }

    #[test]
    fn log_lines_from_every_copy_interleave_in_arrival_order() {
        // Realistic texts: empty, wide CJK, a long unbroken line, a tab, a lone emoji.
        let long = "x".repeat(300);
        let lines = [
            ("selfdev.develop.0", ""),
            ("selfdev.develop.1", "解析中: 3 件の失敗 ✓"),
            ("selfdev.develop.0", long.as_str()),
            ("selfdev.develop.2", "cargo\ttest -p afkd-tui"),
            ("selfdev.develop.1", "🔷"),
        ];
        let mut m = family_board();
        for (service, text) in lines {
            tpush(&mut m, service, None, text);
        }
        let texts = |c: &CardModel| c.log.iter().map(|e| e.text.clone()).collect::<Vec<_>>();
        let family = texts(m.row_card("selfdev.develop").unwrap());
        assert_eq!(family, lines.map(|(_, t)| t.to_string()));
        assert_eq!(
            texts(card(&m, "selfdev.develop.1")),
            ["解析中: 3 件の失敗 ✓", "🔷"]
        );
        assert_eq!(
            texts(card(&m, "selfdev.develop.0")),
            ["".to_string(), long.clone()]
        );
        // The run view on the family row reads that ring.
        select_service(&mut m, "selfdev.develop");
        m.apply_intent(UiIntent::TreeOpen);
        assert_eq!(texts(m.log_card().unwrap()), family);
    }

    /// The family tree's roots, by label.
    fn family_roots(m: &DashboardModel) -> Vec<String> {
        let tree = &m.row_card("selfdev.develop").unwrap().trace;
        tree.roots()
            .iter()
            .map(|id| tree.get(*id).unwrap().label.clone())
            .collect()
    }

    #[test]
    fn each_copys_runs_are_roots_ordered_by_start() {
        // Two copies' runs, both numbered from the copies' own allocators (so their ids
        // collide), folded once copy by copy — the attach backfill's order — and once
        // interleaved — the live order. Both give the same roots, ordered by start: copy 1's
        // run began 50ms before copy 0's, in the same second.
        let a = "selfdev.develop.0";
        let b = "selfdev.develop.1";
        type Open = (&'static str, u64, Option<u64>, &'static str, StampTime);
        let events: [Open; 6] = [
            (a, 1, None, "run A1", tstamp_at(1, 100)),
            (a, 2, Some(1), "cargo test", tstamp_at(1, 200)),
            (b, 1, None, "run B1", tstamp_at(1, 50)),
            (b, 2, Some(1), "cargo build", tstamp_at(1, 300)),
            (a, 3, None, "run A2", tstamp_at(9, 0)),
            (b, 3, None, "run B2", tstamp_at(5, 0)),
        ];
        let backfill = {
            let mut m = family_board();
            for (s, id, parent, label, at) in events.iter().filter(|e| e.0 == a) {
                topen_at(&mut m, s, *id, *parent, label, *at);
            }
            for (s, id, parent, label, at) in events.iter().filter(|e| e.0 == b) {
                topen_at(&mut m, s, *id, *parent, label, *at);
            }
            family_roots(&m)
        };
        let mut live = family_board();
        for (s, id, parent, label, at) in events.iter().take(4) {
            topen_at(&mut live, s, *id, *parent, label, *at);
        }
        // Copy 1's new run does not abandon copy 0's still-running one (rule 4 is per copy).
        let tree = &live.row_card("selfdev.develop").unwrap().trace;
        let a1 = tree.roots()[1];
        assert_eq!(tree.get(a1).unwrap().label, "run A1");
        assert_eq!(
            tree.get(a1).unwrap().status,
            crate::tracetree::NodeStatus::Running
        );
        for (s, id, parent, label, at) in events.iter().skip(4) {
            topen_at(&mut live, s, *id, *parent, label, *at);
        }
        assert_eq!(backfill, ["run B1", "run A1", "run B2", "run A2"]);
        assert_eq!(
            family_roots(&live),
            backfill,
            "arrival order does not matter"
        );
        // Each copy's own tree is untouched by its sibling's ids.
        assert_eq!(card(&live, a).trace.len(), 3);
        // A child joins its own copy's run, never the sibling's node of the same id.
        let tree = &live.row_card("selfdev.develop").unwrap().trace;
        let b1 = tree.roots()[0];
        let child = tree.get(b1).unwrap().children[0];
        assert_eq!(tree.get(child).unwrap().label, "cargo build");
        // A retired copy's runs stay as history, and a copy re-minted under its name starts
        // from id 1 again without wiping them.
        live.apply(
            ServiceEvent::Dropped {
                service: b.to_string(),
            },
            live.started,
        );
        let mut again = fam_card(b, "selfdev", Badge::Idle);
        again.started_at = Some(live.started);
        live.cards.insert(2, again);
        live.regroup_families();
        topen_at(&mut live, b, 1, None, "run B3", tstamp_at(30, 0));
        assert_eq!(
            family_roots(&live),
            ["run B1", "run A1", "run B2", "run A2", "run B3"]
        );
    }

    #[test]
    fn follow_mode_after_a_backfill_moves_to_the_first_live_open() {
        // After a copy-by-copy backfill the frontier is the last-backfilled copy's newest node
        // (the attach moment, accepted); the first live open on any copy moves it there.
        let mut m = family_board();
        topen_at(
            &mut m,
            "selfdev.develop.1",
            1,
            None,
            "run B1",
            tstamp_at(1, 0),
        );
        topen_at(
            &mut m,
            "selfdev.develop.0",
            1,
            None,
            "run A1",
            tstamp_at(2, 0),
        );
        topen_at(
            &mut m,
            "selfdev.develop.0",
            2,
            Some(1),
            "cargo test",
            tstamp_at(3, 0),
        );
        let newest = |m: &DashboardModel| {
            let tree = &m.row_card("selfdev.develop").unwrap().trace;
            tree.get(tree.newest().unwrap()).unwrap().label.clone()
        };
        assert_eq!(newest(&m), "cargo test");
        topen_at(
            &mut m,
            "selfdev.develop.1",
            2,
            Some(1),
            "cargo build",
            tstamp_at(4, 0),
        );
        assert_eq!(newest(&m), "cargo build");
    }

    #[test]
    fn a_reload_from_one_to_three_keeps_the_cursor_and_the_history() {
        // The bare `selfdev.develop` ran before the reload; the reload stages three copies,
        // and for a moment the bare one drains beside them. One row throughout, under the
        // cursor, showing the history it showed before.
        let mut m = DashboardModel::seed(
            "daemon.afkd",
            Instant::now(),
            vec![
                fam_card("selfdev.discuss", "selfdev", Badge::Idle),
                fam_card("selfdev.develop", "selfdev", Badge::Busy),
            ],
        );
        tpush(&mut m, "selfdev.develop", Some(1), "before the reload");
        topen(&mut m, "selfdev.develop", 1, None, "run 0");
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "selfdev.develop");
        for n in 0..2 {
            m.apply(
                ServiceEvent::Added {
                    service: format!("selfdev.develop.{n}"),
                    trigger_label: "Every 1h".into(),
                    trigger_detail: String::new(),
                    trigger_fields: Vec::new(),
                    confined: false,
                    group: "selfdev".into(),
                    icon: String::new(),
                    description: String::new(),
                    queue: String::new(),
                    queue_priority: String::new(),
                    queue_parallelism: None,
                    is_poller: false,
                },
                m.started,
            );
        }
        let row = m.selected_card().unwrap();
        assert_eq!(row.name, "selfdev.develop");
        assert_eq!(
            row.family.as_ref().unwrap().copies,
            3,
            "the draining bare one counts"
        );
        assert_eq!(
            service_row_names(&m),
            ["selfdev.discuss", "selfdev.develop"]
        );
        let texts: Vec<&str> = row.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["before the reload"]);
        assert_eq!(row.trace.len(), 1, "the run tree carried over");
        // The copies log on; the bare one's next run joins the same tree.
        tpush(&mut m, "selfdev.develop.0", None, "copy 0 says hi");
        topen(&mut m, "selfdev.develop", 2, Some(1), "cargo test");
        let row = m.row_card("selfdev.develop").unwrap();
        assert_eq!(row.log.len(), 2);
        assert_eq!(
            row.trace.get(row.trace.roots()[0]).unwrap().children.len(),
            1
        );
        // Back to one: the survivor's own ring and tree are whole.
        for n in 0..2 {
            m.apply(
                ServiceEvent::Dropped {
                    service: format!("selfdev.develop.{n}"),
                },
                m.started,
            );
        }
        let row = m.selected_card().unwrap();
        assert!(row.family.is_none());
        assert_eq!(row.log.len(), 1);
        assert_eq!(row.trace.len(), 2);
    }

    #[test]
    fn the_busy_lens_keeps_a_family_by_its_folded_badge() {
        let mut m = DashboardModel::seed(
            "daemon.afkd",
            Instant::now(),
            vec![
                fam_card("a.0", "", Badge::Busy),
                fam_card("a.1", "", Badge::Idle),
                fam_card("a.2", "", Badge::Idle),
                fam_card("b.0", "", Badge::Idle),
                fam_card("b.1", "", Badge::Idle),
                fam_card("b.2", "", Badge::Idle),
                fam_card("c", "", Badge::Crashed),
            ],
        );
        m.apply_intent(UiIntent::FilterBusyToggle);
        assert_eq!(service_row_names(&m), ["a", "c"]);
        m.cards[4].badge = Badge::Crashed;
        m.regroup_families();
        assert_eq!(service_row_names(&m), ["a", "b", "c"]);
    }
}
