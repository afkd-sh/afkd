//! The pure dashboard view-model and its event reducer: timestamps arrive as data, so the
//! model is a deterministic fold over [`ServiceEvent`]s.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::NodeKind;

use crate::event::{ServiceEvent, ServiceSpec};
use crate::family::{self, Family, FamilyCount};
use crate::logring::{LogEntry, LogRing, LogSeam};
use crate::logsink::LogLine;
use crate::logview::{civil_date, wrap_rows_of};
use crate::notice::{Notice, Refusal, Verb};
use crate::ring::Ring;
use crate::tracetree::TraceTree;
use crate::treeview::{self, TreeRow};

/// A service's lifecycle state badge. A service begins [`Starting`](Badge::Starting), arms
/// to [`Idle`](Badge::Idle), and runs [`Busy`](Badge::Busy) and back; a stop drives it
/// [`Stopping`](Badge::Stopping) to [`Stopped`](Badge::Stopped), and an `init` fault lands it
/// [`Crashed`](Badge::Crashed). A transient run fault changes no state.
///
/// [`Queued`](Badge::Queued) and [`Checking`](Badge::Checking) are a poller's pre-run detour,
/// `Idle → Queued → Checking → Busy`, or back to `Idle` when the check finds nothing. They only
/// ever displace `Idle`, so they need no record of what they displaced. A running run whose
/// `with queue(…)` block waits for a place reads `Queued` too, `Busy → Queued → Busy`, its run
/// clock running on through the wait. `Starting` and
/// `Stopping` are set optimistically by the dashboard and confirmed by the engine's events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    /// Arming: `init` is running. Transitional: the launch seed, and where a `Start` lands.
    Starting,
    /// Armed and waiting for the next run.
    Idle,
    /// Parked at a `queue NAME` lane's door. Nothing has run, so the elapsed is the wait's
    /// dwell. It promises a turn, not a run: the beat takes the lane before it looks at its
    /// board, and may find nothing. Also a running run whose `with queue(…)` block waits for
    /// a place on a lane, [`CardModel::waiting_on`].
    Queued,
    /// Asking the vendor for work: the identity resolve, the stale-claim reap and the
    /// poll and claim, which can take tens of seconds. It burns no run clock either.
    Checking,
    /// A run is in flight.
    Busy,
    /// A stop's drain has begun, not yet confirmed `Stopped`. Set optimistically.
    Stopping,
    /// Voluntarily stopped; terminal until a `Start` re-arms it.
    Stopped,
    /// Exited involuntarily: its `init` faulted. A `Start` recovers it.
    Crashed,
}

impl Badge {
    /// The label rendered in the `state` cell, Title Case like every status value. `Queued`,
    /// not `Waiting`, because `Idle` already means waiting for the next run; `Checking`, not
    /// `Preparing`, because most checks find nothing.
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

    /// How urgent this state is on a multi-copy service, lower more urgent: a family row wears
    /// its most urgent copy's badge, so a crash never hides behind a busy sibling.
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

    /// Whether `s` applies: only a stopped or crashed service starts.
    pub fn can_start(self) -> bool {
        matches!(self, Badge::Stopped | Badge::Crashed)
    }

    /// Whether `x` applies: any live, not yet stopping state. A `starting` one too: its thread
    /// holds a live stop token before `init` runs, and a service wedged in a slow `init` is
    /// the one an operator most needs `x` for.
    pub fn can_stop(self) -> bool {
        matches!(
            self,
            Badge::Starting | Badge::Idle | Badge::Queued | Badge::Checking | Badge::Busy
        )
    }

    /// Whether `t` applies: only an idle service runs. The one source both the footer hint
    /// and the dispatch read. A queued or checking beat is already awake.
    pub fn can_run(self) -> bool {
        matches!(self, Badge::Idle)
    }

    /// Whether the service counts toward the header's `up` tally: everything but `Stopped`
    /// and `Crashed`.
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

    /// Whether a command of the service's own is in flight: `init`, a run, or a drain. The
    /// busy lens keeps these plus `Crashed`. `Queued` and `Checking` stay out on purpose: a
    /// board of pollers spends most of its time in them, so a lens keeping them would separate
    /// nothing. Not `!is_alive`, which would keep every idle row and hide the crash.
    pub(crate) fn is_working(self) -> bool {
        matches!(self, Badge::Starting | Badge::Busy | Badge::Stopping)
    }

    /// The leading status glyph: circles arm (`◌ ● ▷ ◎ ▶`) and squares tear down (`■ □`),
    /// filled is active and hollow is not, and `✕` crashed. Several are East Asian Ambiguous,
    /// so single width is best-effort: it holds on terminals with ambiguous set narrow, the
    /// common default.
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

/// The run's lifecycle state for the header, one total state rather than two bools. Each
/// state carries the anchor its elapsed measures from, so the word and the number agree;
/// while quitting the header shows the drain's age instead of the uptime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// The supervisor is live; services are armed and running.
    Running,
    /// `q` was pressed: the graceful drain is in flight.
    Quitting {
        /// When the drain began, inside the state so a drain with no start is
        /// unrepresentable. Under `afkd top` it is back-dated to the daemon's own drain edge.
        since: Instant,
    },
}

/// The outcome of a **completed** run: the compact word the info view's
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
    /// The lowercase outcome word for the info view's `Last run` row.
    pub fn word(self) -> &'static str {
        match self {
            LastRunOutcome::Ok => "ok",
            LastRunOutcome::Failed => "failed",
        }
    }
}

/// A completed run's record, for the info view's `Last run` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastRun {
    /// The completion instant.
    pub at: Instant,
    /// Whether the run finished cleanly or faulted.
    pub outcome: LastRunOutcome,
    /// The engine-measured run duration carried on the completion event.
    pub duration: Duration,
}

/// How many recent activity lines a service's peek shows beneath it; the log and the run
/// tree are the overflow.
pub(crate) const PEEK_LINES: usize = 5;

/// The placeholder row a peeked service with no captured activity shows. Not `idle`, which
/// would read as the [`Badge::Idle`] state.
pub(crate) const PEEK_EMPTY: &str = "empty";

/// The recovery sentence for a poisoned `Crashed` service, shared by the info view's
/// `Recovery` row and the footer note so the wording cannot drift.
pub(crate) const POISON_RECOVERY: &str = "force-abandoned; its thread has not finished yet";

/// The card fields an optimistic transitional edge overwrote, so a daemon no-op can put them
/// back.
#[derive(Debug, Clone, Copy)]
struct OptimisticEdge {
    /// The optimistic badge applied. The revert is inert unless the card still carries it,
    /// so a real daemon edge wins whichever seam delivers first.
    applied: Badge,
    /// The badge the card held before the edge.
    badge: Badge,
    /// The pre-edge [`CardModel::state_entered_at`], so a reverted card reports its real
    /// time in state.
    state_entered_at: Option<Instant>,
    /// The pre-edge [`CardModel::started_at`], so a no-op'd `s` claims no restart.
    started_at: Option<Instant>,
    /// The pre-edge [`CardModel::next_run_at`], so a no-op'd command keeps the countdown.
    next_run_at: Option<Instant>,
}

/// One service's card in the dashboard.
#[derive(Debug, Clone)]
pub struct CardModel {
    /// The service name.
    pub name: String,
    /// The trigger kind and cadence label (`Every 30s`).
    pub trigger_label: String,
    /// The expanded trigger string for the info view, rendered app-side; defaults to
    /// [`trigger_label`](Self::trigger_label).
    pub trigger_detail: String,
    /// The structured trigger config as ordered `(key, value)` rows; empty for a kind the
    /// info view shows as the flat line.
    pub trigger_fields: Vec<(String, String)>,
    /// Whether the service applies a sandbox or worktree scope, seeded from config.
    pub confined: bool,
    /// The service's namespace; empty for a bare service, shown at the top level.
    pub group: String,
    /// The service's icon; empty until stamped, rendered as 🔹.
    pub icon: String,
    /// The service's own sentence for the info view's `About` band; empty draws none.
    pub description: String,
    /// The service's `queue NAME` lane, by its canonical name; empty for none.
    pub queue: String,
    /// The level this service waits at on that lane; empty when the daemon sent none.
    pub queue_priority: String,
    /// The lane's live capacity, which `+`/`-` compute their absolute target from; moved on
    /// every card sharing the lane. `None` when the daemon sent none.
    pub queue_capacity: Option<u32>,
    /// The lane a running run's `with queue(…)` block is waiting on; empty while no block
    /// waits. The run's own lane stays [`queue`](Self::queue).
    pub waiting_on: String,
    /// The current state badge.
    pub badge: Badge,
    /// The most recent breadcrumb: the step last entered, or the last failure reason.
    pub breadcrumb: String,
    /// Total runs observed (ok + fail).
    pub runs: u64,
    /// Runs that faulted.
    pub fail: u64,
    /// The per-arm health signal behind the warning diamond: set on a faulted run, cleared on
    /// the next arm. Kept apart from the cumulative [`fail`](Self::fail), which must survive a
    /// restart.
    pub faulted_since_arm: bool,
    /// Whether the current crash has been counted in [`errors`](Self::errors). The engine
    /// announces one init crash twice, at the fault and again at the settle, so only the
    /// first counts. Cleared on the re-arm edges, so a repeat after a restart counts again.
    pub crash_counted: bool,
    /// afkd's own swallowed trigger and service diagnostics, counted apart from the per-run
    /// `fail`.
    pub errors: u64,
    /// When the in-flight run started (cleared on completion).
    pub in_flight_since: Option<Instant>,
    /// The most recent fault's reason, from a failed run or a diagnostic, for the info
    /// view's last error. `breadcrumb` is overloaded, so it cannot stand in.
    pub last_error: Option<String>,
    /// Cumulative wall time of completed runs, seeded from the daemon's history at attach.
    /// The info view adds an in-flight run's live remainder at render time.
    pub busy_total: Duration,
    /// The successful runs' share of [`busy_total`](Self::busy_total), for `Avg run time`: a
    /// failed run's time counts as running, but not toward how long a run usually takes.
    pub ok_busy_total: Duration,
    /// The service's bounded scrollback of recent log lines.
    pub log: LogRing,
    /// The ring's idempotent key across the attach backfill and the live stream: armed with
    /// a busy service's backfilled tail, so its live replay folds once.
    pub log_seam: LogSeam,
    /// The served log backfill's seam-arm accumulator: a remote client folds the tail one
    /// frame at a time, so the texts gather here until the `last` frame arms the seam.
    pub served_log_backfill: Vec<String>,
    /// The service's bounded run tree, folded from the daemon's trace frames.
    pub trace: TraceTree,
    /// The heartbeat-throttled snapshot of the active branch, shown when the service's peek
    /// is expanded. Written only by [`refresh_peek`](DashboardModel::refresh_peek), once a
    /// second and on open, so a busy service does not repaint per event.
    pub peek: Vec<treeview::PeekLine>,
    /// Whether the service was removed from the config but is still running: a flag, not a
    /// badge, so it keeps its running badge.
    pub orphan: bool,
    /// Whether the definition drifted across a reload while still running. A flag, like
    /// [`orphan`](Self::orphan); it clears on the next re-arm.
    pub stale: bool,
    /// When the service last (re)started, for the info view's `Started` row.
    pub started_at: Option<Instant>,
    /// When the card entered its current badge, stamped only by [`enter`](CardModel::enter)
    /// on a real change.
    pub state_entered_at: Option<Instant>,
    /// The last completed run, or `None` before the first.
    pub last_run: Option<LastRun>,
    /// Tokens consumed by this service's agent runs this session.
    pub tokens_total: u64,
    /// Agent turns for this service this session.
    pub turns_total: u64,
    /// Agent run cost in USD for this service this session.
    pub cost_total: f64,
    /// The local next-run deadline, converted from the wire's remaining `next_ms` so it
    /// counts down on the client's own clock. Cleared on every off-`Idle` transition.
    pub next_run_at: Option<Instant>,
    /// Whether this service's trigger is a poller. Carried, but not rendered.
    pub is_poller: bool,
    /// Whether this service was force-abandoned: a poisoned `Crashed` card cannot re-arm,
    /// since its leaked thread may still hold the trigger's claim. Re-seeded from the
    /// snapshot, and cleared by the `Paused(true)` reclaim once the thread joins.
    pub poisoned: bool,
    /// When this service last emitted output from a run, for the `Liveness` cell; output
    /// outside a run does not move it. Seeded to the daemon's recorded time by the backfill,
    /// so a replayed run does not read `0s`.
    pub last_activity_at: Option<Instant>,
    /// How a family row's copies split across states; `None` on every ordinary card.
    pub family: Option<FamilyCount>,
    /// The snapshot the pending optimistic edge overwrote. A stale one, whose edge already
    /// settled, is made inert by its `applied` guard rather than cleared.
    optimistic: Option<OptimisticEdge>,
}

impl CardModel {
    /// Sets the state `badge`, stamping [`state_entered_at`](Self::state_entered_at) only on a
    /// real change. Every badge write routes through here.
    fn enter(&mut self, badge: Badge, at: Instant) {
        if self.badge != badge {
            self.badge = badge;
            self.state_entered_at = Some(at);
            // The next-run deadline is authoritative only for the `Idle` it was seeded in.
            self.next_run_at = None;
        }
    }

    /// [`enter`](Self::enter) an optimistic badge, snapshotting what it overwrites so a daemon
    /// no-op can undo it.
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

    /// Puts back what the pending optimistic edge overwrote, without re-stamping
    /// `state_entered_at`: the card was never really in that state. A no-op unless the card
    /// still wears the applied badge. Returns the badge put back, if any.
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

    /// Stamps a reconcile's config-derived metadata onto the card, leaving its live state
    /// (badge, ring, timing) untouched.
    fn set_spec(&mut self, spec: ServiceSpec) {
        let ServiceSpec {
            trigger_label,
            trigger_detail,
            trigger_fields,
            confined,
            group,
            icon,
            description,
            queue,
            queue_priority,
            queue_capacity,
            is_poller,
        } = spec;
        self.trigger_label = trigger_label;
        self.trigger_detail = trigger_detail;
        self.trigger_fields = trigger_fields;
        self.confined = confined;
        self.group = group;
        self.icon = icon;
        self.description = description;
        self.queue = queue;
        self.queue_priority = queue_priority;
        self.queue_capacity = queue_capacity;
        self.is_poller = is_poller;
    }

    /// Seeds a card from config, `Starting` until `service_armed` lifts it.
    pub fn seed(name: impl Into<String>, trigger_label: impl Into<String>, confined: bool) -> Self {
        let trigger_label = trigger_label.into();
        Self {
            name: name.into(),
            trigger_detail: trigger_label.clone(),
            trigger_label,
            // Seeded empty; a snapshot or reconcile fold stamps the real values.
            trigger_fields: Vec::new(),
            confined,
            group: String::new(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_capacity: None,
            waiting_on: String::new(),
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
            log_seam: LogSeam::default(),
            served_log_backfill: Vec::new(),
            trace: TraceTree::default(),
            peek: Vec::new(),
            orphan: false,
            stale: false,
            started_at: None,
            state_entered_at: None,
            last_run: None,
            tokens_total: 0,
            turns_total: 0,
            cost_total: 0.0,
            next_run_at: None,
            is_poller: false,
            poisoned: false,
            last_activity_at: None,
            family: None,
            optimistic: None,
        }
    }

    /// Whether the card has a run a forced shutdown would interrupt: a run is live, a run
    /// parked mid-run on a `with queue(…)` lane reads `Queued` and is live too, and a card
    /// stopped mid-run keeps its stamp while `Stopping`. A run in flight also still holds its
    /// lane slot. A `Queued` card waiting to start its run carries no stamp.
    fn is_in_flight(&self) -> bool {
        self.in_flight_since.is_some()
            && matches!(self.badge, Badge::Busy | Badge::Queued | Badge::Stopping)
    }

    /// Whether the service is executing its own code right now, `init`, a run or its cleanup,
    /// which grows the default icon to the large diamond. The run clause is the same one the
    /// `Liveness` cell reads, so the icon and the `▶ Busy` badge share one truth. Reading only
    /// the badge and `in_flight_since`, it cannot flicker between workflow steps.
    pub(crate) fn is_executing(&self) -> bool {
        matches!(self.badge, Badge::Starting | Badge::Stopping) || self.in_flight_since.is_some()
    }
}

/// A pure UI intent: a key translated by the shell into a model operation, so no `crossterm`
/// type reaches the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiIntent {
    /// Moves the selection one visible row up, clamped.
    SelectUp,
    /// Moves the selection one visible row down, clamped.
    SelectDown,
    /// Jumps to the first visible row.
    SelectFirst,
    /// Jumps to the last visible row. The list is static, so unlike a stream it does not
    /// engage follow.
    SelectLast,
    /// Begins filter typing with an empty needle, every service still visible.
    FilterBegin,
    /// Appends a character to the filter while typing.
    FilterPush(char),
    /// Deletes the last filter character while typing.
    FilterPop,
    /// Confirms the typed filter and returns to navigation; an empty needle turns it off.
    FilterConfirm,
    /// Clears the filter entirely.
    FilterClear,
    /// Flips the busy lens: keeps only the services running something of their own, plus the
    /// `Crashed` alarm. It leaves the [`Filter`] untouched.
    FilterBusyToggle,
    /// Scrolls the log up one line, disengaging follow.
    LogScrollUp,
    /// Scrolls the log down one line.
    LogScrollDown,
    /// Scrolls the log up half a viewport, disengaging follow.
    LogHalfPageUp,
    /// Scrolls the log down half a viewport.
    LogHalfPageDown,
    /// Scrolls the log up a full viewport, disengaging follow.
    LogPageUp,
    /// Scrolls the log down a full viewport.
    LogPageDown,
    /// Jumps to the top of the log, disengaging follow.
    LogTop,
    /// Jumps to the bottom of the log and engages follow.
    LogBottom,
    /// Toggles follow: new lines auto-scroll to the bottom.
    LogFollowToggle,
    /// Toggles the info view for the selected service; a no-op with nothing selected.
    InfoToggle,
    /// Leaves the info view for the list.
    InfoExit,
    /// Toggles the `?` help overlay, keyed off the current base view.
    HelpToggle,
    /// Closes the help overlay.
    HelpClose,
    /// Toggles the selected group's collapse; a no-op on a service row.
    ToggleCollapse,
    /// Collapses the selected row's group; on a service row, folds its parent and moves the
    /// selection onto that header.
    GroupCollapse,
    /// Expands the selected row's group; on a service row, moves onto its parent header.
    GroupExpand,
    /// Expands every group. Only the group set, never a peek, so the two never fight.
    GroupExpandAll,
    /// Collapses every group, re-settling the cursor onto the nearest visible row.
    GroupCollapseAll,
    /// Flips between the flat list, the boot default, and the grouped tree. The collapse set
    /// survives untouched, and a selected group header lands on its first member.
    ViewToggle,
    /// Opens the run view for the selected service, tree pane focused.
    TreeOpen,
    /// Leaves the run view for the list.
    TreeExit,
    /// Swaps which [`Pane`] the run view shows.
    RunFocusToggle,
    /// Toggles the log scope: from the tree it scopes the log to the cursor's node and shows
    /// the log; on the log it toggles in place. Either way the log re-follows.
    RunScopeToggle,
    /// Moves the run-tree cursor one visible row up.
    TreeCursorUp,
    /// Moves the run-tree cursor one visible row down.
    TreeCursorDown,
    /// Toggles the cursor node: a parent's collapse, a leaf's body.
    TreeToggleCollapse,
    /// Collapses the cursor node or its body, else step to its parent.
    TreeCollapse,
    /// Expands the cursor node or shows a leaf's body, else steps to its first child.
    TreeExpand,
    /// Jumps the cursor to the first row, disengaging follow.
    TreeFirst,
    /// Toggles run-tree follow of the live frontier.
    TreeFollowToggle,
    /// Jumps the cursor to the frontier and engages follow.
    TreeFollowFrontier,
    /// Expands every run-tree node.
    TreeExpandAll,
    /// Collapses every run-tree parent.
    TreeCollapseAll,
}

/// One row of the flattened list: a group header, a service, its peek, or the `Queues`
/// section beneath the tree. Selection indexes over this sequence, so "row n is row n" lives
/// here alone. Group and lane rows are selectable but carry no card.
#[derive(Debug, Clone, Copy)]
pub enum VisibleRow<'a> {
    /// A group header; a service with no package is a root [`VisibleRow::Service`] instead.
    Group {
        /// The package, never empty: what the collapse set, the rollup and the fan-out key on.
        name: &'a str,
        /// How deep this header sits: always `0`, since packages are flat.
        depth: usize,
        /// How many visible services the group holds, the one set its rollup, fan-out and
        /// confirm modal describe.
        members: usize,
        /// Whether the group is collapsed (its members hidden).
        collapsed: bool,
        /// Whether this is its parent's last visible child (`└─`).
        last: bool,
    },
    /// A service row. At `depth == 0` it has no parent group, so no connector.
    Service {
        /// The card this row renders.
        card: &'a CardModel,
        /// How deep this row sits: `0` for a bare service, else under its header.
        depth: usize,
        /// Whether this is its parent's last visible child; ignored at `depth == 0`.
        last: bool,
    },
    /// A non-selectable peek row beneath an expanded service: one line of recent activity,
    /// or the [`PEEK_EMPTY`] placeholder. It carries its parent's tree position, so it indents
    /// one level under it.
    Peek {
        /// The line, borrowed from the parent card's peek snapshot, or `None` for the
        /// placeholder.
        line: Option<&'a treeview::PeekLine>,
        /// The parent service's depth.
        depth: usize,
        /// Whether the parent is its own parent's last visible child, which drops the `│`.
        last: bool,
        /// The parent's measured icon width, so the peek's `▏` bar descends from its icon.
        icon_width: usize,
    },
    /// The non-selectable blank row above the `Queues` header, only when a tree row precedes
    /// it: without it the bold `Queues` word reads as one more tree row.
    Spacer,
    /// The non-selectable `Queues` section header, when the board holds a lane.
    QueuesHeader,
    /// One queue lane row, folded by [`queue_lanes`](DashboardModel::queue_lanes). Selectable,
    /// since `h`/`l` move it, but not a card, so every operator verb is inert on it.
    Queue {
        /// The lane's canonical name, its identity across a reload.
        lane: &'a str,
        /// The lane's live capacity, the `max` over its members so one `None` cannot blank it.
        capacity: Option<u32>,
        /// Lane-mates holding a slot: `Busy` or `Checking`, since a claim-bearing trigger takes
        /// the lane before it polls, or with a run in flight under `Stopping`.
        held: usize,
        /// Lane-mates waiting at the door (`Queued`).
        waiting: usize,
    },
}

/// One lane of the `Queues` section, as [`queue_lanes`](DashboardModel::queue_lanes) folds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueLane<'a> {
    /// The lane's canonical name.
    pub(crate) lane: &'a str,
    /// The lane's live capacity, `None` when no member reported one.
    pub(crate) capacity: Option<u32>,
    /// Lane-mates holding a slot (`Busy` or `Checking`, or with a run in flight, one whose
    /// block waits on another lane included).
    pub(crate) held: usize,
    /// Lane-mates waiting at the door (`Queued` with no run in flight).
    pub(crate) waiting: usize,
}

/// A rollup of a group's visible members, for the header's `Liveness` cell. Clock-free: it
/// holds instants, never elapsed durations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRollup {
    /// Whether any member is crashed: the only state a group surfaces, so a crash survives a
    /// collapse.
    pub any_crashed: bool,
    /// The most recent member's last activity; `None` when none has ever been active.
    pub latest_activity: Option<Instant>,
    /// The earliest member `in_flight_since`, the longest-running member: it only tells the
    /// header cell a member is in flight. The min, since a max over start instants would be
    /// the shortest run.
    pub oldest_in_flight_since: Option<Instant>,
    /// Whether any member has a command leaf open, which freezes the silent age.
    pub any_leaf_open: bool,
}

/// The filter state, the one source of truth for filtering: the shell asks whether it is
/// [typing](Filter::is_typing) rather than holding a flag. `Typing` and `Active` both filter
/// by their needle; `Active` is back in list navigation.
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
    /// The needle to filter by, `None` when off.
    pub fn needle(&self) -> Option<&str> {
        match self {
            Filter::Off => None,
            Filter::Typing(s) | Filter::Active(s) => Some(s.as_str()),
        }
    }

    /// Whether the filter is mid-typing.
    pub(crate) fn is_typing(&self) -> bool {
        matches!(self, Filter::Typing(_))
    }

    /// Begins typing an empty filter; a no-op if already typing.
    fn begin(&mut self) {
        if !self.is_typing() {
            *self = Filter::Typing(String::new());
        }
    }

    /// Appends a character while typing.
    fn push(&mut self, c: char) {
        if let Filter::Typing(s) = self {
            s.push(c);
        }
    }

    /// Deletes the last character while typing.
    fn pop(&mut self) {
        if let Filter::Typing(s) = self {
            s.pop();
        }
    }

    /// Confirms the typed filter, or turns it off if the needle is empty.
    fn confirm(&mut self) {
        if let Filter::Typing(s) = self {
            *self = if s.is_empty() {
                Filter::Off
            } else {
                Filter::Active(std::mem::take(s))
            };
        }
    }

    /// Clears the filter, from either typing or active.
    fn clear(&mut self) {
        *self = Filter::Off;
    }
}

/// Which pane of the run view is shown full-screen and owns the keys. The hidden pane is not
/// drawn, but its view is still built each frame, so its clamps stay honest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// The run-tree pane.
    Tree,
    /// The flat-log pane.
    Log,
}

/// Which view the dashboard is showing: the list, one service's info page, or the run view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// The full-height service list.
    #[default]
    List,
    /// One service's static info page.
    Info {
        /// The service whose detail is shown.
        service: String,
    },
    /// The run view for one service: a list-row header over one full-screen [`Pane`].
    Run {
        /// The service whose run tree and log are shown.
        service: String,
        /// Which pane is drawn and owns the nav keys.
        focus: Pane,
    },
}

impl ViewMode {
    /// The run view's service, whichever pane is focused, unlike the focus-scoped
    /// [`is_log`](Self::is_log) and [`is_tree`](Self::is_tree).
    pub(crate) fn run_service(&self) -> Option<&str> {
        match self {
            ViewMode::Run { service, .. } => Some(service.as_str()),
            ViewMode::List | ViewMode::Info { .. } => None,
        }
    }

    /// Whether the run view's log pane is focused.
    pub(crate) fn is_log(&self) -> bool {
        matches!(
            self,
            ViewMode::Run {
                focus: Pane::Log,
                ..
            }
        )
    }

    /// The service being detailed, if in the info view.
    pub(crate) fn info_service(&self) -> Option<&str> {
        match self {
            ViewMode::Info { service } => Some(service.as_str()),
            ViewMode::List | ViewMode::Run { .. } => None,
        }
    }

    /// Whether the info view is active.
    pub(crate) fn is_info(&self) -> bool {
        matches!(self, ViewMode::Info { .. })
    }

    /// Whether the run view's tree pane is focused.
    pub(crate) fn is_tree(&self) -> bool {
        matches!(
            self,
            ViewMode::Run {
                focus: Pane::Tree,
                ..
            }
        )
    }

    /// Whether the run view is open, whichever pane is focused.
    pub(crate) fn is_run(&self) -> bool {
        matches!(self, ViewMode::Run { .. })
    }

    /// The focused [`Pane`] when the run view is open.
    pub(crate) fn run_focus(&self) -> Option<Pane> {
        match self {
            ViewMode::Run { focus, .. } => Some(*focus),
            ViewMode::List | ViewMode::Info { .. } => None,
        }
    }
}

/// The log view's scroll state: following the live bottom, or frozen at a top-line offset.
/// A sum type, so "following with a stale top" is unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum LogScroll {
    /// Auto-scrolling to the bottom as lines arrive, the default; a scroll up freezes it.
    #[default]
    Following,
    /// Frozen at `top`, clamped on every read; a scroll down to the bottom re-follows.
    Frozen {
        /// The stored top-line offset.
        top: usize,
    },
}

impl LogScroll {
    /// Whether the view is following the live bottom.
    pub(crate) fn is_following(&self) -> bool {
        matches!(self, LogScroll::Following)
    }

    /// The greatest valid top-line offset for `lines` in a `viewport`.
    fn max_top(lines: usize, viewport: usize) -> usize {
        lines.saturating_sub(viewport.max(1))
    }

    /// The top-line offset to render at: the bottom while following, else the stored one,
    /// clamped.
    pub(crate) fn top_line(&self, lines: usize, viewport: usize) -> usize {
        let max = Self::max_top(lines, viewport);
        match self {
            LogScroll::Following => max,
            LogScroll::Frozen { top } => (*top).min(max),
        }
    }

    /// Scrolls up by `n` lines, clamped at the top, disengaging follow.
    fn scroll_up_by(&mut self, n: usize, lines: usize, viewport: usize) {
        // From the effective top, so a scroll up from a followed view steps off the bottom.
        let cur = self.top_line(lines, viewport);
        *self = LogScroll::Frozen {
            top: cur.saturating_sub(n),
        };
    }

    /// Scrolls down by `n` lines, clamped; reaching the bottom re-engages follow.
    fn scroll_down_by(&mut self, n: usize, lines: usize, viewport: usize) {
        let max = Self::max_top(lines, viewport);
        let cur = self.top_line(lines, viewport);
        let next = cur.saturating_add(n).min(max);
        *self = if next >= max {
            LogScroll::Following
        } else {
            LogScroll::Frozen { top: next }
        };
    }

    /// Follows the ring down by `n` front evictions, so a frozen view keeps naming the same
    /// content: each drop-oldest push shifts every line down by one. A no-op while following.
    fn on_evict(&mut self, n: usize) {
        match self {
            LogScroll::Frozen { top } => *top = top.saturating_sub(n),
            LogScroll::Following => {}
        }
    }

    /// Jumps to the top, disengaging follow.
    fn jump_top(&mut self) {
        *self = LogScroll::Frozen { top: 0 };
    }

    /// Jumps to the bottom and engages follow.
    fn jump_bottom(&mut self) {
        *self = LogScroll::Following;
    }

    /// Toggles follow; disengaging freezes the current top, so the view does not jump.
    fn toggle_follow(&mut self, lines: usize, viewport: usize) {
        *self = match self {
            LogScroll::Following => LogScroll::Frozen {
                top: self.top_line(lines, viewport),
            },
            LogScroll::Frozen { .. } => LogScroll::Following,
        };
    }
}

/// The run tree's scroll state, [`LogScroll`]'s twin: following the live frontier, the newest
/// opened node, or frozen at a top row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum TreeScroll {
    /// Keeping the live frontier in view as nodes open, the default; a manual move freezes
    /// it. A finished run's frontier is its last row, so it opens static at the bottom.
    #[default]
    Following,
    /// Frozen at `top`, clamped on every read.
    Frozen {
        /// The stored top row offset.
        top: usize,
    },
}

impl TreeScroll {
    /// Whether the view is following the live frontier.
    pub(crate) fn is_following(&self) -> bool {
        matches!(self, TreeScroll::Following)
    }
}

/// Where `name` sorts under the daemon's config `order`, or `usize::MAX` for an orphan the
/// config no longer names. With a stable sort this is the one rule the client's live fold
/// and the daemon's attach snapshot share, so a reconnect cannot render a different order.
pub fn config_order_rank(order: &[String], name: &str) -> usize {
    order.iter().position(|n| n == name).unwrap_or(usize::MAX)
}

/// The half-page scroll step for a `viewport`, at least one line.
fn half_page(viewport: usize) -> usize {
    (viewport / 2).max(1)
}

/// How many physical rows an evicting push drops from the front of the log view, scoped or
/// not: the front line's wrapped rows, plus one when the next in-scope survivor starts a new
/// civil day and its day marker collapses into the leading one. A front line outside the
/// scope drops none.
fn front_evicted_rows(
    ring: &LogRing,
    incoming: &LogEntry,
    width: usize,
    scope: Option<u64>,
) -> usize {
    let Some(l0) = ring.iter().next() else {
        return 1;
    };
    let in_scope = |e: &LogEntry| scope.is_none_or(|s| e.node == Some(s));
    if !in_scope(l0) {
        return 0;
    }
    // The date heading the scoped view once `L0` evicts.
    let next_date = ring
        .iter()
        .skip(1)
        .find(|e| in_scope(e))
        .or_else(|| in_scope(incoming).then_some(incoming))
        .map_or_else(|| civil_date(&l0.stamp), |e| civil_date(&e.stamp));
    wrap_rows_of(l0, width) + (next_date != civil_date(&l0.stamp)) as usize
}

/// The full-page scroll step for a `viewport`, at least one line.
fn full_page(viewport: usize) -> usize {
    viewport.max(1)
}

/// The separator between a member's package and its name (`alpha.svc`). Packages are flat,
/// so a pool copy's `.N` belongs to the leaf, never to a group level.
pub(crate) const PACKAGE_SEP: char = '.';

/// Whether a flattened row is a selection target: a group header, a service or a lane, never
/// a peek, the spacer or the `Queues` header, which the cursor jumps over. A `matches!` over
/// the selectable variants, so a new variant defaults to non-selectable silently.
fn is_selectable(row: &VisibleRow) -> bool {
    matches!(
        row,
        VisibleRow::Group { .. } | VisibleRow::Service { .. } | VisibleRow::Queue { .. }
    )
}

/// The identity of a selectable list row, which the cursor holds instead of an index so a
/// row-count change above it cannot move it onto another service: a group's package, a
/// service's qualified name, or a lane's canonical name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKey {
    Group(String),
    Service(String),
    Queue(String),
}

/// The list cursor: its [`RowKey`] and the index that key last resolved to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Selection {
    /// The row identity the cursor sits on; `None` only for an empty row set.
    key: Option<RowKey>,
    /// Where `key` last resolved to, refreshed only on deliberate moves; consulted only by
    /// the resolver's positional last resort, once the keyed row is gone.
    row: usize,
}

/// One step of list-cursor navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectStep {
    /// One row up, clamped.
    Up,
    /// One row down, clamped.
    Down,
    /// The first visible row, also the boot placement.
    First,
    /// The last visible row.
    Last,
}

/// The [`RowKey`] of a flattened row, or `None` for a non-selectable one.
fn row_key(row: &VisibleRow) -> Option<RowKey> {
    match row {
        VisibleRow::Group { name, .. } => Some(RowKey::Group((*name).to_string())),
        VisibleRow::Service { card, .. } => Some(RowKey::Service(card.name.clone())),
        VisibleRow::Queue { lane, .. } => Some(RowKey::Queue((*lane).to_string())),
        VisibleRow::Peek { .. } | VisibleRow::Spacer | VisibleRow::QueuesHeader => None,
    }
}

/// The nearest selectable row to `from`, searching `prefer_down` first, else `from` itself:
/// where the cursor lands when its key vanished, and how `j`/`k` jump over a peek block.
fn nearest_selectable(rows: &[VisibleRow], from: usize, prefer_down: bool) -> usize {
    if is_selectable(&rows[from]) {
        return from;
    }
    let down = ((from + 1)..rows.len()).find(|&i| is_selectable(&rows[i]));
    let up = (0..from).rev().find(|&i| is_selectable(&rows[i]));
    let (first, second) = if prefer_down { (down, up) } else { (up, down) };
    first.or(second).unwrap_or(from)
}

/// The run-tree cursor node's facts, as the collapse and expand keys read them.
struct CursorNode {
    id: u64,
    first_child: Option<u64>,
    parent: Option<u64>,
    /// Whether it is a leaf kind whose own output can show beneath it.
    body: bool,
    collapsed: bool,
}

/// The local UI state the model owns. Selection is a row identity, resolved to an index over
/// the visible rows on every read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiState {
    /// The list cursor, resolved through [`DashboardModel::resolve_selection`].
    selected: Selection,
    filter: Filter,
    view: ViewMode,
    /// The log view's scroll state, reset each time a log is opened.
    log_scroll: LogScroll,
    /// The log viewport height, stamped by the shell each frame; scroll ops clamp against it.
    log_viewport: usize,
    /// The log content width, stamped by the shell each frame, which physical-row eviction
    /// needs.
    log_content_width: usize,
    /// The list's full content width, stamped by the shell each frame: the budget a peek line
    /// right-flushes its rail against.
    list_content_width: usize,
    /// The client's civil clock (`hh:mm:ss`), stamped by the shell each frame via
    /// The client's civil clock, stamped by the shell each frame: the `now` a running peek
    /// node's `TOOK` ticks against. `None` before the first draw.
    list_civil_now: Option<StampTime>,
    /// Whether the `?` help overlay is open.
    help_open: bool,
    /// Whether the client lost its daemon and is waiting to reconnect: the board freezes
    /// under the reconnecting overlay. A re-attach reseeds the model, so it clears with no
    /// teardown.
    disconnected: bool,
    /// The expanded groups, by package name; absent is collapsed. Under `afkd top` it is
    /// held by the daemon across a reconnect, in memory only, so a daemon restart loses it.
    /// A reload never touches it, and a name nothing carries is inert.
    expanded: BTreeSet<String>,
    /// The services whose activity peek is open; absent is closed. Carried across a reconnect
    /// like [`expanded`](Self::expanded); a collapsed group hides its members' peeks but keeps
    /// the set.
    peeked: BTreeSet<String>,
    /// Whether the overview renders the grouped tree rather than the flat list, the boot
    /// default. It never reads or writes [`expanded`](Self::expanded), so grouped view
    /// finds its folds as it left them, and it travels in the view state.
    grouped: bool,
    /// Whether the overview is lensed to the busy services: those running something of their
    /// own, plus the `Crashed` alarms. An axis beside the needle, which a card must satisfy
    /// too; like a needle it force-expands the groups that survive it.
    busy_only: bool,
    /// The explicit run-tree collapse overrides, `id → collapsed?`; an absent node reads its
    /// per-kind default. An entry wins over the default and the failure auto-expand, so an
    /// agent once opened stays open. Cleared on every entry to the run view, since node ids
    /// are per service.
    tree_overrides: BTreeMap<u64, bool>,
    /// The run-tree cursor: a node id, never a row index, so it stays put when rows insert
    /// above it.
    tree_cursor: Option<u64>,
    /// The run tree's scroll state; a manual cursor move freezes it. Reset on entry.
    tree_scroll: TreeScroll,
    /// The run-tree viewport height, stamped by the shell each frame.
    tree_viewport: usize,
    /// The body-expanded leaf ids. A failed or killed leaf shows its body regardless, so it is
    /// not tracked here. Cleared on every entry, like the overrides.
    tree_body_expanded: BTreeSet<u64>,
    /// Whether the log pane is scoped to the tree cursor's node, resolved live off the cursor.
    /// Reset on every entry, so the log opens showing everything.
    log_scoped: bool,
}

impl UiState {
    /// The filter state.
    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    /// The current view mode.
    pub fn view(&self) -> &ViewMode {
        &self.view
    }

    /// The log view's scroll state.
    pub(crate) fn log_scroll(&self) -> &LogScroll {
        &self.log_scroll
    }

    /// The run tree's scroll state.
    pub(crate) fn tree_scroll(&self) -> &TreeScroll {
        &self.tree_scroll
    }

    /// Stamps the cursor onto a resolved row: every deliberate cursor move ends here.
    fn select_key(&mut self, key: RowKey, row: usize) {
        self.selected = Selection {
            key: Some(key),
            row,
        };
    }

    /// Drops the cursor's identity (an empty row set): the resolver then reports `0`.
    fn clear_selection(&mut self) {
        self.selected = Selection::default();
    }

    /// Whether the group `name` is collapsed; absent from the expanded set is collapsed.
    fn is_collapsed(&self, name: &str) -> bool {
        !self.expanded.contains(name)
    }

    /// Toggles the group `name`'s collapse.
    fn toggle_collapse(&mut self, name: String) {
        if !self.expanded.remove(&name) {
            self.expanded.insert(name);
        }
    }

    /// Whether `name`'s activity peek is open.
    fn is_peeked(&self, name: &str) -> bool {
        self.peeked.contains(name)
    }

    /// Toggles `name`'s activity peek.
    fn toggle_peek(&mut self, name: String) {
        if !self.peeked.remove(&name) {
            self.peeked.insert(name);
        }
    }

    /// Forces the group `name`'s collapse state: `h` must always collapse and `l` expand.
    fn set_collapsed(&mut self, name: String, collapsed: bool) {
        if collapsed {
            self.expanded.remove(&name);
        } else {
            self.expanded.insert(name);
        }
    }

    /// Collapses every group.
    fn collapse_all_groups(&mut self) {
        self.expanded.clear();
    }
}

/// The view state that leaves the client: the expanded groups, the open peeks, grouped or
/// flat, and the busy lens. Under `afkd top` the app pushes it to the daemon on every change
/// and restores it from the attach snapshot. Serde-free, since `afkd-tui` carries no wire
/// types; both vectors are sorted and deduped, so `==` is a sound change test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewState {
    /// The expanded group paths.
    pub expanded: Vec<String>,
    /// The services whose activity peek is open.
    pub peeked: Vec<String>,
    /// Whether the overview renders the grouped tree.
    pub grouped: bool,
    /// Whether the overview is lensed to the busy services.
    pub busy_only: bool,
}

/// How long a [`Flash`] stays visible: long enough to read a reload summary.
pub(crate) const FLASH_TIMEOUT: Duration = Duration::from_secs(4);

/// A transient footer line, auto-expiring after [`FLASH_TIMEOUT`]. A [`Notice`], so no poster
/// can mint a raw status string.
#[derive(Debug, Clone)]
pub struct Flash {
    /// The line to show.
    pub notice: Notice,
    /// When it was posted.
    pub posted_at: Instant,
}

/// Which verb a raised [`PendingConfirm`] carries out on `y`: one modal serves the force-stop
/// gate and every operator fan-out over more than one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmVerb {
    /// Force-abandons `Stopping` services (the second `x`). No skipped line.
    Force,
    /// Runs a group's idle members.
    Run {
        /// How many selected members were not eligible, shown as `N skipped` so a shorter
        /// list does not read as a bug.
        skipped: usize,
    },
    /// Starts a group's stopped or crashed members.
    Start {
        /// How many selected members were not eligible.
        skipped: usize,
    },
    /// Stops a group's running members; a stuck one takes [`Force`](Self::Force) instead.
    Stop {
        /// How many selected members were not eligible.
        skipped: usize,
    },
    /// Restarts a group's members.
    Restart {
        /// How many selected members were not eligible.
        skipped: usize,
    },
}

impl ConfirmVerb {
    /// The operator [`Verb`] this modal carries out, read by its title and its ack alike.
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

/// A raised confirm modal: its verb and the post-gate targets. It only opens with targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingConfirm {
    /// The action `y` confirms, and how to word the modal.
    pub verb: ConfirmVerb,
    /// The service names the confirmed action acts on.
    pub targets: Vec<String>,
}

/// The whole dashboard: header state plus one card per service.
#[derive(Debug, Clone)]
pub struct DashboardModel {
    /// The version in the header prefix: the daemon's under `afkd top`, else the local build.
    pub version: String,
    /// The rendering binary's own version, never overwritten; the header shows it only on
    /// skew.
    pub client_version: String,
    /// The endpoint shown in the header: `None` for the default local socket, which is
    /// hidden.
    pub target: Option<String>,
    /// When the dashboard attached.
    pub started: Instant,
    /// The anchor the header uptime measures from. Under `afkd top` it is back-dated to the
    /// daemon's boot on the client's own clock, from the uptime the wire carries, so no two
    /// machines' wall clocks are ever subtracted.
    pub up_since: Instant,
    /// Seconds since local midnight at [`started`](Self::started): the app reads the clock
    /// once and stamps it, and every time of day after is arithmetic.
    pub started_tod: u32,
    /// One card per service copy, in config order. The rows read them through
    /// [`row_cards`](Self::row_cards), which folds a family's copies into one.
    pub cards: Vec<CardModel>,
    /// The multi-copy families, keyed by base, rebuilt whenever the card set changes.
    families: BTreeMap<String, Family>,
    /// Each family member's base — the copy → row lookup every per-copy fold goes through.
    member_of: HashMap<String, String>,
    /// The run's lifecycle state. Pure UI state: the drain itself is the supervisor's.
    pub run_state: RunState,
    /// The current transient footer message, if any.
    pub flash: Option<Flash>,
    /// The local UI state, driven through [`apply_intent`](DashboardModel::apply_intent).
    pub ui: UiState,
    /// The confirm modal, or `None` when none is up: `Some` iff the modal is up, and it takes
    /// precedence over every other surface. Quitting clears it.
    confirm: Option<PendingConfirm>,
    /// The daemon host's last load reading, stamped with the client instant it landed on, so
    /// the layout can blank a stale strip rather than freeze it.
    host_load: Option<(HostLoad, Instant)>,
    /// The recent readings, oldest first, for the trend lanes: the client's own memory, with
    /// [`set_host_load`](Self::set_host_load) its one write site.
    host_load_history: Ring<(HostLoad, Instant)>,
}

/// One host-load reading of the daemon's machine. A third spelling of the five numbers, on
/// purpose: the crate DAG forbids `tui → system`, and sharing a type would need a fourth crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLoad {
    /// Whole-host CPU busy share over the last sample interval, `0..=100`.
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
    /// Seeds the model: the watched endpoint, the attach instant, and a card per service. The app
    /// resets [`target`](Self::target) to `None` for the default local socket.
    pub fn seed(target: impl Into<String>, started: Instant, mut cards: Vec<CardModel>) -> Self {
        // Every seeded card has its timing anchors, so the info view never special-cases one.
        for card in &mut cards {
            card.started_at = Some(started);
            // Filled, not overwritten: the snapshot seed back-dates it, so a long dwell
            // survives the attach.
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

    /// Rebuilds the families from the card set, wherever the set or its order changes: forms
    /// new ones, drops dissolved ones, retires members that left, then refolds every row. A
    /// forming family adopts its first member's history, so a reload from one copy to many
    /// keeps what its row showed; a dissolving one leaves its survivor's own complete history.
    /// `pub`, since a caller writing [`cards`](Self::cards) directly must refold.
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

    /// Refolds every family's row card from its members.
    fn refold_families(&mut self) {
        for family in self.families.values_mut() {
            family.refold(&self.cards);
        }
    }

    /// Refolds the family `service` is a copy of, if it is one.
    fn refold_family_of(&mut self, service: &str) {
        if let Some(family) = self
            .member_of
            .get(service)
            .and_then(|base| self.families.get_mut(base))
        {
            family.refold(&self.cards);
        }
    }

    /// The board's row cards, in card order: each family once, where its lead copy sits.
    /// Unfiltered, so the header's `up` tally counts a family as one service.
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

    /// The row card named `name`: a family's by its base, else the card itself.
    pub fn row_card(&self, name: &str) -> Option<&CardModel> {
        self.families
            .get(name)
            .map(|f| &f.card)
            .or_else(|| self.cards.iter().find(|c| c.name == name))
    }

    /// The row `service` shows on: its family's base, else itself, so a family acks as one.
    pub fn row_name<'a>(&'a self, service: &'a str) -> &'a str {
        self.member_of.get(service).map_or(service, String::as_str)
    }

    /// The per-copy cards behind row card `row`: the unit a key fans out over.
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

    /// Expands every group the cards imply, so the first `v` lands on services rather than a
    /// headers-only frame. A seed, not a latch; a reconnect's restored view state replaces it.
    /// Enumerated from the cards, not from [`expanded_rows`](Self::expanded_rows), which under
    /// the flat default yields no group row at all.
    pub(crate) fn seed_expanded_groups(&mut self) {
        // Collected first, so the card read and the UI write do not overlap.
        let paths: Vec<String> = self
            .cards
            .iter()
            .filter(|card| !card.group.is_empty())
            .map(|card| card.group.clone())
            .collect();
        for path in paths {
            self.ui.set_collapsed(path, false);
        }
    }

    /// Places the initial selection on row 0, under the flat default the leading service, so
    /// every per-service key works in frame one. It is the `g` step, so the boot cursor holds
    /// its row's identity across a later reload.
    pub(crate) fn select_initial(&mut self) {
        self.move_selection(SelectStep::First);
    }

    /// Places the cursor on a visible row by index, as a navigation key would.
    #[cfg(test)]
    pub(crate) fn select_index(&mut self, idx: usize) {
        let rows = self.visible_rows();
        let Some(key) = rows.get(idx).and_then(row_key) else {
            return;
        };
        self.ui.select_key(key, idx);
    }

    /// Stamps the daemon host's latest load reading and pushes it onto the trend ring. The app
    /// passes `Instant::now()`, so the core holds no clock.
    pub fn set_host_load(&mut self, load: HostLoad, at: Instant) {
        self.host_load = Some((load, at));
        self.host_load_history.push((load, at));
    }

    /// The latest host-load reading and when it landed. Not the freshness gate: the layout
    /// gates on the newest reading visible at the render instant.
    pub fn host_load(&self) -> Option<(HostLoad, Instant)> {
        self.host_load
    }

    /// The retained readings, oldest first; the last is always [`host_load`](Self::host_load).
    pub fn host_load_history(&self) -> impl DoubleEndedIterator<Item = (HostLoad, Instant)> + '_ {
        self.host_load_history.iter().copied()
    }

    /// Whether the graceful drain is in flight.
    pub fn is_quitting(&self) -> bool {
        matches!(self.run_state, RunState::Quitting { .. })
    }

    /// Enters quitting mode: back to the list, filter typing, help and the confirm modal all
    /// cleared, since the drain frame owns the screen. It drives no drain itself. `at` stamps
    /// the drain's start; first write wins, so a late `Meta::Quitting` does not reset its age.
    pub fn begin_quitting(&mut self, at: Instant) {
        let since = match self.run_state {
            RunState::Quitting { since } => since,
            RunState::Running => at,
        };
        self.run_state = RunState::Quitting { since };
        self.ui.view = ViewMode::List;
        self.ui.filter = Filter::Off;
        // The drain frame owns the screen.
        self.ui.help_open = false;
        self.confirm = None;
    }

    /// Whether the confirm modal is up; it takes precedence over every other surface.
    pub fn is_confirming(&self) -> bool {
        self.confirm.is_some()
    }

    /// The raised confirm modal, or `None`.
    pub fn pending_confirm(&self) -> Option<&PendingConfirm> {
        self.confirm.as_ref()
    }

    /// Raises the confirm modal over `targets`; a no-op with none, which keeps
    /// `is_confirming` equivalent to `Some`.
    pub fn request_confirm(&mut self, verb: ConfirmVerb, targets: Vec<String>) {
        if !targets.is_empty() {
            self.confirm = Some(PendingConfirm { verb, targets });
        }
    }

    /// Confirms (`y`): closes the modal and hands back its state for the caller to emit.
    pub fn take_confirm(&mut self) -> Option<PendingConfirm> {
        self.confirm.take()
    }

    /// Dismisses the confirm modal without acting.
    pub fn cancel_confirm(&mut self) {
        self.confirm = None;
    }

    /// Whether the `?` help overlay is open.
    pub fn is_help_open(&self) -> bool {
        self.ui.help_open
    }

    /// Toggles the `?` help overlay.
    pub(crate) fn toggle_help(&mut self) {
        self.ui.help_open = !self.ui.help_open;
    }

    /// Closes the help overlay.
    pub(crate) fn close_help(&mut self) {
        self.ui.help_open = false;
    }

    /// Whether the client lost its daemon and awaits a reconnect; the driver also pins the
    /// render clock, so the frozen board reads frozen.
    pub fn is_disconnected(&self) -> bool {
        self.ui.disconnected
    }

    /// Whether the overview renders flat, the boot default.
    pub(crate) fn is_flat(&self) -> bool {
        !self.ui.grouped
    }

    /// Whether the overview is lensed to the busy services.
    pub(crate) fn is_busy_only(&self) -> bool {
        self.ui.busy_only
    }

    /// Flags the dashboard disconnected; the re-attach reseed clears it.
    pub fn mark_disconnected(&mut self) {
        self.ui.disconnected = true;
    }

    /// The current view state, pushed to the daemon whenever it changes.
    pub fn view_state(&self) -> ViewState {
        ViewState {
            expanded: self.ui.expanded.iter().cloned().collect(),
            peeked: self.ui.peeked.iter().cloned().collect(),
            grouped: self.ui.grouped,
            busy_only: self.ui.busy_only,
        }
    }

    /// Restores a pushed view state onto a freshly seeded model, replacing all four fields.
    /// Names are not validated: both sets are lookup-only, so a dropped service's name is
    /// inert. It wins over [`seed_expanded_groups`](Self::seed_expanded_groups), since it is
    /// the fold the operator left.
    pub fn restore_view_state(&mut self, view: &ViewState) {
        self.ui.expanded = view.expanded.iter().cloned().collect();
        self.ui.peeked = view.peeked.iter().cloned().collect();
        self.ui.grouped = view.grouped;
        self.ui.busy_only = view.busy_only;
    }

    /// How many services still have a run a forced shutdown would interrupt: the quitting
    /// header's drain count.
    pub(crate) fn in_flight_count(&self) -> usize {
        self.cards.iter().filter(|c| c.is_in_flight()).count()
    }

    /// The session's total tokens across every card: the header's usage counter.
    pub fn total_tokens(&self) -> u64 {
        self.cards.iter().map(|c| c.tokens_total).sum()
    }

    /// The session's total agent cost in USD across every card. It folds from `0.0`: `f64`'s
    /// `Sum` starts from `-0.0`, which a board with no services would print as `$-0.00`.
    pub fn total_cost(&self) -> f64 {
        self.cards
            .iter()
            .map(|c| c.cost_total)
            .fold(0.0, |total, cost| total + cost)
    }

    /// The row cards surviving the `/` needle alone. A family matches by its base, its group
    /// or any copy's name, so `/develop.1` keeps the `develop` row. The `Service` column is
    /// measured over these, so the busy lens cannot reflow the table.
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

    /// The cards visible under the needle and the busy lens, in config order. The needle
    /// matches a service or its group name, case-insensitively; the lens keeps the cards
    /// running something of their own, a run waiting mid-run on a lane included, plus the
    /// `Crashed` alarm, since a lens that can hide an alarm is a trap. Filtering in this one
    /// funnel reaches the rows, a group's rollup and the selection at once.
    pub fn visible_cards(&self) -> impl Iterator<Item = &CardModel> {
        let busy_only = self.ui.busy_only;
        self.needle_cards().filter(move |c| {
            !busy_only || c.badge.is_working() || c.is_in_flight() || c.badge == Badge::Crashed
        })
    }

    /// The distinct queue lanes on the board, sorted by name, folded from every card rather
    /// than the visible ones: hiding `ops.gpu` because no service name matched would hide
    /// the lever the operator went looking for. Capacity is the `max` over members, so one
    /// `None` cannot blank a row; `held` counts `Busy` and `Checking` members and any still
    /// running a run, `waiting` the `Queued` ones whose run has not started. A member whose
    /// run waits mid-run on another lane still holds its own. Board counts, never the daemon's
    /// slot totals, so the section and the rows above it cannot disagree.
    pub(crate) fn queue_lanes(&self) -> Vec<QueueLane<'_>> {
        let mut lanes: Vec<QueueLane<'_>> = Vec::new();
        for card in self.cards.iter().filter(|c| !c.queue.is_empty()) {
            let held = (matches!(card.badge, Badge::Busy | Badge::Checking) || card.is_in_flight())
                as usize;
            let waiting = (card.badge == Badge::Queued && !card.is_in_flight()) as usize;
            match lanes.iter_mut().find(|l| l.lane == card.queue) {
                Some(lane) => {
                    lane.capacity = lane.capacity.max(card.queue_capacity);
                    lane.held += held;
                    lane.waiting += waiting;
                }
                None => lanes.push(QueueLane {
                    lane: card.queue.as_str(),
                    capacity: card.queue_capacity,
                    held,
                    waiting,
                }),
            }
        }
        // Byte order is alphabetical for the resolved `package.name` spellings.
        lanes.sort_unstable_by_key(|l| l.lane);
        lanes
    }

    /// The flattened rows currently visible: flat, every visible card a root row, or
    /// grouped, a header per package in first-member order followed by its members unless
    /// collapsed, bare services as root peers. A non-empty needle or the busy lens
    /// force-expands the surviving groups for display only, so a match inside a folded group
    /// shows and clearing the filter restores the folds. The sequence the selection resolves
    /// into and the layout renders.
    pub fn visible_rows(&self) -> Vec<VisibleRow<'_>> {
        let filtering =
            self.ui.filter().needle().is_some_and(|n| !n.is_empty()) || self.ui.busy_only;
        self.build_rows(self.visible_cards(), filtering)
    }

    /// The rows with every group expanded, over the needle survivors alone: only for measuring
    /// the `Service` column, so neither a collapse nor the lens, which churns as runs start and
    /// end, can reflow it. It follows the view flag, so it measures the spelling that renders.
    pub(crate) fn expanded_rows(&self) -> Vec<VisibleRow<'_>> {
        self.build_rows(self.needle_cards(), true)
    }

    /// Bucket `cards` into the row sequence. Flat view emits every card as a root row. Grouped,
    /// each card find-or-creates its package's root entry (packages are flat, so a group never
    /// nests), keeping first-appearance order with bare services interleaved; members follow
    /// at depth 1. `all_expanded` ignores the collapse set.
    fn build_rows<'a>(
        &'a self,
        cards: impl Iterator<Item = &'a CardModel>,
        all_expanded: bool,
    ) -> Vec<VisibleRow<'a>> {
        if !self.ui.grouped {
            // Every card a root row, the spelling a bare service already carries.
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
        /// One root entry: a group and its members in config order, or a service with no
        /// group.
        enum Entry<'a> {
            Group {
                path: &'a str,
                members: Vec<&'a CardModel>,
            },
            Service(&'a CardModel),
        }

        let mut roots: Vec<Entry<'_>> = Vec::new();
        for card in cards {
            let group = card.group.as_str();
            if group.is_empty() {
                roots.push(Entry::Service(card));
                continue;
            }
            match roots
                .iter_mut()
                .find(|e| matches!(e, Entry::Group { path, .. } if *path == group))
            {
                Some(Entry::Group { members, .. }) => members.push(card),
                _ => roots.push(Entry::Group {
                    path: group,
                    members: vec![card],
                }),
            }
        }
        let mut rows = Vec::new();
        for entry in roots {
            match entry {
                // A root row draws no connector, so its `last` is moot.
                Entry::Service(card) => {
                    rows.push(VisibleRow::Service {
                        card,
                        depth: 0,
                        last: true,
                    });
                    self.push_peek_rows(&mut rows, card, 0, true);
                }
                Entry::Group { path, members } => {
                    let collapsed = !all_expanded && self.ui.is_collapsed(path);
                    rows.push(VisibleRow::Group {
                        name: path,
                        depth: 0,
                        members: members.len(),
                        collapsed,
                        last: true,
                    });
                    if collapsed {
                        continue;
                    }
                    let n = members.len();
                    for (i, card) in members.into_iter().enumerate() {
                        let last = i + 1 == n;
                        rows.push(VisibleRow::Service {
                            card,
                            depth: 1,
                            last,
                        });
                        self.push_peek_rows(&mut rows, card, 1, last);
                    }
                }
            }
        }
        self.push_queue_rows(&mut rows);
        rows
    }

    /// Appends the `Queues` section beneath the tree rows, from both of
    /// [`build_rows`](Self::build_rows)' return points, so the render and the measurement both
    /// get it. A board with no lane appends nothing; one whose tree rows are all filtered out
    /// opens on the header, never on a blank line.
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
            capacity: l.capacity,
            held: l.held,
            waiting: l.waiting,
        }));
    }

    /// Emits the peek rows beneath `card`'s service row when its peek is open: one per cached
    /// line, or the [`PEEK_EMPTY`] placeholder, never an empty gap.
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
        // Measured once, so every peek line reserves the same icon width.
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

    /// Folds the visible members of the group `name` into a [`GroupRollup`], so a folded header
    /// reflects what it hides. Re-derived by path, since [`VisibleRow::Group`] stays `Copy`.
    pub fn group_rollup(&self, name: &str) -> GroupRollup {
        let members: Vec<&CardModel> = self.visible_cards().filter(|c| c.group == name).collect();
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

    /// The selected row index over the visible rows, `0` for an empty set.
    pub(crate) fn selected_index(&self) -> usize {
        self.resolve_selection(&self.visible_rows())
    }

    /// Resolves the cursor's [`RowKey`] to an index over `rows`, always in bounds and
    /// selectable. The cascade: the row itself; else its group's header, where a folded member
    /// disappeared into; else the group's first visible service, as in flat view; else the
    /// nearest selectable row to the last known index. The middle steps apply only while the
    /// key is still alive in [`visible_cards`](Self::visible_cards): a row filtered out by `/`
    /// is gone, not folded. Since the key is re-stamped only on deliberate moves, `H` then `L`
    /// lands back on the member.
    fn resolve_selection(&self, rows: &[VisibleRow<'_>]) -> usize {
        if rows.is_empty() {
            return 0;
        }
        let last = rows.len() - 1;
        let positional = || nearest_selectable(rows, self.ui.selected.row.min(last), false);
        let Some(key) = self.ui.selected.key.as_ref() else {
            return positional();
        };
        // 1. The row itself, the common case, tried before the header fallback's card lookup.
        if let RowKey::Service(name) = key {
            if let Some(idx) = rows.iter().position(
                |row| matches!(row, VisibleRow::Service { card, .. } if card.name == *name),
            ) {
                return idx;
            }
        }
        // A lane row resolves by identity too, across a reload or a filter.
        if let RowKey::Queue(lane) = key {
            if let Some(idx) = rows
                .iter()
                .position(|row| matches!(row, VisibleRow::Queue { lane: l, .. } if *l == *lane))
            {
                return idx;
            }
        }
        // The group to fall back into, gated on the key's referent still existing. A bare card
        // has no header to climb to.
        let path = match key {
            RowKey::Service(name) => match self.visible_cards().find(|c| c.name == *name) {
                Some(card) if !card.group.is_empty() => card.group.clone(),
                _ => return positional(),
            },
            RowKey::Group(path) if self.visible_cards().any(|c| c.group == *path) => path.clone(),
            RowKey::Group(_) => return positional(),
            // A lane whose row is gone has no group to fall back into.
            RowKey::Queue(_) => return positional(),
        };
        // 2. The group's header, then 3. its first member.
        rows.iter()
            .position(|row| matches!(row, VisibleRow::Group { name, .. } if *name == path))
            .or_else(|| {
                rows.iter().position(
                    |row| matches!(row, VisibleRow::Service { card, .. } if card.group == path),
                )
            })
            .unwrap_or_else(positional)
    }

    /// Whether the user is mid-typing a filter.
    pub fn is_filter_typing(&self) -> bool {
        self.ui.filter().is_typing()
    }

    /// The selected card, when the selected row is a service. `None` on a group header, which
    /// keeps every operator key and view a clean no-op there rather than acting on a neighbour.
    pub fn selected_card(&self) -> Option<&CardModel> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Service { card, .. }) => Some(card),
            _ => None,
        }
    }

    /// The selected lane and its live capacity, when the selected row is a lane: what `h`/`l`
    /// compute their absolute target from.
    pub fn selected_queue(&self) -> Option<(&str, Option<u32>)> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Queue { lane, capacity, .. }) => Some((lane, capacity)),
            _ => None,
        }
    }

    /// The selected group header's path; a fan-out that found no member refuses in it.
    pub fn selected_group(&self) -> Option<&str> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Group { name, .. }) => Some(name),
            _ => None,
        }
    }

    /// The cards an operator key acts on: a service row's card, or every visible service of a
    /// selected group, collapsed or not. Per copy, so a family row stands for each live copy
    /// and the client sends one ordinary command per card.
    pub fn selected_targets(&self) -> Vec<&CardModel> {
        match self.visible_rows().into_iter().nth(self.selected_index()) {
            Some(VisibleRow::Service { card, .. }) => self.copies_of(card),
            Some(VisibleRow::Group { name, .. }) => self
                .visible_cards()
                .filter(|c| c.group == name)
                .flat_map(|c| self.copies_of(c))
                .collect(),
            // A lane row is not a card: every operator key is inert on it.
            Some(VisibleRow::Queue { .. })
            | None
            | Some(VisibleRow::Peek { .. } | VisibleRow::Spacer | VisibleRow::QueuesHeader) => {
                vec![]
            }
        }
    }

    /// Stamps the log viewport height, each frame, for the scroll math.
    pub(crate) fn set_log_viewport(&mut self, height: usize) {
        self.ui.log_viewport = height;
    }

    /// Stamps the log content width, each frame, for the physical-row eviction.
    pub(crate) fn set_log_content_width(&mut self, width: usize) {
        self.ui.log_content_width = width;
    }

    /// The last log content width the shell stamped.
    pub fn log_content_width(&self) -> usize {
        self.ui.log_content_width
    }

    /// Stamps the list's full content width, each frame, before the layout runs. Without it
    /// the host-load strip plans against zero width and sheds every frame.
    pub(crate) fn set_list_content_width(&mut self, width: usize) {
        self.ui.list_content_width = width;
    }

    /// The last list content width the shell stamped.
    pub(crate) fn list_content_width(&self) -> usize {
        self.ui.list_content_width
    }

    /// Stamps the client's civil clock, each frame, for the ticking `TOOK` cells.
    pub(crate) fn set_civil_now(&mut self, now: StampTime) {
        self.ui.list_civil_now = Some(now);
    }

    /// The civil clock the shell last stamped.
    pub fn civil_now(&self) -> Option<StampTime> {
        self.ui.list_civil_now
    }

    /// Whether the run view's log pane is focused.
    pub fn is_log_view(&self) -> bool {
        self.ui.view.is_log()
    }

    /// Whether the run view is open, whichever pane is shown.
    pub fn is_run_view(&self) -> bool {
        self.ui.view.is_run()
    }

    /// The focused [`Pane`] when the run view is open.
    pub(crate) fn run_focus(&self) -> Option<Pane> {
        self.ui.view.run_focus()
    }

    /// The card whose log is shown.
    pub(crate) fn log_card(&self) -> Option<&CardModel> {
        self.row_card(self.ui.view.run_service()?)
    }

    /// Whether the info view is shown.
    pub fn is_info_view(&self) -> bool {
        self.ui.view.is_info()
    }

    /// The card whose detail is shown.
    pub(crate) fn info_card(&self) -> Option<&CardModel> {
        self.row_card(self.ui.view.info_service()?)
    }

    /// Whether the run view's tree pane is focused.
    pub fn is_tree_view(&self) -> bool {
        self.ui.view.is_tree()
    }

    /// The card whose run tree is shown.
    pub(crate) fn tree_card(&self) -> Option<&CardModel> {
        self.row_card(self.ui.view.run_service()?)
    }

    /// The run tree's node rows, which cursor navigation walks; body rows are never
    /// selectable.
    pub(crate) fn tree_node_rows(&self) -> Vec<TreeRow> {
        self.tree_card().map_or_else(Vec::new, |card| {
            treeview::flatten(&card.trace, &self.ui.tree_overrides, self.ui.tree_cursor)
        })
    }

    /// The run tree's visible rows with leaf bodies interleaved: the one walk the scroll clamp
    /// and the renderer both read.
    pub(crate) fn tree_rows(&self) -> Vec<treeview::TreeVisibleRow> {
        self.tree_card().map_or_else(Vec::new, |card| {
            treeview::with_bodies(
                self.tree_node_rows(),
                &card.log,
                &self.ui.tree_body_expanded,
            )
        })
    }

    /// The run tree's top visible row: frozen, the stored top; following, [`reveal`] on the
    /// live frontier.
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

    /// The run-tree frontier: the newest opened node, by greatest id, whatever its status, so
    /// follow rides a new tool call and holds when it closes. A node hidden under a collapsed
    /// ancestor resolves to that nearest visible ancestor.
    fn tree_frontier(&self, rows: &[treeview::TreeVisibleRow]) -> Option<(usize, u64)> {
        let visible: std::collections::HashMap<u64, usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| match row {
                treeview::TreeVisibleRow::Node(node) => Some((node.id, i)),
                _ => None,
            })
            .collect();
        let tree = &self.tree_card()?.trace;
        // Eviction removes whole roots and a root is always visible, so this terminates.
        let mut id = tree.newest()?;
        loop {
            if let Some(&row) = visible.get(&id) {
                return Some((row, id));
            }
            match tree.get(id).and_then(|n| n.parent) {
                Some(parent) => id = parent,
                // Unreachable; fall back to the last node row.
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

    /// Stamps the run-tree viewport height, each frame.
    pub(crate) fn set_tree_viewport(&mut self, height: usize) {
        self.ui.tree_viewport = height;
    }

    /// The physical rows the log view renders to at the stamped width: what the scroll math
    /// clamps against.
    fn log_line_count(&self) -> usize {
        let width = self.ui.log_content_width;
        let scope = self.log_scope_node();
        self.log_card()
            .map_or(0, |c| crate::logview::physical_rows(&c.log, width, scope))
    }

    /// Applies a [`UiIntent`] against the current visible rows.
    pub fn apply_intent(&mut self, intent: UiIntent) {
        let lines = self.log_line_count();
        let viewport = self.ui.log_viewport;
        match intent {
            // Each step settles onto the nearest selectable row, jumping over peek rows.
            UiIntent::SelectUp => self.move_selection(SelectStep::Up),
            UiIntent::SelectDown => self.move_selection(SelectStep::Down),
            UiIntent::SelectFirst => self.move_selection(SelectStep::First),
            UiIntent::SelectLast => self.move_selection(SelectStep::Last),
            UiIntent::FilterBegin => self.ui.filter.begin(),
            UiIntent::FilterPush(c) => self.ui.filter.push(c),
            UiIntent::FilterPop => self.ui.filter.pop(),
            UiIntent::FilterConfirm => self.ui.filter.confirm(),
            UiIntent::FilterClear => self.ui.filter.clear(),
            // The lens and the needle are independent axes.
            UiIntent::FilterBusyToggle => self.ui.busy_only = !self.ui.busy_only,
            // Log keys act only in the log pane, tree keys only in the tree pane.
            UiIntent::LogScrollUp
            | UiIntent::LogScrollDown
            | UiIntent::LogHalfPageUp
            | UiIntent::LogHalfPageDown
            | UiIntent::LogPageUp
            | UiIntent::LogPageDown
            | UiIntent::LogTop
            | UiIntent::LogBottom
            | UiIntent::LogFollowToggle
                if !self.ui.view.is_log() => {}
            UiIntent::TreeCursorUp
            | UiIntent::TreeCursorDown
            | UiIntent::TreeFirst
            | UiIntent::TreeFollowToggle
            | UiIntent::TreeFollowFrontier
            | UiIntent::TreeToggleCollapse
            | UiIntent::TreeCollapse
            | UiIntent::TreeExpand
            | UiIntent::TreeExpandAll
            | UiIntent::TreeCollapseAll
                if !self.ui.view.is_tree() => {}
            UiIntent::LogScrollUp => self.ui.log_scroll.scroll_up_by(1, lines, viewport),
            UiIntent::LogScrollDown => self.ui.log_scroll.scroll_down_by(1, lines, viewport),
            UiIntent::LogHalfPageUp => {
                self.ui
                    .log_scroll
                    .scroll_up_by(half_page(viewport), lines, viewport)
            }
            UiIntent::LogHalfPageDown => {
                self.ui
                    .log_scroll
                    .scroll_down_by(half_page(viewport), lines, viewport)
            }
            UiIntent::LogPageUp => {
                self.ui
                    .log_scroll
                    .scroll_up_by(full_page(viewport), lines, viewport)
            }
            UiIntent::LogPageDown => {
                self.ui
                    .log_scroll
                    .scroll_down_by(full_page(viewport), lines, viewport)
            }
            UiIntent::LogTop => self.ui.log_scroll.jump_top(),
            UiIntent::LogBottom => self.ui.log_scroll.jump_bottom(),
            UiIntent::LogFollowToggle => self.ui.log_scroll.toggle_follow(lines, viewport),
            UiIntent::InfoToggle => self.toggle_info_view(),
            UiIntent::InfoExit => self.exit_info_view(),
            UiIntent::HelpToggle => self.toggle_help(),
            UiIntent::HelpClose => self.close_help(),
            UiIntent::ToggleCollapse => self.toggle_selected_collapse(),
            // Flat view has no headers, so the group folds are inert rather than rewriting a
            // collapse set nothing on screen reflects.
            UiIntent::GroupCollapse
            | UiIntent::GroupExpand
            | UiIntent::GroupCollapseAll
            | UiIntent::GroupExpandAll
                if !self.ui.grouped => {}
            UiIntent::GroupCollapse => self.fold_selected_group(true),
            UiIntent::GroupExpand => self.fold_selected_group(false),
            UiIntent::GroupExpandAll => self.expand_all_groups(),
            // Write only the collapse set, never the cursor: a hidden member renders on its
            // header and a following `L` puts it back.
            UiIntent::GroupCollapseAll => self.ui.collapse_all_groups(),
            UiIntent::ViewToggle => self.toggle_view(),
            UiIntent::TreeOpen => self.enter_run_view(),
            UiIntent::TreeExit => self.exit_run_view(),
            UiIntent::RunFocusToggle => self.toggle_run_focus(),
            UiIntent::RunScopeToggle => self.toggle_run_scope(),
            UiIntent::TreeCursorUp => self.move_tree_cursor(|cur, _| cur.saturating_sub(1)),
            UiIntent::TreeCursorDown => self.move_tree_cursor(|cur, n| (cur + 1).min(n - 1)),
            UiIntent::TreeFirst => self.move_tree_cursor(|_, _| 0),
            UiIntent::TreeFollowToggle => self.tree_toggle_follow(),
            UiIntent::TreeFollowFrontier => self.tree_engage_follow(),
            UiIntent::TreeToggleCollapse => self.tree_toggle_collapse(),
            UiIntent::TreeCollapse => self.tree_collapse(),
            UiIntent::TreeExpand => self.tree_expand(),
            UiIntent::TreeExpandAll => self.tree_fold_all(false),
            UiIntent::TreeCollapseAll => self.tree_fold_all(true),
        }
    }

    /// Toggles the info view for the selected service; a no-op with nothing selected.
    fn toggle_info_view(&mut self) {
        if self.ui.view.is_info() {
            self.exit_info_view();
        } else if let Some(name) = self.selected_card().map(|c| c.name.clone()) {
            self.ui.view = ViewMode::Info { service: name };
        }
    }

    /// Returns to the list view.
    fn exit_info_view(&mut self) {
        self.ui.view = ViewMode::List;
    }

    /// The one `Enter`/`Space` handler, on the selected row's kind.
    fn toggle_selected_collapse(&mut self) {
        // A group header toggles its collapse; a service toggles its peek and refreshes it,
        // so it fills now rather than at the next heartbeat. The target is owned first, so
        // the `visible_rows()` borrow ends before the mutation.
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

    /// Moves the list cursor one [`SelectStep`] and re-stamps the identity it lands on, snapping
    /// over peek rows in the travel direction, or back at an edge.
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
        // Own the key before writing `self.ui`, so the `visible_rows()` borrow ends first.
        match row_key(&rows[idx]) {
            Some(key) => self.ui.select_key(key, idx),
            // Unreachable: a peek always follows a service.
            None => self.ui.clear_selection(),
        }
    }

    /// The directional keys' group target: a group row itself, or a service row's parent
    /// group, with its row index. `None` only on an empty set.
    fn selected_group_target(&self) -> Option<(String, usize)> {
        let rows = self.visible_rows();
        let sel = self.selected_index();
        let group = match rows.get(sel)? {
            VisibleRow::Group { name, .. } => return Some(((*name).to_string(), sel)),
            VisibleRow::Service { card, .. } => card.group.as_str(),
            // A lane row belongs to no group, so the fall-through fold does nothing.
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

    /// Collapses or expands the selected row's group and moves onto its header; on an already
    /// folded group it only moves the selection.
    fn fold_selected_group(&mut self, collapsed: bool) {
        if let Some((name, row)) = self.selected_group_target() {
            self.ui.select_key(RowKey::Group(name.clone()), row);
            self.ui.set_collapsed(name, collapsed);
        }
    }

    /// Expands every group, writing only the collapse set and not the cursor, so a member `H`
    /// folded away resolves straight back onto itself. Sourced from the needle axis alone, so
    /// under the busy lens it expands quiet groups too: the lens is display-only and must not
    /// shape a persistent write.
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

    /// Flips between the flat list and the grouped tree. The collapse set is untouched, so a
    /// round trip restores the view whole, and the cursor rides its row identity across.
    fn toggle_view(&mut self) {
        self.ui.grouped = !self.ui.grouped;
    }

    /// Opens the run view for the selected service on its log, resetting the tree overrides
    /// and both panes' scroll, since node ids are per service. A no-op with nothing selected.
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

    /// Returns to the list view.
    fn exit_run_view(&mut self) {
        self.ui.view = ViewMode::List;
    }

    /// Swaps which [`Pane`] the run view shows; each keeps its own scroll state.
    fn toggle_run_focus(&mut self) {
        if let ViewMode::Run { focus, .. } = &mut self.ui.view {
            *focus = match focus {
                Pane::Tree => Pane::Log,
                Pane::Log => Pane::Tree,
            };
        }
    }

    /// Drives the log scope, pane-dependent. Both arms re-follow the log, so the new scope
    /// tails its latest output rather than a stale offset into another row space.
    fn toggle_run_scope(&mut self) {
        match self.ui.view.run_focus() {
            // From the tree: always scope on, then show the log, so a second `s` never lands
            // on an unscoped log.
            Some(Pane::Tree) => {
                self.ui.log_scoped = true;
                self.toggle_run_focus();
            }
            Some(Pane::Log) => self.ui.log_scoped = !self.ui.log_scoped,
            None => return,
        }
        self.ui.log_scroll = LogScroll::Following;
    }

    /// The node the log pane is scoped to, or `None`: the one resolver the render and the
    /// scroll clamp both read, so they count the same rows.
    pub(crate) fn log_scope_node(&self) -> Option<u64> {
        (self.ui.view.is_run() && self.ui.log_scoped)
            .then_some(self.ui.tree_cursor)
            .flatten()
    }

    /// The label of the log pane's scope, the scoped node's
    /// [`node_line`](crate::treeview::node_line).
    pub(crate) fn log_scope_label(&self) -> Option<String> {
        let id = self.log_scope_node()?;
        let node = self.log_card()?.trace.get(id)?;
        Some(treeview::node_line(node))
    }

    /// Moves the run-tree cursor to the row `pick(cur, total)` chooses, stored as a node id,
    /// and re-clamps the scroll.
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
        // Against the full walk, bodies included, the space the renderer draws in.
        self.reclamp_tree_to_cursor();
    }

    /// The cursor node's row in the full walk; a gone cursor pins to the top.
    fn tree_cursor_row(&self, rows: &[treeview::TreeVisibleRow]) -> usize {
        rows.iter()
            .position(|r| {
                matches!(r, treeview::TreeVisibleRow::Node(n) if Some(n.id) == self.ui.tree_cursor)
            })
            .unwrap_or(0)
    }

    /// Re-clamps the run-tree scroll to keep the cursor's row on screen. Reached only from a
    /// manual move or a collapse, so it also freezes: a run read by hand must not yank away.
    fn reclamp_tree_to_cursor(&mut self) {
        let full = self.tree_rows();
        let cursor_row = self.tree_cursor_row(&full);
        // The resolved top, so freezing happens exactly where the view sits.
        let prev_top = self.tree_scroll_top();
        let viewport = self.ui.tree_viewport.max(1);
        let top = treeview::window(full.len(), cursor_row, viewport, prev_top);
        self.ui.tree_scroll = TreeScroll::Frozen { top };
    }

    /// The run-tree cursor node's facts; `None` without a cursor or once its node is gone.
    fn cursor_node(&self) -> Option<CursorNode> {
        let id = self.ui.tree_cursor?;
        let card = self.tree_card()?;
        let node = card.trace.get(id)?;
        Some(CursorNode {
            id,
            first_child: node.children.first().copied(),
            parent: node.parent,
            body: matches!(node.kind, NodeKind::Cmd | NodeKind::Tool),
            collapsed: treeview::is_row_collapsed(&card.trace, node, &self.ui.tree_overrides),
        })
    }

    /// Toggles the cursor node: a parent flips its collapse, a leaf its body. Re-settles.
    fn tree_toggle_collapse(&mut self) {
        let Some(node) = self.cursor_node() else {
            return;
        };
        // `reveal` iff the flip opened rows, which pulls the node toward the top.
        let reveal = if node.first_child.is_some() {
            // Flip the effective state, so `Enter` always visibly toggles, an auto-expanded
            // failing agent included.
            self.ui.tree_overrides.insert(node.id, !node.collapsed);
            node.collapsed
        } else if node.body {
            if self.ui.tree_body_expanded.remove(&node.id) {
                false
            } else {
                self.ui.tree_body_expanded.insert(node.id);
                true
            }
        } else {
            return;
        };
        self.resettle_tree(reveal);
    }

    /// Collapses the cursor: an expanded parent, an expanded leaf body, else step to the parent.
    fn tree_collapse(&mut self) {
        let Some(node) = self.cursor_node() else {
            return;
        };
        if node.first_child.is_some() && !node.collapsed {
            self.ui.tree_overrides.insert(node.id, true);
        } else if node.body && self.ui.tree_body_expanded.remove(&node.id) {
        } else if let Some(parent) = node.parent {
            self.ui.tree_cursor = Some(parent);
        }
        self.resettle_tree(false);
    }

    /// Expands the cursor: a collapsed parent, a leaf's body, else step to the first child.
    fn tree_expand(&mut self) {
        let Some(node) = self.cursor_node() else {
            return;
        };
        // Revealing rows anchors toward the top; stepping onto a visible child just clamps.
        let reveal = if node.collapsed {
            self.ui.tree_overrides.insert(node.id, false);
            true
        } else if let Some(child) = node.first_child {
            self.ui.tree_cursor = Some(child);
            false
        } else if node.body {
            self.ui.tree_body_expanded.insert(node.id);
            true
        } else {
            false
        };
        self.resettle_tree(reveal);
    }

    /// Expands or collapses every run-tree parent, then re-settles. `L` writes explicit `false`
    /// overrides rather than clearing the map, which would leave agents at their collapsed
    /// default.
    fn tree_fold_all(&mut self, collapsed: bool) {
        for id in self.tree_parent_ids() {
            self.ui.tree_overrides.insert(id, collapsed);
        }
        self.resettle_tree(false);
    }

    /// Every run-tree node id with children.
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

    /// Re-settles the cursor and scroll after a collapse or expand: a cursor hidden under a new
    /// fold falls back to the first visible row. On `reveal` the expanded node is pulled
    /// toward the top so its new children show; otherwise the cursor is only kept on screen.
    fn resettle_tree(&mut self, reveal: bool) {
        let rows = self.tree_node_rows();
        if rows.is_empty() {
            self.ui.tree_cursor = None;
            self.ui.tree_scroll = TreeScroll::Frozen { top: 0 };
            return;
        }
        let idx = rows
            .iter()
            .position(|r| Some(r.id) == self.ui.tree_cursor)
            .unwrap_or(0);
        self.ui.tree_cursor = Some(rows[idx].id);
        // Against the full walk, so a leaf's body below the cursor cannot push it off screen.
        if !reveal {
            self.reclamp_tree_to_cursor();
            return;
        }
        // A reveal is a manual mutation, so it freezes follow.
        let full = self.tree_rows();
        let cursor_row = self.tree_cursor_row(&full);
        self.ui.tree_scroll = TreeScroll::Frozen {
            top: treeview::reveal(full.len(), cursor_row, self.ui.tree_viewport.max(1)),
        };
    }

    /// Engages follow on the run-tree frontier: the cursor pins to it and the view tracks the
    /// growing edge. A finished run's frontier is its last node.
    fn tree_engage_follow(&mut self) {
        let rows = self.tree_rows();
        if let Some((_, id)) = self.tree_frontier(&rows) {
            self.ui.tree_cursor = Some(id);
        }
        self.ui.tree_scroll = TreeScroll::Following;
    }

    /// Toggles run-tree follow; disengaging freezes where the view sits, so it does not jump.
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

    /// A card by service name.
    fn card_mut(&mut self, service: &str) -> Option<&mut CardModel> {
        self.cards.iter_mut().find(|c| c.name == service)
    }

    /// Re-anchors a card's next-run deadline from a live frame, so a poller's beat keeps `Next`
    /// counting down. Stamps whatever the badge: [`CardModel::enter`] and the render gate keep
    /// it off non-`Idle` cards.
    pub fn stamp_next_run(&mut self, service: &str, deadline: Option<Instant>) {
        if let Some(card) = self.card_mut(service) {
            card.next_run_at = deadline;
        }
        self.refold_family_of(service);
    }

    /// Normalizes the cards back to the daemon's config order after a reload batch: `Added`
    /// appends, and group order derives from first appearance. Idempotent, so it runs on every
    /// applied reload; an empty `order` leaves the list alone. The selection is an identity, so
    /// it moves with its row.
    pub fn apply_config_order(&mut self, order: &[String]) {
        if order.is_empty() {
            return;
        }
        self.cards
            .sort_by_key(|card| config_order_rank(order, &card.name));
        self.regroup_families();
    }

    /// Folds one captured [`LogLine`] into its service's ring, ignoring unknown services. A
    /// frozen view of this service follows each front eviction, so its content stays fixed.
    /// The [`LogSeam`] is consulted first, refusing a live replay of a line the backfill
    /// already pushed.
    pub fn apply_log(&mut self, line: LogLine) {
        if let Some(card) = self.card_mut(&line.service) {
            if !card.log_seam.admit(&line.line) {
                return;
            }
        }
        // The row the line shows on, a copy's family's included, is the ring a log view can be
        // watching, so its evictions move the anchor.
        let row = self.row_name(&line.service).to_string();
        let viewed = self.ui.view.run_service() == Some(row.as_str());
        // Eviction is in physical rows, so it needs the width the front line wrapped at.
        let width = self.ui.log_content_width;
        let incoming = LogEntry {
            stamp: line.stamp,
            text: line.line,
            // So the run tree can filter a leaf's own body lines out of the shared ring.
            node: line.node,
        };
        // A copy's line also joins its family's ring, its node rewritten into the family's ids.
        let family_entry = self.families.get(&row).map(|family| LogEntry {
            node: incoming
                .node
                .and_then(|id| family.trace.node(&line.service, id)),
            ..incoming.clone()
        });
        // Eviction is measured in the scoped row space when the pane is scoped, so a frozen
        // scoped view does not jitter on another node's line.
        let scope = self.log_scope_node();
        // The physical rows this push evicts once the ring is at capacity.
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
        if let Some(card) = self.card_mut(&line.service) {
            card.log.push(incoming);
            // Only output from a run is activity: the client twin of the daemon's own gate.
            // Without it, a dashboard held open across a daemon restart would re-anchor every
            // card on the restart instant.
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
        // Keep a peeked service's snapshot in lockstep with the age stamp.
        self.refresh_peek_for(&line.service);
    }

    /// Folds one trace event into its service's run tree, ignoring unknown services.
    pub fn apply_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent) {
        self.fold_trace(service, event, true);
    }

    /// Folds one replayed trace event, history the daemon read off its own `trace.jsonl` for a
    /// remote client. As [`apply_trace`](Self::apply_trace), but without the `Liveness` stamp:
    /// a replay of old history is not output now, and stamping it would discard the
    /// last-activity time the snapshot just seeded.
    pub fn apply_replayed_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent) {
        self.fold_trace(service, event, false);
    }

    /// The shared body of the two trace folds: fold, optionally stamp the last-output anchor,
    /// then refresh the peek.
    fn fold_trace(&mut self, service: &str, event: afkd_engine::trace::TraceEvent, stamp: bool) {
        if let Some(family) = self
            .member_of
            .get(service)
            .and_then(|base| self.families.get_mut(base))
        {
            // A copy's event also lands in its family's tree, remapped.
            family
                .trace
                .fold(service, event.clone(), &mut family.card.trace);
        }
        if let Some(card) = self.card_mut(service) {
            card.trace.apply(event);
            // Under the same in-flight gate as the log fold.
            if stamp && card.in_flight_since.is_some() {
                card.last_activity_at = Some(Instant::now());
            }
        }
        self.refold_family_of(service);
        // Refresh this service's peek in-band, so it matches the age reset in the same frame;
        // a collapsed service pays nothing.
        self.refresh_peek_for(service);
    }

    /// Arms a service's [`LogSeam`] with the tail its backfill just pushed, oldest first. Only a
    /// busy service is armed, after its pushes, so the guard covers only the live replay.
    pub fn arm_log_seam(&mut self, service: &str, texts: Vec<String>) {
        if let Some(card) = self.card_mut(service) {
            card.log_seam.arm(texts);
        }
    }

    /// Folds one served `run.log` tail line, the remote twin of the local backfill, through
    /// the same [`apply_log`](Self::apply_log). A busy service accumulates the texts, and the
    /// `last` line arms its seam on the whole tail: push then arm, as locally, so the burst
    /// never filters itself.
    pub fn apply_served_log(
        &mut self,
        service: &str,
        stamp: StampTime,
        text: String,
        busy: bool,
        last: bool,
    ) {
        // A `run.log` is a flat transcript with no stream or node recorded.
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
                // Drain the accumulator; only a busy service arms its seam.
                let texts = std::mem::take(&mut card.served_log_backfill);
                if busy {
                    card.log_seam.arm(texts);
                }
            }
        }
    }

    /// Seeds a service's `Liveness` anchor to the daemon's recorded time, overriding the `now`
    /// its backfill's replayed folds left. `None` blanks it: the wire is the one source.
    pub fn seed_activity(&mut self, service: &str, at: Option<Instant>) {
        if let Some(card) = self.card_mut(service) {
            card.last_activity_at = at;
        }
        self.refold_family_of(service);
    }

    /// Recomputes every peeked service's peek snapshot, once per heartbeat and on open; a closed
    /// peek's snapshot is cleared, so it never carries stale lines into a re-open.
    pub fn refresh_peek(&mut self) {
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

    /// Rebuilds one card's peek snapshot from its run tree, shared by both refresh paths so
    /// they cannot drift on the selector. Callers own the peeked gate.
    fn rebuild_peek(card: &mut CardModel) {
        card.peek = treeview::active_branch_peek(&card.trace, PEEK_LINES);
    }

    /// Recomputes one service's peek in-band, as its frame folds, so the peek and its
    /// `Last Activity` age move together. Only for a peeked service, so a collapsed one pays
    /// nothing; it never clears. A copy refreshes its family's row.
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

    /// Folds one observed event, arriving at `at`, into the card it names, then refolds the
    /// copy's family. An `Added` or `Dropped` regroups every family, and a lane-wide capacity
    /// refolds them all. A copy's last error and breadcrumb carry no time to fold by, so they
    /// write through to the row.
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

    /// The per-copy half of [`apply`](Self::apply).
    fn fold_event(&mut self, event: ServiceEvent, at: Instant) {
        match event {
            ServiceEvent::Armed { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // A re-arm adopts any staged recipe, so the drift is gone. Not on a run
                    // ok/fail, while the instance still runs the old recipe.
                    card.stale = false;
                    // A fresh arm resets the per-arm diamond; the cumulative `fail` stays.
                    card.faulted_since_arm = false;
                    // The next crash is a new alarm, even for the same reason.
                    card.crash_counted = false;
                    // Never downgrade a `Busy` card: its run settles via its own ok/fail.
                    if card.badge != Badge::Busy {
                        card.enter(Badge::Idle, at);
                    }
                }
            }
            ServiceEvent::Paused { service, paused } => {
                if let Some(card) = self.card_mut(&service) {
                    // A stop settles `Stopped`. A resume lands `Starting`, not `Idle`: `rearm`
                    // emits it before the fresh thread runs `init`, and `Armed` settles it.
                    let badge = if paused {
                        Badge::Stopped
                    } else {
                        Badge::Starting
                    };
                    if paused {
                        // A poisoned service reaches this edge only once its abandoned thread
                        // joined, so it is re-armable again with no daemon restart.
                        card.poisoned = false;
                    } else {
                        // The re-arm edge: a service whose `init` faults again never reaches
                        // `Armed`, so re-open the crash count here.
                        card.crash_counted = false;
                    }
                    card.enter(badge, at);
                }
            }
            ServiceEvent::Queued { service, queue } => {
                if let Some(card) = self.card_mut(&service) {
                    // Name the lane on a husk entry the seed never saw. The level is config
                    // metadata, so a husk's `Queue` row shows the bare lane.
                    card.queue = queue;
                    // Nothing else: `in_flight_since` stays `None`, so the icon stays small and
                    // the drain count never counts a card burning nothing.
                    card.enter(Badge::Queued, at);
                }
            }
            ServiceEvent::Checking { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // As the wait above: the check burns no run clock.
                    card.enter(Badge::Checking, at);
                }
            }
            ServiceEvent::CheckDone { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // A compare-and-set on a card still `Checking`: this close lands after
                    // whatever the check started, a claimed run's `RunOk` or an operator's
                    // stop, and neither may be bounced. Not the `Armed` arm: looking at a
                    // board says nothing about the recipe, so the per-arm flags survive.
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
                    card.waiting_on.clear();
                }
            }
            ServiceEvent::RunQueueWaiting { service, queue } => {
                if let Some(card) = self.card_mut(&service) {
                    // Only a running run waits mid-run. `in_flight_since` and the card's own
                    // lane stay, so the run's clock runs on through the wait.
                    if card.in_flight_since.is_some() {
                        card.waiting_on = queue;
                        card.enter(Badge::Queued, at);
                    }
                }
            }
            ServiceEvent::RunQueueEntered { service } => {
                if let Some(card) = self.card_mut(&service) {
                    card.waiting_on.clear();
                    // Back to `Busy` dated from the run's start, as if it had never waited;
                    // a card a stop moved on stays where it is.
                    if card.badge == Badge::Queued && card.in_flight_since.is_some() {
                        card.enter(Badge::Busy, at);
                        card.state_entered_at = card.in_flight_since;
                    }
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
                    let mid_wait = card.badge == Badge::Queued && card.in_flight_since.is_some();
                    Self::complete_run(card, at, LastRunOutcome::Ok, elapsed);
                    // Only from a running run, `Busy` or waiting mid-run on a lane: a card
                    // stopped mid-run keeps draining.
                    if card.badge == Badge::Busy || mid_wait {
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
                    // A transient fault changes no state: the service stays armed.
                    card.runs += 1;
                    card.fail += 1;
                    card.faulted_since_arm = true;
                    let mid_wait = card.badge == Badge::Queued && card.in_flight_since.is_some();
                    Self::complete_run(card, at, LastRunOutcome::Failed, elapsed);
                    if card.badge == Badge::Busy || mid_wait {
                        card.enter(Badge::Idle, at);
                    }
                    card.breadcrumb.clone_from(&reason);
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
                    // Only provider-confirmed values accumulate, on top of the snapshot's
                    // baseline; the daemon broadcasts a finish only after the client
                    // registered, so it is counted once.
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
                    // A swallowed diagnostic: not a run and not a crash, so neither the counts
                    // nor the state move.
                    card.errors += 1;
                    card.breadcrumb.clone_from(&reason);
                    card.last_error = Some(reason);
                }
            }
            ServiceEvent::Crashed {
                service,
                reason,
                poisoned,
            } => {
                if let Some(card) = self.card_mut(&service) {
                    // An involuntary exit, to `Crashed`. Counted once per alarm, since the
                    // engine announces the same crash again when it parks the thread; the folds
                    // below are idempotent, which is what pulls a card whose `Start` raced the
                    // crash back out of its optimistic `Starting`.
                    if !card.crash_counted {
                        card.errors += 1;
                        card.crash_counted = true;
                    }
                    card.enter(Badge::Crashed, at);
                    card.in_flight_since = None;
                    card.waiting_on.clear();
                    // Set-only here: only the `Paused(true)` reclaim lifts a poison.
                    if poisoned {
                        card.poisoned = true;
                    }
                    card.breadcrumb.clone_from(&reason);
                    card.last_error = Some(reason);
                }
            }
            ServiceEvent::Draining { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // Engine-transcribed, but the same settle path as the optimistic edge.
                    card.enter(Badge::Stopping, at);
                }
            }
            ServiceEvent::QuitRequested { .. } => {
                // `afkd_quit` raised daemon-wide quit intent; the app drains as for `q`.
                self.begin_quitting(at);
            }
            // The optimistic group, folded here so every transition stays in one reducer.
            ServiceEvent::Starting { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // A start re-anchors `Started`; snapshot what it overwrites for a no-op.
                    card.enter_optimistic(Badge::Starting, at);
                    card.started_at = Some(at);
                }
            }
            ServiceEvent::Stopping { service } => {
                if let Some(card) = self.card_mut(&service) {
                    card.enter_optimistic(Badge::Stopping, at);
                }
            }
            ServiceEvent::ControlNoOp { service } => {
                // No settle event is coming: take the optimistic edge back and say so. With no
                // edge pending there is no badge to name; with one a real event settled, the
                // late frame is inert.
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
                // No settle event is coming: take the edge back and flash the reason.
                if let Some(card) = self.card_mut(&service) {
                    card.revert_optimistic();
                }
                self.flash(Notice::DaemonError(message), at);
            }
            // The reconcile group.
            ServiceEvent::Added { service, spec } => {
                // Stopped, not auto-started, so `s` works on it.
                let mut card = CardModel::seed(service, "", false);
                // Stamped post-seed, so a reload-added card renders under its group.
                card.set_spec(spec);
                card.started_at = Some(at);
                card.enter(Badge::Stopped, at);
                // Appended: the reload's `apply_config_order` places the whole batch.
                self.cards.push(card);
            }
            ServiceEvent::Changed { service, spec } => {
                // Only the config-derived metadata, all cosmetic, so a regroup or recolour
                // repaints in place; the live state is untouched.
                if let Some(card) = self.card_mut(&service) {
                    card.set_spec(spec);
                }
            }
            ServiceEvent::Orphaned { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // Flag only: an orphan keeps running.
                    card.orphan = true;
                }
            }
            ServiceEvent::Adopted { service } => {
                if let Some(card) = self.card_mut(&service) {
                    card.orphan = false;
                }
            }
            ServiceEvent::Staled { service } => {
                if let Some(card) = self.card_mut(&service) {
                    // Flag only: it keeps running the old recipe until restarted.
                    card.stale = true;
                }
            }
            ServiceEvent::Dropped { service } => {
                // Removed and not running. The selection is an identity resolved on read, so
                // nothing needs bookkeeping here.
                self.cards.retain(|c| c.name != service);
            }
            ServiceEvent::QueueCapacity { queue, capacity } => {
                // Lane-scoped: every card naming the lane moves together, so the number is the
                // same whichever member was selected. The empty name must be guarded: it is how
                // a lane-less card spells "no lane", and one stray frame would otherwise stamp a
                // capacity on every unqueued service.
                let named = !queue.is_empty();
                for card in self.cards.iter_mut().filter(|c| named && c.queue == queue) {
                    // The broadcast always names a capacity the lane holds.
                    card.queue_capacity = Some(capacity);
                }
            }
        }
    }

    /// Marks the in-flight run finished: folds the engine-measured `duration` into the totals,
    /// the successful one only for `Ok`, records `last_run`, and clears the in-flight marker.
    /// The engine's span rather than `at - in_flight_since`, so a run that starts and ends in
    /// one drain window still counts its real time. A completion with no run in flight folds
    /// nothing.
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
        card.waiting_on.clear();
    }

    /// Posts a transient flash at `now`, replacing any other and resetting the expiry.
    pub fn flash(&mut self, notice: Notice, now: Instant) {
        self.flash = Some(Flash {
            notice,
            posted_at: now,
        });
    }

    /// The live flash's line as of `now`, or `None` once expired; read-only.
    pub fn flash_message(&self, now: Instant) -> Option<String> {
        let flash = self.flash.as_ref()?;
        (now.saturating_duration_since(flash.posted_at) < FLASH_TIMEOUT)
            .then(|| flash.notice.text())
    }
}

/// Shared **grouped** fixtures for the tree tests. One definition,
/// reachable from both surfaces that render it — the pure row flatten here and the
/// `layout` render/footer assertions — the pattern `crates/app/src/parity.rs` and
/// [`crate::keys::testkit`] established, so the two never assert over different trees.
#[cfg(test)]
pub(crate) mod testkit {
    use std::time::Instant;

    use super::{Badge, CardModel, DashboardModel};

    /// Six services across four packages and `main`, deliberately adversarial: the `afkd`
    /// group holds three members, so a member is both a middle child (a `├─` connector) and the
    /// last one (`└─`); the order is not alphabetical; a bare (`main`) service is interleaved
    /// between groups; and one group's only member is a **wide CJK** leaf.
    ///
    /// Config order: `afkd.builder`, `afkd.critic`, `afkd.top`, `loose`,
    /// `backup.夜間`, `selfdev.standalone`. The fixture parks **grouped and
    /// collapsed** — it stamps `group` *after* `DashboardModel::seed`, so
    /// [`seed_expanded_groups`](DashboardModel::seed_expanded_groups) saw no groups and the one
    /// [`ViewToggle`](super::UiIntent::ViewToggle) below lands on an empty collapse set. That
    /// is the fixture's own choice, not the boot default (which is flat, ADR-0066 amendment) —
    /// see [`namespaced_boot`] for the production boot path. A test that wants rows expands
    /// what it needs.
    pub(crate) fn grouped_board() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("afkd.builder", "manual", false),
                CardModel::seed("afkd.critic", "manual", false),
                CardModel::seed("afkd.top", "manual", false),
                CardModel::seed("loose", "manual", false),
                CardModel::seed("backup.夜間", "manual", false),
                CardModel::seed("selfdev.standalone", "manual", false),
            ],
        );
        // The group is the package the config lowering derives.
        for (card, group) in m
            .cards
            .iter_mut()
            .zip(["afkd", "afkd", "afkd", "", "backup", "selfdev"])
        {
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
            c.queue_capacity = Some(2);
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

    /// Five services whose **leaves collide across packages** — the ambiguity the flat view exists
    /// to resolve: `lunchbox.refine` and `internal.refine` share the leaf `refine`, so a leaf-only
    /// spelling names two different services. Deliberately adversarial beyond that: config order is
    /// not alphabetical, a bare (`main`) card sits between packages, and one name is a **wide-CJK**
    /// one (`backup.夜間`) whose qualified spelling is wider than its leaf — the case the flat
    /// `Service` column has to measure. Parks **grouped and collapsed** for the same reason
    /// [`grouped_board`] does (a post-seed `group` stamp, so the one `ViewToggle` finds an empty
    /// collapse set); the production boot path is [`namespaced_boot`].
    ///
    /// Config order: `lunchbox.refine`, `lunchbox.promo`, `internal.refine`, `standalone`,
    /// `backup.夜間`.
    pub(crate) fn ambiguous_leaves() -> DashboardModel {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("lunchbox.refine", "manual", false),
                CardModel::seed("lunchbox.promo", "manual", false),
                CardModel::seed("internal.refine", "manual", false),
                CardModel::seed("standalone", "manual", false),
                CardModel::seed("backup.夜間", "manual", false),
            ],
        );
        for (card, group) in m
            .cards
            .iter_mut()
            .zip(["lunchbox", "lunchbox", "internal", "", "backup"])
        {
            card.group = group.to_string();
        }
        m.apply_intent(super::UiIntent::ViewToggle);
        m.select_initial();
        m
    }

    /// The same adversarial name set as [`ambiguous_leaves`] — colliding leaves
    /// (`lunchbox.refine`/`internal.refine`), a bare `standalone` between packages, and a
    /// wide-CJK `backup.夜間` — but with `group` stamped on each
    /// [`CardModel`] **before** `DashboardModel::seed`, so what the test reads is the real
    /// production boot path: the flat default *and*
    /// [`seed_expanded_groups`](DashboardModel::seed_expanded_groups)'s expansion of every group
    /// path. No intent is applied, so `visible_rows()` here is literally frame one.
    ///
    /// Config order: `lunchbox.refine`, `lunchbox.promo`, `internal.refine`, `standalone`,
    /// `backup.夜間`.
    pub(crate) fn namespaced_boot() -> DashboardModel {
        let cards = [
            ("lunchbox.refine", "lunchbox"),
            ("lunchbox.promo", "lunchbox"),
            ("internal.refine", "internal"),
            ("standalone", ""),
            ("backup.夜間", "backup"),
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
    /// - **three lanes**, so the band's fixed fields are held against more than one: `ops.gpu`
    ///   at capacity 3 with one `Busy`, one `Checking` (a claim-bearing poll, which *holds*
    ///   its lane) and one `Queued` member — so a lane drawing both a bar and a waiting pip is
    ///   live; `ops.io` at 1 with an idle member, drawing a shorter bar and no pip at all;
    ///   and `wide` at 12 — a bar longer than the field's own floor, so the fitted fold and its
    ///   `+N` are live on the fixture, into the same columns;
    /// - one member of `ops.gpu` carrying **no capacity at all**, so the lane's `max` fold is
    ///   exercised rather than assumed;
    /// - lanes named **out of alphabetical order** in config order (`wide` first), so the
    ///   sort is not vacuous, and lane names spelling a package's `.`;
    /// - a **grouped** board with a long, wide-CJK service name that sets the `Service`
    ///   column, a group member and a bare un-namespaced service — so the lane rows' column
    ///   origin is measured against a real top-level row rather than a lone flush one;
    /// - a **lane-less** service, so "a card naming no lane joins no lane" is live.
    ///
    /// Parks grouped with every group expanded, cursor on the first row.
    pub(crate) fn queue_board() -> DashboardModel {
        let cards = [
            // (name, group, lane, capacity, badge)
            (
                "backup.夜間",
                "backup",
                "wide",
                Some(12),
                super::Badge::Idle,
            ),
            (
                "ops.gpu-render",
                "ops",
                "ops.gpu",
                Some(3),
                super::Badge::Busy,
            ),
            (
                "ops.gpu-encode",
                "ops",
                "ops.gpu",
                Some(3),
                super::Badge::Checking,
            ),
            // The husk: a card that learned its lane from a live `Queued` event and never
            // saw config metadata, so it reports no capacity. The lane's `max` keeps the row
            // at 3.
            (
                "ops.gpu-thumb",
                "ops",
                "ops.gpu",
                None,
                super::Badge::Queued,
            ),
            (
                "shipping.io-sync",
                "shipping",
                "ops.io",
                Some(1),
                super::Badge::Idle,
            ),
            ("lonely", "", "", None, super::Badge::Idle),
        ]
        .into_iter()
        .map(|(name, group, lane, capacity, badge)| {
            let mut card = CardModel::seed(name, "Every 5m", false);
            card.group = group.to_string();
            card.queue = lane.to_string();
            card.queue_capacity = capacity;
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
    use super::testkit::family_board;
    use super::testkit::{ambiguous_leaves, grouped_board, namespaced_boot, queue_board};
    use super::*;
    use crate::logsink::LogLine;
    use afkd_engine::log::LogStream;
    use afkd_engine::logclock::StampTime;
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

    /// Folds an `Opened` for `service`'s run tree (a `Cmd` node `id` under `parent`).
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

    /// Folds an `Opened` for `service`'s run tree of an explicit `kind` (node `id` under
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

    /// Folds a `Closed` for `service`'s run tree node `id` with `status` (a `Cmd` leaf).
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

    /// Pushes one log line for `service` tagged with trace `node` (ADR-0068), via the same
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

    /// Where the board stands: the base view (the run view with its shown pane, tree cursor,
    /// log scope and follow state), then `+ help` while the overlay is open.
    fn whereabouts(m: &DashboardModel) -> String {
        let view = match m.ui.view() {
            ViewMode::List => "list".to_string(),
            ViewMode::Info { service } => format!("info {service}"),
            ViewMode::Run { service, focus } => format!(
                "run {service} {focus:?} cursor={:?} scope={:?} following={}",
                m.ui.tree_cursor,
                m.log_scope_node(),
                m.ui.log_scroll().is_following()
            ),
        };
        if m.is_help_open() {
            format!("{view} + help")
        } else {
            view
        }
    }

    #[test]
    fn view_intents_move_between_list_run_info_and_help() {
        // `o` opens the run view on the selected service (ADR-0076): the log shown, freshly
        // following, the tree ready behind it with its cursor on the first root and nothing
        // scoped; `Tab` swaps the shown pane and `Esc` returns whole to the list, and every
        // (re)entry starts that way again. `i` toggles the info view, which the run view
        // replaces and vice versa. With nothing selected — an empty board, a needle matching
        // nothing, a group header — both are inert, as are the run view's own keys in the
        // list. `?` toggles the help overlay over whatever view is up.
        use UiIntent::*;
        fn with_root() -> DashboardModel {
            let mut m = model();
            topen(&mut m, "svc", 1, None, "greet");
            m
        }
        fn empty() -> DashboardModel {
            DashboardModel::seed("afkd.conf", Instant::now(), vec![])
        }
        fn on_a_header() -> DashboardModel {
            let mut m = grouped();
            m.apply_intent(SelectFirst);
            m
        }
        let opened = "run svc Log cursor=Some(1) scope=None following=true";
        let deploy = "run deploy_stage Log cursor=None scope=None following=true";
        let nothing = [
            FilterBegin,
            FilterPush('z'),
            FilterPush('z'),
            FilterPush('z'),
        ];
        type Case = (&'static str, fn() -> DashboardModel, Vec<UiIntent>, String);
        let cases: Vec<Case> = vec![
            ("o", with_root, vec![TreeOpen], opened.into()),
            ("o, Esc", with_root, vec![TreeOpen, TreeExit], "list".into()),
            (
                "o, Tab",
                with_root,
                vec![TreeOpen, RunFocusToggle],
                opened.replace("Log", "Tree"),
            ),
            (
                "o, Tab, Tab",
                with_root,
                vec![TreeOpen, RunFocusToggle, RunFocusToggle],
                opened.into(),
            ),
            (
                "Tab and s in the list",
                with_root,
                vec![RunFocusToggle, RunScopeToggle],
                "list".into(),
            ),
            (
                "a scoped run view, re-entered",
                with_root,
                vec![TreeOpen, RunFocusToggle, RunScopeToggle, TreeExit, TreeOpen],
                opened.into(),
            ),
            ("o on an empty board", empty, vec![TreeOpen], "list".into()),
            ("i", five, vec![InfoToggle], "info deploy_stage".into()),
            ("i, i", five, vec![InfoToggle, InfoToggle], "list".into()),
            ("i, Esc", five, vec![InfoToggle, InfoExit], "list".into()),
            ("i then o", five, vec![InfoToggle, TreeOpen], deploy.into()),
            (
                "i with nothing matched",
                five,
                [&nothing[..], &[InfoToggle]].concat(),
                "list".into(),
            ),
            (
                "o and i on a group header",
                on_a_header,
                vec![TreeOpen, InfoToggle],
                "list".into(),
            ),
            ("?", five, vec![HelpToggle], "list + help".into()),
            ("?, ?", five, vec![HelpToggle, HelpToggle], "list".into()),
            (
                "? then its close",
                five,
                vec![HelpToggle, HelpClose, HelpClose],
                "list".into(),
            ),
            (
                "? over the info view",
                five,
                vec![InfoToggle, HelpToggle],
                "info deploy_stage + help".into(),
            ),
        ];
        for (case, fixture, intents, want) in cases {
            let mut m = fixture();
            for intent in intents {
                m.apply_intent(intent);
            }
            assert_eq!(whereabouts(&m), want, "{case}");
        }
    }

    // ---- ADR-0071 slice C: cross-pane node→log scoping --------------------------

    /// Builds a two-leaf run view (root `1` over leaves `2` and `3`) whose log ring carries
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
        crate::logview::log_view(m, 20, 120)
            .expect("a log view in the run view")
            .lines
            .join("\n")
    }

    #[test]
    fn s_scopes_the_log_to_the_tree_cursor_and_toggles_off_in_place() {
        // ADR-0071 slice C / ADR-0076: `s` from the tree scopes the log to the cursor node and
        // shows it in one keystroke; the scope then rides the cursor, so moving it with the
        // tree shown re-scopes the log behind it. The scope is the node's **own** lines — a
        // container scopes to none (an honest `0–0/0`, not a union of its children's), and the
        // un-noded narration belongs to no node — and the pane names it by the shared
        // `node_line`. `s` on the log un-scopes in place, cursor and pane left alone. Every
        // toggle re-follows, so the new scope tails its latest output.
        use UiIntent::*;
        let mut m = scope_fixture();
        // The needles: node 2's (wide), node 3's, and the un-noded narration.
        let shown = |m: &DashboardModel| {
            let lines = log_lines(m);
            [
                "compiling afkd-tui — 宽字符",
                "running 42 tests",
                "service-level narration",
            ]
            .map(|needle| lines.contains(needle))
        };
        // (keys pressed → scoped node, its label, the shown pane, the cursor, the needles).
        let steps = [
            (vec![], None, None, Pane::Tree, 1, [true, true, true]),
            (
                vec![RunScopeToggle],
                Some(1),
                Some("deploy web"),
                Pane::Log,
                1,
                [false; 3],
            ),
            (
                vec![RunFocusToggle, TreeCursorDown],
                Some(2),
                Some("cargo build --workspace --locked"),
                Pane::Tree,
                2,
                [true, false, false],
            ),
            (
                vec![TreeCursorDown],
                Some(3),
                Some("cargo test"),
                Pane::Tree,
                3,
                [false, true, false],
            ),
            (
                vec![RunFocusToggle, RunScopeToggle],
                None,
                None,
                Pane::Log,
                3,
                [true, true, true],
            ),
        ];
        for (keys, scope, label, pane, cursor, needles) in steps {
            let pressed = format!("{keys:?}");
            for key in keys {
                m.apply_intent(key);
            }
            assert_eq!(
                (
                    m.log_scope_node(),
                    m.log_scope_label().as_deref(),
                    m.run_focus(),
                    m.ui.tree_cursor
                ),
                (scope, label, Some(pane), Some(cursor)),
                "after {pressed}"
            );
            assert_eq!(shown(&m), needles, "after {pressed}");
            assert!(m.ui.log_scroll().is_following(), "after {pressed}");
        }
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
        m.apply_intent(UiIntent::RunScopeToggle); // scope the log and show it
        m.set_log_viewport(2);
        m.set_log_content_width(80);
        m.apply_intent(UiIntent::LogScrollUp); // freeze off the bottom
        assert!(
            !m.ui.log_scroll().is_following(),
            "the scoped view is frozen"
        );
        // Render at the *same* viewport/width the scroll math was stamped with (2×80).
        let window = |m: &DashboardModel| crate::logview::log_view(m, 2, 80).unwrap().lines;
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

    /// Opens `m`'s run view and `Tab` to its tree pane, so the tree keys apply.
    fn tree_shown(m: &mut DashboardModel) {
        m.apply_intent(UiIntent::TreeOpen);
        m.apply_intent(UiIntent::RunFocusToggle);
    }

    #[test]
    fn the_clamp_count_is_the_render_count() {
        // The scroll clamp reads `tree_rows()` and the renderer draws `tree_view`, and they are
        // the one walk — so neither a folded subtree (one row), a leaf's expanded body (its
        // lines interleaved), nor an opened default-collapsed agent can desync them.
        use afkd_engine::trace::NodeKind;
        let mut folded = model();
        topen(&mut folded, "svc", 1, None, "root");
        topen(&mut folded, "svc", 2, Some(1), "child");
        topen(&mut folded, "svc", 3, Some(2), "grandchild");
        tree_shown(&mut folded);
        assert_eq!(folded.tree_rows().len(), 3, "fully expanded");
        folded.apply_intent(UiIntent::TreeToggleCollapse);

        let mut body = model();
        topen(&mut body, "svc", 1, None, "greet");
        topen(&mut body, "svc", 2, Some(1), "tools/bcx");
        for i in 0..3 {
            tpush(&mut body, "svc", Some(2), &format!("line {i}"));
        }
        tree_shown(&mut body);
        body.apply_intent(UiIntent::TreeCursorDown);
        body.apply_intent(UiIntent::TreeToggleCollapse);

        let mut agent = model();
        topen_kind(&mut agent, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut agent, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut agent, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        tree_shown(&mut agent);
        agent.apply_intent(UiIntent::TreeCursorDown);
        agent.apply_intent(UiIntent::TreeExpand);

        for (case, m, rows) in [
            ("a folded subtree", folded, 1),
            ("an expanded body", body, 5),
            ("an opened agent", agent, 3),
        ] {
            let render = crate::treeview::tree_view(&m, 10, tstamp(), 80).expect("the tree");
            assert_eq!(
                (m.tree_rows().len(), render.rows.len()),
                (rows, rows),
                "{case}"
            );
        }
    }

    #[test]
    fn tree_state_survives_streaming_frames() {
        // The operator's tree state is keyed by node id and outlives the frames streaming in:
        // a child opening under a folded parent leaves it folded and itself hidden; rows
        // inserting above the cursor leave it on its node; an agent the operator opened stays
        // open as tools stream under it, and a workflow they folded stays folded.
        use afkd_engine::trace::NodeKind;
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        topen(&mut m, "svc", 2, Some(1), "child");
        tree_shown(&mut m);
        m.apply_intent(UiIntent::TreeToggleCollapse);
        topen(&mut m, "svc", 3, Some(1), "late-child");
        assert_eq!(
            (m.ui.tree_overrides.get(&1), node_ids(&m)),
            (Some(&true), vec![1])
        );

        let mut m = model();
        topen(&mut m, "svc", 1, None, "run-one");
        topen(&mut m, "svc", 2, None, "run-two");
        tree_shown(&mut m);
        m.apply_intent(UiIntent::TreeCursorDown);
        topen(&mut m, "svc", 3, Some(1), "a");
        topen(&mut m, "svc", 4, Some(1), "b");
        assert_eq!(m.ui.tree_cursor, Some(2), "the same node");
        assert_eq!(node_ids(&m), vec![1, 3, 4, 2], "its row moved down");

        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Agent, "builder");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Tool, "Bash");
        tree_shown(&mut m);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::TreeExpand);
        topen_kind(&mut m, "svc", 4, Some(2), NodeKind::Tool, "Edit");
        assert_eq!(
            node_ids(&m),
            vec![1, 2, 3, 4],
            "the opened agent stays open"
        );

        let mut m = model();
        topen_kind(&mut m, "svc", 1, None, NodeKind::Sandbox, "sandbox");
        topen_kind(&mut m, "svc", 2, Some(1), NodeKind::Workflow, "wf");
        topen_kind(&mut m, "svc", 3, Some(2), NodeKind::Agent, "agent");
        tree_shown(&mut m);
        m.apply_intent(UiIntent::TreeCursorDown);
        m.apply_intent(UiIntent::TreeCollapse);
        topen_kind(&mut m, "svc", 4, Some(2), NodeKind::Agent, "agent-2");
        assert_eq!(node_ids(&m), vec![1, 2], "the folded workflow stays folded");
    }

    #[test]
    fn h_and_l_collapse_expand_and_step_through_the_tree() {
        // Directional keys: `l` on an expanded parent steps to its first child; `h`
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
        // `L`/`H`: collapse-all folds every parent (only the root row survives),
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
    fn tree_cursor_moves_clamp_at_the_ends() {
        // `j`/`k`/`g`/`G`: the cursor steps between rows and clamps at both ends;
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

    /// Counts the body (non-node) rows in a service's visible walk.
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
                                                  // No body until toggled (leaf 2 is Running, not
                                                  // failed).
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

    /// The row a node id lands on in the full visible walk (nodes + interleaved bodies) — the
    /// space the scroll `top` indexes.
    fn node_row(m: &DashboardModel, id: u64) -> usize {
        m.tree_rows()
            .iter()
            .position(|r| matches!(r, treeview::TreeVisibleRow::Node(n) if n.id == id))
            .unwrap()
    }

    #[test]
    fn tree_follow_engages_freezes_and_re_engages() {
        // The tree opens following: a node opening below the viewport scrolls into view with
        // no keypress. A manual `j`/`k`/`g` disengages follow and freezes the viewport, which
        // a new node then leaves alone; `G` jumps the cursor to the frontier and re-engages;
        // `f` freezes exactly where the view was looking (no jump), pins the cursor to the
        // frontier, and a second `f` re-engages. A completed run opens following too, but
        // anchored static at its tail — there is no frontier to chase, so it never thrashes.
        use UiIntent::*;
        let visible = |m: &DashboardModel, id: u64| {
            let (row, top) = (node_row(m, id), m.tree_scroll_top());
            row >= top && row < top + 4
        };
        let mut m = model();
        topen(&mut m, "svc", 1, None, "root");
        for c in 2..=6 {
            topen(&mut m, "svc", c, Some(1), &format!("child-{c}"));
        }
        tree_shown(&mut m);
        m.set_tree_viewport(4);
        assert!(
            m.ui.tree_scroll().is_following(),
            "a fresh tree opens following"
        );
        topen(&mut m, "svc", 7, Some(1), "child-7");
        assert!(visible(&m, 7), "following reveals the new frontier");

        for key in [TreeCursorDown, TreeCursorUp, TreeFirst] {
            m.apply_intent(TreeFollowFrontier);
            m.apply_intent(key.clone());
            assert!(
                !m.ui.tree_scroll().is_following(),
                "{key:?} disengages follow"
            );
        }
        let frozen = m.tree_scroll_top();
        topen(&mut m, "svc", 8, Some(1), "child-8");
        assert_eq!(
            m.tree_scroll_top(),
            frozen,
            "a frozen viewport does not chase"
        );
        m.apply_intent(TreeFollowFrontier);
        assert!(m.ui.tree_scroll().is_following());
        assert_eq!(m.ui.tree_cursor, Some(8), "G lands on the frontier");
        assert!(visible(&m, 8));

        let looked_at = m.tree_scroll_top();
        m.apply_intent(TreeFirst);
        m.apply_intent(TreeFollowFrontier);
        m.apply_intent(TreeFollowToggle);
        assert!(!m.ui.tree_scroll().is_following(), "f disengages follow");
        assert_eq!(
            m.tree_scroll_top(),
            looked_at,
            "f freezes where the view looked"
        );
        assert_eq!(
            m.ui.tree_cursor,
            Some(8),
            "f pins the cursor to the frontier"
        );
        m.apply_intent(TreeFollowToggle);
        assert!(m.ui.tree_scroll().is_following(), "a second f re-engages");

        let mut done = model();
        topen(&mut done, "svc", 1, None, "root");
        for c in 2..=9 {
            topen(&mut done, "svc", c, Some(1), &format!("child-{c}"));
        }
        for id in (1..=9).rev() {
            tclose(&mut done, "svc", id, afkd_engine::trace::NodeStatus::Ok);
        }
        done.apply_intent(TreeOpen);
        done.set_tree_viewport(4);
        assert!(done.ui.tree_scroll().is_following());
        assert_eq!(done.tree_scroll_top(), 9 - 4, "anchored at the tail");
        tpush(&mut done, "svc", None, "an unrelated log line");
        assert_eq!(done.tree_scroll_top(), 9 - 4, "and it never thrashes");
    }

    #[test]
    fn the_frontier_is_the_newest_visible_node() {
        // Follow rides the greatest id the tree shows: an expanded agent's newest tool, not
        // the still-running agent; the tool still, once it closes with nothing newer (no snap
        // back); the workflow's next node once the agent ends; and, when the newest node is
        // hidden under a collapsed agent, that agent — its nearest visible ancestor — never an
        // expanded sibling's visible tool.
        use afkd_engine::trace::{NodeKind, NodeStatus};
        fn agent_and_tool(m: &mut DashboardModel) {
            topen_kind(m, "svc", 1, None, NodeKind::Workflow, "wf");
            topen_kind(m, "svc", 2, Some(1), NodeKind::Agent, "agent");
            topen(m, "svc", 3, Some(2), "tool-3");
            tclose(m, "svc", 3, NodeStatus::Ok);
        }
        fn a_newer_tool(m: &mut DashboardModel) {
            agent_and_tool(m);
            topen(m, "svc", 4, Some(2), "tool-4");
        }
        fn the_next_node(m: &mut DashboardModel) {
            agent_and_tool(m);
            tclose(m, "svc", 2, NodeStatus::Ok);
            topen(m, "svc", 4, Some(1), "next-node");
        }
        fn two_agents(m: &mut DashboardModel) {
            topen_kind(m, "svc", 1, None, NodeKind::Workflow, "wf");
            topen_kind(m, "svc", 2, Some(1), NodeKind::Agent, "agent-A");
            topen(m, "svc", 3, Some(2), "a-tool-3");
            topen(m, "svc", 4, Some(2), "a-tool-4");
            topen_kind(m, "svc", 5, Some(1), NodeKind::Agent, "agent-B");
            topen(m, "svc", 6, Some(5), "b-tool-6");
            topen(m, "svc", 7, Some(2), "a-tool-7");
        }
        // (case, the run, the agents' folds → the frontier).
        type Case<'a> = (&'a str, fn(&mut DashboardModel), &'a [(u64, bool)], u64);
        let cases: [Case; 4] = [
            ("the newest tool", a_newer_tool, &[(2, false)], 4),
            ("a closed tool holds", agent_and_tool, &[(2, false)], 3),
            ("the next node", the_next_node, &[(2, false)], 4),
            (
                "a collapsed ancestor",
                two_agents,
                &[(2, true), (5, false)],
                2,
            ),
        ];
        for (case, run, folds, want) in cases {
            let mut m = model();
            run(&mut m);
            m.apply_intent(UiIntent::TreeOpen);
            m.ui.tree_overrides.extend(folds.iter().copied());
            m.set_tree_viewport(6);
            assert_eq!(
                m.tree_frontier(&m.tree_rows()).map(|(_, id)| id),
                Some(want),
                "{case}"
            );
            let (row, top) = (node_row(&m, want), m.tree_scroll_top());
            assert!(
                row >= top && row < top + 6,
                "{case}: the frontier is in view"
            );
        }
    }

    #[test]
    fn a_fold_keeps_the_node_and_its_children_in_view() {
        // Expanding a node anchors it to the viewport's top, so it and as many children as fit
        // show below it — even from the bottom row, where a plain cursor clamp would leave the
        // children off-screen. Collapsing one keeps it on screen with the cursor on it.
        // (`leaves` top-level leaves, then a parent over three children → the rows in view
        // after the parent folds and unfolds, and after a final fold).
        let in_view = |m: &DashboardModel| -> Vec<u64> {
            let top = m.tree_scroll_top();
            m.tree_node_rows()
                .iter()
                .skip(top)
                .take(4)
                .map(|r| r.id)
                .collect()
        };
        for (leaves, unfolded) in [
            (0, vec![1, 2, 3, 4]),
            (3, vec![4, 5, 6, 7]),
            (5, vec![6, 7, 8, 9]),
        ] {
            let mut m = model();
            let parent = leaves + 1;
            for leaf in 1..=leaves {
                topen(&mut m, "svc", leaf, None, &format!("leaf-{leaf}"));
            }
            topen(&mut m, "svc", parent, None, "parent");
            for c in parent + 1..=parent + 3 {
                topen(&mut m, "svc", c, Some(parent), &format!("child-{c}"));
            }
            tree_shown(&mut m);
            m.set_tree_viewport(4);
            for _ in 0..leaves {
                m.apply_intent(UiIntent::TreeCursorDown);
            }
            m.apply_intent(UiIntent::TreeToggleCollapse);
            m.apply_intent(UiIntent::TreeToggleCollapse);
            assert_eq!(in_view(&m), unfolded, "{leaves} leaves above: unfolded");
            m.apply_intent(UiIntent::TreeToggleCollapse);
            assert_eq!(
                m.ui.tree_cursor,
                Some(parent),
                "{leaves} leaves above: folded"
            );
            assert!(
                in_view(&m).contains(&parent),
                "{leaves} leaves above: folded"
            );
        }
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
    fn each_pane_owns_its_nav_and_its_scroll() {
        // ADR-0071: the nav keys drive the **shown** pane only — a log key cannot scroll the
        // hidden log, nor a tree key move the hidden tree's cursor — and each pane keeps its own
        // scroll across focus toggles: a frozen log stays frozen where it was left while the
        // tree follows its frontier.
        let mut m = model();
        m.set_log_content_width(80);
        topen(&mut m, "svc", 1, None, "greet");
        topen(&mut m, "svc", 2, Some(1), "tools/bcx");
        for i in 0..40 {
            tpush(&mut m, "svc", Some(1), &format!("line {i}"));
        }
        m.set_log_viewport(5);
        m.apply_intent(UiIntent::TreeOpen); // the log shown
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.ui.tree_cursor, Some(1), "a tree key is inert on the log");
        m.apply_intent(UiIntent::LogScrollUp);
        let frozen = m.ui.log_scroll().clone();
        assert!(
            matches!(frozen, LogScroll::Frozen { .. }),
            "the log scrolled"
        );

        m.apply_intent(UiIntent::RunFocusToggle); // the tree shown
        assert!(
            m.ui.tree_scroll().is_following(),
            "the tree follows its frontier"
        );
        m.apply_intent(UiIntent::TreeCursorDown);
        assert_eq!(m.ui.tree_cursor, Some(2), "the tree key moves the cursor");
        m.apply_intent(UiIntent::LogScrollDown);
        assert_eq!(m.ui.log_scroll(), &frozen, "a log key is inert on the tree");

        m.apply_intent(UiIntent::RunFocusToggle); // the log again
        assert_eq!(m.ui.log_scroll(), &frozen, "still frozen where it was left");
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
    fn agent_finished_adds_only_confirmed_usage_onto_the_baseline() {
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

    /// The facts one fold can move on a card, the instants as offsets from the launch — or
    /// `None` when the board holds no such card.
    #[derive(Debug, Clone, PartialEq)]
    struct Folded {
        badge: Badge,
        counts: (u64, u64, u64),
        breadcrumb: String,
        flags: (bool, bool),
        last_error: Option<String>,
        last_run: Option<(LastRunOutcome, Duration)>,
        busy_total: Duration,
        in_flight: bool,
        started_at: Option<Duration>,
    }

    fn folded(m: &DashboardModel, name: &str) -> Option<Folded> {
        let c = m.cards.iter().find(|c| c.name == name)?;
        Some(Folded {
            badge: c.badge,
            counts: (c.runs, c.fail, c.errors),
            breadcrumb: c.breadcrumb.clone(),
            flags: (c.orphan, c.stale),
            last_error: c.last_error.clone(),
            last_run: c.last_run.map(|run| (run.outcome, run.duration)),
            busy_total: c.busy_total,
            in_flight: c.in_flight_since.is_some(),
            started_at: c.started_at.map(|at| at - m.started),
        })
    }

    #[test]
    fn each_event_folds_its_one_transition() {
        // The fold, one `ServiceEvent` sequence per row (each event a second after the last)
        // over the seeded `svc`. A seeded card is `Starting` until armed. A run is `Busy` in
        // flight and back to `Idle` on its close, counting it, recording its outcome, carried
        // duration and wall time — a failure too, with its reason as breadcrumb and last
        // error — and a new run starts on a clean breadcrumb and adds nothing yet. A swallowed
        // diagnostic counts an error and moves no state, not even a busy one. A crash (an init
        // fault) is the terminal alarm, not a failed run. Orphaning and staling flag a card
        // without touching its badge; adopting and re-arming clear them. A restart re-anchors
        // the start. An event for a service the board never seeded folds to nothing, and a
        // drop removes the card.
        let s = Duration::from_secs;
        let svc = || "svc".to_string();
        let seed = Folded {
            badge: Badge::Starting,
            counts: (0, 0, 0),
            breadcrumb: String::new(),
            flags: (false, false),
            last_error: None,
            last_run: None,
            busy_total: Duration::ZERO,
            in_flight: false,
            started_at: Some(Duration::ZERO),
        };
        let started = ServiceEvent::RunStarted { service: svc() };
        let ok = ServiceEvent::RunOk {
            service: svc(),
            elapsed: s(4),
        };
        let failed = ServiceEvent::RunFailed {
            service: svc(),
            reason: "boom".into(),
            elapsed: s(3),
        };
        let errored = ServiceEvent::Errored {
            service: svc(),
            reason: "afkd: board unreachable".into(),
        };
        let armed = ServiceEvent::Armed { service: svc() };
        let lane_wait = ServiceEvent::RunQueueWaiting {
            service: svc(),
            queue: "ops.重い".into(),
        };
        let lane_entered = ServiceEvent::RunQueueEntered { service: svc() };
        let ghost = ServiceSpec {
            trigger_label: "interval 2h".into(),
            group: "new".into(),
            ..ServiceSpec::default()
        };
        let cases: Vec<(&str, Vec<ServiceEvent>, Option<Folded>)> = vec![
            ("the seed", vec![], Some(seed.clone())),
            (
                "armed",
                vec![armed.clone()],
                Some(Folded {
                    badge: Badge::Idle,
                    ..seed.clone()
                }),
            ),
            (
                "a run in flight",
                vec![started.clone()],
                Some(Folded {
                    badge: Badge::Busy,
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "a step",
                vec![ServiceEvent::StepEntered {
                    service: svc(),
                    breadcrumb: "▶ coder".into(),
                }],
                Some(Folded {
                    breadcrumb: "▶ coder".into(),
                    ..seed.clone()
                }),
            ),
            (
                "a run ok",
                vec![started.clone(), ok.clone()],
                Some(Folded {
                    badge: Badge::Idle,
                    counts: (1, 0, 0),
                    last_run: Some((LastRunOutcome::Ok, s(4))),
                    busy_total: s(4),
                    ..seed.clone()
                }),
            ),
            (
                "a run failed",
                vec![started.clone(), failed.clone()],
                Some(Folded {
                    badge: Badge::Idle,
                    counts: (1, 1, 0),
                    breadcrumb: "boom".into(),
                    last_error: Some("boom".into()),
                    last_run: Some((LastRunOutcome::Failed, s(3))),
                    busy_total: s(3),
                    ..seed.clone()
                }),
            ),
            (
                "two runs, a third in flight",
                vec![
                    started.clone(),
                    ok.clone(),
                    started.clone(),
                    failed.clone(),
                    started.clone(),
                ],
                Some(Folded {
                    badge: Badge::Busy,
                    counts: (2, 1, 0),
                    last_error: Some("boom".into()),
                    last_run: Some((LastRunOutcome::Failed, s(3))),
                    busy_total: s(7),
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "a diagnostic",
                vec![errored.clone()],
                Some(Folded {
                    counts: (0, 0, 1),
                    breadcrumb: "afkd: board unreachable".into(),
                    last_error: Some("afkd: board unreachable".into()),
                    ..seed.clone()
                }),
            ),
            (
                "a diagnostic mid-run, after a failure",
                vec![
                    started.clone(),
                    failed.clone(),
                    started.clone(),
                    errored.clone(),
                ],
                Some(Folded {
                    badge: Badge::Busy,
                    counts: (1, 1, 1),
                    breadcrumb: "afkd: board unreachable".into(),
                    last_error: Some("afkd: board unreachable".into()),
                    last_run: Some((LastRunOutcome::Failed, s(3))),
                    busy_total: s(3),
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "an init fault",
                vec![ServiceEvent::Crashed {
                    service: svc(),
                    reason: "init failed: boom".into(),
                    poisoned: false,
                }],
                Some(Folded {
                    badge: Badge::Crashed,
                    counts: (0, 0, 1),
                    breadcrumb: "init failed: boom".into(),
                    last_error: Some("init failed: boom".into()),
                    ..seed.clone()
                }),
            ),
            (
                "parked at boot",
                vec![ServiceEvent::Paused {
                    service: svc(),
                    paused: true,
                }],
                Some(Folded {
                    badge: Badge::Stopped,
                    ..seed.clone()
                }),
            ),
            (
                "a drain reaches a busy card",
                vec![started.clone(), ServiceEvent::Draining { service: svc() }],
                Some(Folded {
                    badge: Badge::Stopping,
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "a run's block waits on a lane",
                vec![started.clone(), lane_wait.clone()],
                Some(Folded {
                    badge: Badge::Queued,
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "a run's block takes its place",
                vec![started.clone(), lane_wait.clone(), lane_entered.clone()],
                Some(Folded {
                    badge: Badge::Busy,
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "a run ends while its block waits",
                vec![started.clone(), lane_wait.clone(), failed.clone()],
                Some(Folded {
                    badge: Badge::Idle,
                    counts: (1, 1, 0),
                    breadcrumb: "boom".into(),
                    last_error: Some("boom".into()),
                    last_run: Some((LastRunOutcome::Failed, s(3))),
                    busy_total: s(3),
                    ..seed.clone()
                }),
            ),
            (
                "a lane wait with no run in flight",
                vec![armed.clone(), lane_wait.clone(), lane_entered.clone()],
                Some(Folded {
                    badge: Badge::Idle,
                    ..seed.clone()
                }),
            ),
            (
                "orphaned and staled mid-run",
                vec![
                    armed.clone(),
                    started.clone(),
                    ServiceEvent::Orphaned { service: svc() },
                    ServiceEvent::Staled { service: svc() },
                ],
                Some(Folded {
                    badge: Badge::Busy,
                    flags: (true, true),
                    in_flight: true,
                    ..seed.clone()
                }),
            ),
            (
                "adopted and re-armed",
                vec![
                    ServiceEvent::Orphaned { service: svc() },
                    ServiceEvent::Staled { service: svc() },
                    ServiceEvent::Adopted { service: svc() },
                    armed.clone(),
                ],
                Some(Folded {
                    badge: Badge::Idle,
                    ..seed.clone()
                }),
            ),
            (
                "a restart",
                vec![armed.clone(), ServiceEvent::Starting { service: svc() }],
                Some(Folded {
                    started_at: Some(s(1)),
                    ..seed.clone()
                }),
            ),
            (
                "events for a service never seeded",
                vec![
                    ServiceEvent::RunOk {
                        service: "ghost".into(),
                        elapsed: s(1),
                    },
                    ServiceEvent::Changed {
                        service: "ghost".into(),
                        spec: ghost,
                    },
                    ServiceEvent::Orphaned {
                        service: "ghost".into(),
                    },
                    ServiceEvent::Dropped {
                        service: "ghost".into(),
                    },
                ],
                Some(seed.clone()),
            ),
            (
                "dropped",
                vec![ServiceEvent::Dropped { service: svc() }],
                None,
            ),
        ];
        for (case, events, want) in cases {
            let mut m = model();
            for (i, event) in events.into_iter().enumerate() {
                m.apply(event, m.started + s(i as u64));
            }
            assert_eq!(folded(&m, "svc"), want, "{case}");
            assert_eq!(
                m.cards.len(),
                usize::from(want.is_some()),
                "{case}: no phantom card"
            );
        }

        // A reload's added service lands as a stopped card that can start, with its spec.
        let mut m = model();
        m.apply(
            ServiceEvent::Added {
                service: "fresh".into(),
                spec: ServiceSpec {
                    trigger_label: "interval 5s".into(),
                    trigger_detail: "interval · every 5s".into(),
                    confined: true,
                    group: "grp".into(),
                    icon: "📁".into(),
                    ..ServiceSpec::default()
                },
            },
            m.started,
        );
        let c = card(&m, "fresh");
        assert_eq!(
            (c.badge, c.trigger_label.as_str(), c.trigger_detail.as_str()),
            (Badge::Stopped, "interval 5s", "interval · every 5s")
        );
        assert_eq!(
            (c.confined, c.group.as_str(), c.icon.as_str()),
            (true, "grp", "📁")
        );

        // A log line for a service never seeded is dropped too.
        m.apply_log(log_line("ghost", "x"));
        assert!(m.cards.iter().all(|c| c.name != "ghost"));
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
    fn a_crash_counts_once_per_alarm() {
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
    fn only_the_reclaim_clears_the_poison_bit() {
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
    fn the_confirm_modal_opens_only_on_targets() {
        // The verb-carrying confirm surface (ADR-0026) keeps `is_confirming ⟺ Some`: a request
        // with no targets opens nothing; one with targets captures the verb (a run's own
        // skipped count included) and the target set; `take_confirm` hands them back and
        // closes the modal, and `cancel_confirm` closes it without acting.
        let mut m = five();
        m.request_confirm(ConfirmVerb::Force, Vec::new());
        assert!(!m.is_confirming(), "an empty request opens no modal");
        let targets = vec!["deploy_stage".to_string(), "nightly_docs".to_string()];
        m.request_confirm(ConfirmVerb::Run { skipped: 2 }, targets.clone());
        let pending = m.pending_confirm().expect("the modal is up");
        assert_eq!(
            (&pending.verb, &pending.targets),
            (&ConfirmVerb::Run { skipped: 2 }, &targets)
        );
        let taken = m.take_confirm().expect("the modal was up");
        assert_eq!(taken.targets, targets);
        assert!(!m.is_confirming(), "take closes the modal");
        m.request_confirm(ConfirmVerb::Force, vec!["deploy_stage".into()]);
        m.cancel_confirm();
        assert!(
            !m.is_confirming() && m.pending_confirm().is_none(),
            "cancel closes it"
        );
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
                spec: ServiceSpec {
                    trigger_label: "interval 2h".into(),
                    trigger_detail: "interval · every 2h".into(),
                    confined: true,
                    group: "new".into(),
                    icon: "🚀".into(),
                    ..ServiceSpec::default()
                },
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
        // Over a realistic mixed board: three members of one wide-glyph, package-qualified lane
        // at different badges, one member of a *different* lane, and one lane-less card. Two
        // of the three arrive on their lane by different seams — a config `Changed` and a
        // live `Queued` husk fold — because the two are what a real board holds and the fold
        // must not care which one wrote the name.
        let lane = "ops.媒体-gpu";
        let mut m = DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            ["render", "encode", "thumbs", "mailer", "solo"]
                .map(|n| CardModel::seed(n, "manual", false))
                .to_vec(),
        );
        let t = m.started;
        let on_lane =
            |m: &mut DashboardModel, service: &str, queue: &str, capacity: Option<u32>| {
                m.apply(
                    ServiceEvent::Changed {
                        service: service.into(),
                        spec: ServiceSpec {
                            trigger_label: "manual".into(),
                            queue: queue.into(),
                            queue_priority: "normal".into(),
                            queue_capacity: capacity,
                            ..ServiceSpec::default()
                        },
                    },
                    t,
                );
            };
        on_lane(&mut m, "render", lane, Some(1));
        on_lane(&mut m, "encode", lane, Some(1));
        // `thumbs` learns the same lane from a live `Queued` event and never saw config
        // metadata, so its capacity starts at the degraded `None`.
        m.apply(
            ServiceEvent::Queued {
                service: "thumbs".into(),
                queue: lane.into(),
            },
            t,
        );
        // A second lane, and a card on none at all — neither may move.
        on_lane(&mut m, "mailer", "ops.mail", Some(2));
        let badge_before: Vec<Badge> = m.cards.iter().map(|c| c.badge).collect();

        m.apply(
            ServiceEvent::QueueCapacity {
                queue: lane.into(),
                capacity: 3,
            },
            t,
        );

        for name in ["render", "encode", "thumbs"] {
            assert_eq!(
                card(&m, name).queue_capacity,
                Some(3),
                "`{name}` reads the lane's new capacity"
            );
        }
        assert_eq!(
            card(&m, "mailer").queue_capacity,
            Some(2),
            "a card on another lane is untouched"
        );
        assert_eq!(
            card(&m, "solo").queue_capacity,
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
            ServiceEvent::QueueCapacity {
                queue: "ops.gone".into(),
                capacity: 9,
            },
            t,
        );
        assert_eq!(card(&m, "render").queue_capacity, Some(3));
        assert_eq!(m.cards.len(), 5, "no phantom card was created");

        // …and an empty lane name never matches the lane-less cards, which would otherwise be
        // the one string that folds onto every unqueued service at once.
        m.apply(
            ServiceEvent::QueueCapacity {
                queue: String::new(),
                capacity: 7,
            },
            t,
        );
        assert_eq!(
            card(&m, "solo").queue_capacity,
            None,
            "an empty lane name is not a wildcard over the unqueued"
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
    fn every_badge_gates_its_keys() {
        // The predicates the keys, the header tally and the busy lens read, over every badge
        // through an **exhaustive `match`** — so a ninth badge fails to compile here until it
        // is given a side, rather than silently defaulting to the hidden one. A service still
        // running its `init` has a live `StopToken`, so `x` reaches it; a lane-blocked or
        // checking card's run is already pending, so `t` does not; only `Idle` can run, only
        // the terminal pair can start. `is_working` (the lens: a command of the service's own
        // in flight) parts from `is_alive` (the `up` tally) both ways round, which is why it
        // is a function of its own.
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
            // (alive, can start, can stop, can run, working)
            let want = match badge {
                Badge::Starting => (true, false, true, false, true),
                Badge::Idle => (true, false, true, true, false),
                Badge::Queued | Badge::Checking => (true, false, true, false, false),
                Badge::Busy => (true, false, true, false, true),
                // Already stopping: a second `x` is the force-stop, gated elsewhere.
                Badge::Stopping => (true, false, false, false, true),
                Badge::Stopped | Badge::Crashed => (false, true, false, false, false),
            };
            let got = (
                badge.is_alive(),
                badge.can_start(),
                badge.can_stop(),
                badge.can_run(),
                badge.is_working(),
            );
            assert_eq!(got, want, "{badge:?}");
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
                queue: "ops.heavy".into(),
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
    fn a_checks_close_settles_only_a_card_still_checking() {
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
        // `boot_renders_flat_with_the_cursor_on_the_first_service`, not here.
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
    fn the_grouped_tree_flattens_in_config_order() {
        // ADR-0066: groups appear in first-member config order (a namespace-derived one like
        // any other), members keep config order and the last carries `last`, and a header
        // counts its members — the very set its rollup folds and a group op fans over. A card
        // with no group is a top-level peer row at depth 0 with no header and no synthetic
        // bucket, in its own config slot: written between two groups' services, it lands
        // between their headers. The service rows of the open tree are `visible_cards()`,
        // once each, in config order.
        let mut loose = grouped();
        loose.cards.push(CardModel::seed("loose", "manual", false));
        let mut between = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            ["ops.a", "loose", "ops.b", "web.c"]
                .map(|name| CardModel::seed(name, "manual", false))
                .to_vec(),
        );
        for (card, group) in between.cards.iter_mut().zip(["ops", "", "ops", "web"]) {
            card.group = group.to_string();
        }
        between.apply_intent(UiIntent::ViewToggle);
        expand_every_group(&mut between);
        let mut board = grouped_board();
        expand_every_group(&mut board);
        let cases = [
            (
                "two groups",
                grouped(),
                vec![
                    "G web.conf d0 (2) last",
                    "S s1 d1",
                    "S s2 d1 last",
                    "G workers.conf d0 (1) last",
                    "S s3 d1 last",
                ],
            ),
            (
                "a top-level card",
                loose,
                vec![
                    "G web.conf d0 (2) last",
                    "S s1 d1",
                    "S s2 d1 last",
                    "G workers.conf d0 (1) last",
                    "S s3 d1 last",
                    "S loose d0 last",
                ],
            ),
            (
                "a top-level card between groups",
                between,
                vec![
                    "G ops d0 (2) last",
                    "S ops.a d1",
                    "S ops.b d1 last",
                    "S loose d0 last",
                    "G web d0 (1) last",
                    "S web.c d1 last",
                ],
            ),
            (
                "the grouped board",
                board.clone(),
                vec![
                    "G afkd d0 (3) last",
                    "S afkd.builder d1",
                    "S afkd.critic d1",
                    "S afkd.top d1 last",
                    "S loose d0 last",
                    "G backup d0 (1) last",
                    "S backup.夜間 d1 last",
                    "G selfdev d0 (1) last",
                    "S selfdev.standalone d1 last",
                ],
            ),
        ];
        for (case, m, want) in cases {
            assert_eq!(shape(&m.visible_rows()), want, "{case}");
        }
        let services: Vec<String> = board
            .visible_rows()
            .iter()
            .filter_map(|r| match r {
                VisibleRow::Service { card, .. } => Some(card.name.clone()),
                _ => None,
            })
            .collect();
        let cards: Vec<String> = board.visible_cards().map(|c| c.name.clone()).collect();
        assert_eq!(services, cards);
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
                    capacity,
                    held,
                    waiting,
                } => format!("Q {lane} c{} h{held} w{waiting}", lane_capacity(*capacity)),
            })
            .collect()
    }

    /// Expands every group (`L`), the starting point for the grouped tests that need the
    /// whole tree on screen.
    fn expand_every_group(m: &mut DashboardModel) {
        m.apply_intent(UiIntent::GroupExpandAll);
    }

    #[test]
    fn collapsing_a_header_hides_its_members_and_their_peeks() {
        // Folding a header hides every member — and a member's open peek with it, not
        // just the service rows — and expanding it restores the group exactly. A re-render
        // is identical, so the shape is a function of the collapse set, not of how often it
        // was drawn.
        let mut m = grouped_board();
        expand_every_group(&mut m);
        m.ui.toggle_peek("afkd.critic".to_string());
        let open = shape(&m.visible_rows());
        assert!(
            open.iter().any(|row| row.starts_with("P ")),
            "the open group shows the member's peek: {open:?}"
        );
        m.ui.set_collapsed("afkd".to_string(), true);
        assert_eq!(
            shape(&m.visible_rows()),
            [
                "G afkd d0 (3) collapsed last",
                "S loose d0 last",
                "G backup d0 (1) last",
                "S backup.夜間 d1 last",
                "G selfdev d0 (1) last",
                "S selfdev.standalone d1 last",
            ],
            "a collapsed header hides its members and their peeks"
        );
        // `visible_rows` is a pure read of `&self`, so the shape is a function of the collapse
        // set alone; that it does not depend on how often it was drawn is proven below by the
        // fold→unfold round trip landing back on `open`, not by comparing a call to itself.
        m.ui.set_collapsed("afkd".to_string(), false);
        assert_eq!(shape(&m.visible_rows()), open, "expanding restores exactly");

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

        // The collapse set keys on the group's package name, so folding `selfdev` hides
        // its member alone and `afkd` stays open.
        let mut m = grouped_board();
        expand_every_group(&mut m);
        m.ui.set_collapsed("selfdev".to_string(), true);
        let rows = shape(&m.visible_rows());
        assert!(
            rows.contains(&"S afkd.top d1 last".to_string()),
            "another group stays open: {rows:?}"
        );
        assert!(
            rows.contains(&"G selfdev d0 (1) collapsed last".to_string()),
            "the named group folds: {rows:?}"
        );
        assert!(
            !rows.contains(&"S selfdev.standalone d1 last".to_string()),
            "the folded group's member is hidden: {rows:?}"
        );
    }

    #[test]
    fn bulk_folds_reshape_the_tree_under_a_resting_cursor() {
        // `H` folds every group to its header and `L` opens every one; the cursor is a row
        // identity, so a member `H` hides re-settles on its own header (not on whatever row
        // inherited its index) and a header `L` shifts down stays on that header. Bulk folds
        // write only the group set, never the run tree's per-service state.
        use UiIntent::*;
        // (case, the row the cursor rests on, the folds → the rows, the cursor's row).
        type Case<'a> = (&'a str, &'a str, &'a [UiIntent], Vec<&'a str>, &'a str);
        let cases: [Case; 2] = [
            (
                "H under a member",
                "service s1 ",
                &[GroupCollapseAll],
                vec![
                    "G web.conf d0 (2) collapsed last",
                    "G workers.conf d0 (1) collapsed last",
                ],
                "G web.conf d0 (2) collapsed last",
            ),
            (
                "H then L under a header",
                "group workers.conf ",
                &[GroupCollapseAll, GroupExpandAll],
                vec![
                    "G web.conf d0 (2) last",
                    "S s1 d1",
                    "S s2 d1 last",
                    "G workers.conf d0 (1) last",
                    "S s3 d1 last",
                ],
                "G workers.conf d0 (1) last",
            ),
        ];
        for (case, resting, folds, rows, cursor) in cases {
            let mut m = grouped();
            select_row(&mut m, resting);
            for fold in folds {
                m.apply_intent(fold.clone());
            }
            let shaped = shape(&m.visible_rows());
            assert_eq!(
                (&shaped, shaped[m.selected_index()].as_str()),
                (&rows.iter().map(|r| r.to_string()).collect(), cursor),
                "{case}"
            );
            assert!(
                m.ui.tree_overrides.is_empty() && m.ui.tree_body_expanded.is_empty(),
                "{case}"
            );
        }

        // The grouped board's middle member `afkd.critic` sits on the row `backup`'s header
        // takes once every group folds — the case an index-keyed cursor gets wrong.
        let mut m = grouped_board();
        expand_every_group(&mut m);
        select_row(&mut m, "service afkd.critic ");
        m.apply_intent(GroupCollapseAll);
        assert_eq!(
            shape(&m.visible_rows())[m.selected_index()],
            "G afkd d0 (3) collapsed last"
        );
    }

    #[test]
    fn a_header_rolls_up_its_members() {
        // A crash (and the activity/in-flight facets) on a member surfaces on the header
        // that hides it, while a sibling group's header stays clean — health is the one thing
        // that must survive a collapse (ADR-0064).
        let mut m = grouped_board();
        let now = Instant::now();
        let card = m.card_mut("afkd.critic").unwrap();
        card.badge = Badge::Crashed;
        card.last_activity_at = Some(now);
        card.in_flight_since = Some(now);
        let rollup = m.group_rollup("afkd");
        assert!(rollup.any_crashed, "afkd rolls up the crash");
        assert_eq!(rollup.latest_activity, Some(now), "afkd rolls up activity");
        assert_eq!(
            rollup.oldest_in_flight_since,
            Some(now),
            "afkd rolls up the in-flight instant"
        );
        for path in ["backup", "selfdev"] {
            let clean = m.group_rollup(path);
            assert!(!clean.any_crashed, "{path}: a sibling group stays clean");
            assert_eq!(clean.latest_activity, None);
        }
        // A group is matched whole: `afkdx` is not `afkd`, though one spells the other's
        // prefix, so neither rolls up the other's crash.
        let mut m = grouped_board();
        let mut lookalike = CardModel::seed("afkdx.svc", "manual", false);
        lookalike.group = "afkdx".to_string();
        lookalike.badge = Badge::Crashed;
        m.cards.push(lookalike);
        assert!(m.group_rollup("afkdx").any_crashed);
        assert!(
            !m.group_rollup("afkd").any_crashed,
            "no bare-prefix false match"
        );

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

        // `oldest_in_flight_since` is the EARLIEST member start (the longest-running,
        // = the min instant, not the max), and `None` when nothing is in flight.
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
        // top level
        m.cards[1].group = String::new();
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
    fn selected_targets_are_the_rows_cards() {
        // SelectDown steps across the whole flattened set (group→service→…); a group
        // row yields `selected_card() == None`.
        let mut m = grouped(); // [G web, s1, s2, G workers, s3]
        m.apply_intent(UiIntent::SelectFirst);
        assert_eq!(m.selected_index(), 0);
        assert!(m.selected_card().is_none(), "row 0 is the web.conf header");
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "s1");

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

        // A group operator key on a header fans out over every member — whether the group
        // is expanded or collapsed (a collapse hides rows, never targets) — and never leaks
        // into a sibling group.
        let mut m = grouped_board();
        expand_every_group(&mut m);
        for collapsed in [false, true] {
            m.ui.set_collapsed("afkd".to_string(), collapsed);
            let idx = m
                .visible_rows()
                .iter()
                .position(|r| matches!(r, VisibleRow::Group { name: "afkd", .. }))
                .expect("the header is always visible");
            m.select_index(idx);
            let targets: Vec<&str> = m
                .selected_targets()
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            assert_eq!(
                targets,
                ["afkd.builder", "afkd.critic", "afkd.top"],
                "collapsed={collapsed}"
            );
        }
        // A sibling group targets only its own member, not `afkd`'s.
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
            ["selfdev.standalone"]
        );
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

    /// Opens `service`'s activity peek without needing the cursor on it — the fold a `Space`
    /// (or a restored [`ViewState`]) leaves — and refreshes the snapshot, so its block renders.
    fn open_peek(m: &mut DashboardModel, service: &str) {
        m.ui.toggle_peek(service.to_string());
        m.refresh_peek();
    }

    /// Grows `service`'s peek block from the one-row [`PEEK_EMPTY`] placeholder to a full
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

    /// Shrinks `service`'s peek back to the one-row placeholder by clearing the run it was
    /// showing — the empty half of the empty→N→empty cycle a heartbeat refresh walks when a
    /// service's run is replaced by a shorter one. The peek stays **open**.
    fn shrink_peek(m: &mut DashboardModel, service: &str) {
        m.card_mut(service).expect("a seeded service").trace = TraceTree::default();
        m.refresh_peek();
    }

    #[test]
    fn peek_shows_last_n_activity_lines_not_raw_stdout() {
        // Expanding a busy service shows its run's active branch — the `wf`
        // ancestor row then its newest `PEEK_LINES` **activity** children as `<kind-glyph>
        // <label>`, oldest child dropped — and never a raw stdout log line (that lives in
        // `card.log`, a separate ring). The ancestor row is always shown; the 5-cap is the leaf
        // level only.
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
    fn peek_rows_grow_the_domain_but_are_never_selected() {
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
    fn a_peek_resizing_above_the_cursor_never_moves_it() {
        // The cursor is a row *identity*: while `s1`'s peek above it walks every edge a
        // heartbeat, another client's restored view or a rerun drives — opened on the empty
        // placeholder, grown to a full wide/unicode branch, emptied again, closed and reopened
        // by a restored `ViewState` (never a key on the cursor's row), regrown, then superseded
        // by a rerun's two-row branch — a cursor resting below it, on a service or on a group
        // header, stays on its row while the row's index moves at every edge. A header keeps
        // fanning a group op out to its members.
        use afkd_engine::trace::NodeKind;
        fn restore_peeked(m: &mut DashboardModel, peeked: Vec<String>) {
            let view = ViewState {
                peeked,
                ..m.view_state()
            };
            m.restore_view_state(&view);
            m.refresh_peek();
        }
        type Edge = (&'static str, fn(&mut DashboardModel));
        let edges: [Edge; 7] = [
            ("open on the placeholder", |m| open_peek(m, "s1")),
            ("grow", |m| grow_peek(m, "s1")),
            ("empty", |m| shrink_peek(m, "s1")),
            ("closed by a restored view", |m| restore_peeked(m, vec![])),
            ("reopened by a restored view", |m| {
                restore_peeked(m, vec!["s1".into()])
            }),
            ("regrown", |m| grow_peek(m, "s1")),
            ("a rerun's shorter branch", |m| {
                topen_kind(m, "s1", 8, None, NodeKind::Sandbox, "s1.sandbox");
                topen(m, "s1", 9, Some(8), "restore --from=夜間");
                m.refresh_peek();
            }),
        ];
        for (resting, label) in [
            ("service s2 ", "s2"),
            ("group workers.conf ", "[workers.conf]"),
        ] {
            let mut m = grouped();
            select_row(&mut m, resting);
            let mut rows = vec![m.selected_index()];
            for (edge, apply) in edges {
                apply(&mut m);
                assert_eq!(row_labels(&m)[m.selected_index()], label, "{label}, {edge}");
                rows.push(m.selected_index());
            }
            assert!(
                rows.windows(2).all(|w| w[0] != w[1]),
                "{label}: every edge moved its row: {rows:?}"
            );
            if label == "[workers.conf]" {
                let targets: Vec<&str> = m
                    .selected_targets()
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect();
                assert_eq!(targets, ["s3"]);
            }
        }
    }

    #[test]
    fn a_peeked_service_refreshes_its_peek_in_band_and_only_it() {
        // A busy **peeked** service rebuilds its peek in-band on every fold (the scoped
        // `refresh_peek_for` beside the age stamp), so a heartbeat folds no backlog — there is
        // none. This is the busy-service scaled companion to the single-event lockstep test; the
        // per-event throttle covers *collapsed* services only (see
        // `a_peeked_service_refreshes_its_peek_in_band_and_only_it`).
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

        // After a single trace fold for a **peeked** service, the rendered peek reflects
        // the new node in the same step its `Last Activity` age resets — no 1-frame/heartbeat
        // lag. Assert BOTH cells are current with NO `refresh_peek()` call between the fold and
        // the assertion.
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

        // The `apply_log` sibling call site: a log push never enters the trace-derived peek
        // (raw stdout lives in a separate ring), but it must not stall the peek either. Fold a
        // trace node, then a log line tagged to it, on a peeked service — the peek stays current
        // (reflects the trace node) across the log fold, no heartbeat needed.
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

        // Perf: the scoped refresh must NOT rebuild peeks for a non-peeked service. A busy
        // service folding many events while its peek is **collapsed** short-circuits on the
        // `is_peeked` gate and never builds a snapshot — its `card.peek` stays empty. (Contrast
        // the open peeks above, which do move in-band.)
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
    fn directional_folds_act_on_each_row_kind() {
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

        // (b) Step 2 from a *service* key — `H` hides the cursor's member under its group
        // header, and the cursor renders there without forgetting the member.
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
            "a hidden member resolves onto its group header"
        );

        // (c) Step 3 from a *group* key — the leg a service-only cascade would drop: the
        // cursor is on the `backup` header, `v` flips to flat where no header exists, and it
        // must land on the group's first member rather than snapping positionally (the
        // header's row 5 is `selfdev.standalone` on the flat board).
        let mut m = grouped_board();
        expand_every_group(&mut m);
        select_row(&mut m, "group backup d");
        m.apply_intent(UiIntent::ViewToggle);
        selectable(&m);
        assert_eq!(
            m.selected_card().map(|c| c.name.as_str()),
            Some("backup.夜間"),
            "a header with no row resolves onto its group's first member: {:?}",
            shape(&m.visible_rows())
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
    fn collapsed_group_never_mis_resolves_the_selected_card() {
        // The sharp edge: with a group collapsed, for EVERY starting row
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
    fn boot_renders_flat_with_the_cursor_on_the_first_service() {
        // The *first frame* of a namespaced config — no intent applied, no key pressed — is
        // the flat board (ADR-0066 amendment): one `depth: 0` service row per card, in config
        // order, spelled fully qualified, with no group header anywhere. Over the production boot
        // path (`namespaced_boot` stamps `group` before `seed`) and an adversarial name set: two
        // leaves that collide across namespaces (`lunchbox.refine` / `internal.refine`, which a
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
                "lunchbox.refine",
                "lunchbox.promo",
                "internal.refine",
                "standalone",
                "backup.夜間",
            ],
            "config order, fully qualified — the colliding `refine`s are distinguishable",
        );

        // The boot cursor lands on a **service**, not a group header, so `selected_card()`
        // answers in frame one and every per-service key works without a navigation step.
        let m = namespaced_boot();
        assert_eq!(m.selected_index(), 0);
        assert_eq!(
            m.selected_card().map(|c| c.name.as_str()),
            Some("lunchbox.refine"),
            "boot selects the first config service",
        );
    }

    #[test]
    fn the_view_toggle_round_trips_rows_folds_and_peeks() {
        // `v` flips the overview both ways, and a round trip is the identity: the same rows in
        // the same order, the same collapse and peek sets, the cursor home — the toggle neither
        // reads nor writes the fold. From the boot board the first `v` opens every group
        // (headers and members, the wide-CJK one included) with the cursor riding its service
        // in; an operator's `H` outlives the trip. The flat board is one top-level row per
        // service in config order, a folded group's members included, each peek still right
        // under its own service.
        let round_trip = |m: &mut DashboardModel, case: &str| {
            let before = (fold_shape(m), m.view_state(), m.selected_index());
            m.apply_intent(UiIntent::ViewToggle);
            let flat = fold_shape(m);
            m.apply_intent(UiIntent::ViewToggle);
            assert_eq!(
                (fold_shape(m), m.view_state(), m.selected_index()),
                before,
                "{case}"
            );
            flat
        };
        let mut boot = namespaced_boot();
        let selected = boot.selected_card().map(|c| c.name.clone());
        round_trip(&mut boot, "from the flat boot board");
        boot.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            row_labels(&boot),
            [
                "[lunchbox]",
                "lunchbox.refine",
                "lunchbox.promo",
                "[internal]",
                "internal.refine",
                "standalone",
                "[backup]",
                "backup.夜間",
            ]
        );
        assert_eq!(boot.selected_card().map(|c| c.name.clone()), selected);
        boot.apply_intent(UiIntent::GroupCollapseAll);
        round_trip(&mut boot, "after `H`");
        assert_eq!(
            row_labels(&boot),
            ["[lunchbox]", "[internal]", "standalone", "[backup]"]
        );

        let mut board = grouped_board();
        for path in ["afkd", "selfdev"] {
            select_row(&mut board, &format!("group {path} d"));
            board.apply_intent(UiIntent::ToggleCollapse);
        }
        select_row(&mut board, "service afkd.critic d");
        topen(&mut board, "afkd.critic", 1, None, "cargo test");
        board.apply_intent(UiIntent::ToggleCollapse);
        round_trip(&mut board, "folds and a peek");

        let mut leaves = ambiguous_leaves();
        leaves.apply_intent(UiIntent::GroupExpandAll);
        topen(&mut leaves, "backup.夜間", 1, None, "夜間 バックアップ");
        topen(&mut leaves, "backup.夜間", 2, Some(1), "vacuum --full");
        select_row(&mut leaves, "service backup.夜間 d");
        leaves.apply_intent(UiIntent::ToggleCollapse);
        leaves.apply_intent(UiIntent::SelectFirst);
        leaves.apply_intent(UiIntent::ToggleCollapse); // fold `lunchbox`
        let flat = round_trip(&mut leaves, "the flat board");
        assert_eq!(
            flat,
            [
                "service lunchbox.refine d0 last=true",
                "service lunchbox.promo d0 last=true",
                "service internal.refine d0 last=true",
                "service standalone d0 last=true",
                "service backup.夜間 d0 last=true",
                "peek Some(\"⚙\\u{fe0e} 夜間 バックアップ\") d0",
                "peek Some(\"⚙\\u{fe0e} vacuum --full\") d0",
            ]
        );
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

        // With the groups collapsed the members are hidden, so a boot into grouped view
        // lands on row 0 — the leading group header — not a member. The header is actionable: a
        // group hotkey (`ToggleCollapse`) expands it and reveals its members. (The *default*
        // boot is flat and lands on the first service —
        // `boot_renders_flat_with_the_cursor_on_the_first_service`.)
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
    fn a_reload_keeps_the_fold_and_lands_new_groups_collapsed() {
        // Within-session: a group the user expanded stays expanded across a reload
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
                spec: ServiceSpec {
                    trigger_label: "manual".into(),
                    group: "new.conf".into(),
                    ..ServiceSpec::default()
                },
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
                spec: ServiceSpec {
                    trigger_label: "manual".into(),
                    group: "new.conf".into(),
                    ..ServiceSpec::default()
                },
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

    /// A realistic grouped board for the fold-state tests: two plain groups, a unicode/emoji
    /// group name with a non-ascii member, an implausibly long group name,
    /// and a bare (un-namespaced) top-level service whose collapse key is inert — the shapes
    /// that break a naive name round-trip, not `foo`/`bar`. Parks **grouped and collapsed**:
    /// it stamps `group` after `seed`, so `seed_expanded_groups` saw no groups and the
    /// `ViewToggle` below finds an empty collapse set — the fixture's own choice, not the
    /// (flat) boot default.
    fn folded_fixture() -> DashboardModel {
        let names = [
            ("api", "infra"),
            ("replica-01", "replicas"),
            ("wörker", "研究 · агенты 🧪"),
            (
                "nightly",
                "a-very-long-group-path-an-operator-actually-typed_with_three_levels",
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
                    capacity,
                    held,
                    waiting,
                } => format!(
                    "queue {lane} c{} h{held} w{waiting}",
                    lane_capacity(*capacity)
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

    /// Moves the selection onto the visible row whose [`fold_shape`] line starts with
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
        // The headline property at the model level: the fold a user built with real keys survives
        // being lifted out of one model and restored onto a *fresh* one — the reconnect reseed,
        // which builds a brand-new `UiState`. Model A does the expanding and peeking by intent;
        // model B is seeded from the same cards and only restores A's `view_state()`. The two
        // boards must then be the same board.
        let mut a = folded_fixture();
        // Expand two plain groups and the unicode one (each is its own key), and open a peek
        // on a member and on the bare top-level service.
        for path in ["infra", "replicas", "研究 · агенты 🧪"] {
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
            vec!["infra", "replicas", "研究 · агенты 🧪"],
            "the expanded set carries the group names, sorted",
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

        // At the model: the view flag is daemon-held across a reconnect just like the
        // collapse/peek sets it sits beside (ADR-0066 2026-07-22 amendment), and restoring it
        // never clobbers those sets — a client that reconnects into flat view still carries
        // the folds it left, so toggling back to grouped lands on the board it left.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);
        select_row(&mut m, "service lunchbox.promo d");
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

        // At the model: the lens is daemon-held across a reconnect exactly like the folds
        // and the flat/grouped flag it sits beside, and restoring it clobbers neither. A fresh
        // model — the reconnect reseed — comes back lensed, and a second toggle is itself a
        // pushable change.
        let mut m = every_badge_board();
        select_row(&mut m, "service 研究 · агенты 🧪.wörker d");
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
                "研究 · агенты 🧪.gone".into(),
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
    fn the_view_toggle_carries_the_cursor() {
        // Case 1 of the selection the toggle decides: a selected service survives the flip by name,
        // in both directions — including one whose *leaf* is ambiguous (`internal.refine` vs
        // `lunchbox.refine`), which a leaf-keyed settle would confuse.
        let mut m = ambiguous_leaves();
        m.apply_intent(UiIntent::GroupExpandAll);
        select_row(&mut m, "service internal.refine d");

        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(m.selected_card().unwrap().name, "internal.refine");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(m.selected_card().unwrap().name, "internal.refine");

        // Case 2: a group header has no flat counterpart, so the cursor lands on that group's
        // **first member** in config order — the row that sat directly beneath the header.
        let mut m = ambiguous_leaves();
        select_row(&mut m, "group lunchbox d");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(m.selected_card().unwrap().name, "lunchbox.refine");

        // Case 3: flat view shows services their collapsed groups hide, so coming back the
        // anchored service may have no row. It settles on its own group's header (`backup`)
        // — and the collapse set is not rewritten to make the service visible instead.
        let mut m = ambiguous_leaves();
        let collapsed = m.view_state();
        m.apply_intent(UiIntent::ViewToggle);
        select_row(&mut m, "service backup.夜間 d");

        m.apply_intent(UiIntent::ViewToggle);
        assert!(m.selected_card().is_none(), "the cursor is on a header");
        assert!(
            matches!(
                m.visible_rows().get(m.selected_index()),
                Some(VisibleRow::Group { name: "backup", .. })
            ),
            "the member's own header: {:?}",
            fold_shape(&m)
        );
        assert_eq!(m.view_state(), collapsed, "the collapse set is untouched");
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
        select_row(&mut m, "service backup.夜間 d");
        m.apply_intent(UiIntent::GroupCollapseAll);
        assert!(
            m.selected_card().is_none(),
            "H parked the cursor on a header"
        );
        m.apply_intent(UiIntent::GroupExpandAll);
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("backup.夜間".to_string()),
            "L returned the cursor to the member H folded away"
        );

        // `v` then `v` from a selected **header**: flat view has no headers, so the cursor
        // shows on the group's first member; coming home it is the header again.
        select_row(&mut m, "group lunchbox d");
        m.apply_intent(UiIntent::ViewToggle);
        assert_eq!(
            m.selected_card().map(|c| c.name.clone()),
            Some("lunchbox.refine".to_string()),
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
        select_row(&mut m, "service lunchbox.refine d");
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
                CardModel::seed("Afkd.Develop", "manual", false),
                CardModel::seed("Afkd.Discuss", "manual", false),
                CardModel::seed("MÜNCHEN.Bereitstellung", "manual", false),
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
                "service Afkd.Develop d1 last=false",
                "service Afkd.Discuss d1 last=true",
                "group MÜNCHEN d0 n1 collapsed=false last=true",
                "service MÜNCHEN.Bereitstellung d1 last=true",
            ]
        );

        // A lowercase needle matches the PascalCase service name…
        type_needle(&mut m, "develop");
        assert_eq!(service_names(&m), ["Afkd.Develop"]);

        // …and a lowercase needle matches the group name, surfacing both its members.
        m.apply_intent(UiIntent::FilterClear);
        type_needle(&mut m, "afkd");
        assert_eq!(service_names(&m), ["Afkd.Develop", "Afkd.Discuss"]);

        // …including a non-ASCII one, which an ASCII-only lowercase would miss.
        m.apply_intent(UiIntent::FilterClear);
        type_needle(&mut m, "münchen");
        assert_eq!(service_names(&m), ["MÜNCHEN.Bereitstellung"]);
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

    /// A post-reload config order that a reorder pass can get wrong: the
    /// `afkd` group, then a `lunchbox` group written **between** it and the bare top-level
    /// `printouts`. Its members are deliberately awkward — a wide/emoji name and a long one —
    /// so the ordering pass is exercised on real names rather than `s1`/`s2`.
    const RELOADED_ORDER: [&str; 6] = [
        "afkd.selfdev",
        "afkd.prune_runs",
        "lunchbox.develop",
        "lunchbox.reports_📈_début",
        "lunchbox.print_weekly_résumé_for_every_subscribers",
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
                CardModel::seed("afkd.selfdev", "interval 30s", false),
                CardModel::seed("afkd.prune_runs", "cron 0 4 * * *", false),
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

    /// Folds the reload's three `lunchbox` adds — the whole new group — into `m`, exactly as
    /// the `Meta::Reloaded` fold does (which appends them past `printouts`).
    fn add_lunchbox(m: &mut DashboardModel) {
        for service in &RELOADED_ORDER[2..5] {
            m.apply(
                ServiceEvent::Added {
                    service: (*service).into(),
                    spec: ServiceSpec {
                        trigger_label: "interval 1h".into(),
                        trigger_detail: "interval · every 1h".into(),
                        confined: true,
                        group: "lunchbox".into(),
                        ..ServiceSpec::default()
                    },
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
    fn apply_config_order_places_every_card() {
        // A reload's `Added` fold appends, so a group added mid-config lands past the bare
        // `printouts`; `apply_config_order` puts every card at its config position — the whole
        // group where its first member sits, members contiguous, one row a card. A card the
        // order no longer names (an orphan still running, ADR-0028) sorts after every
        // configured one, as the daemon's `config_order_rank` does; a reload stating no order
        // (no change, a failure, an older daemon) leaves the cards where they are.
        let added = [
            "[afkd]",
            "afkd.selfdev",
            "afkd.prune_runs",
            "printouts",
            "[lunchbox]",
            "lunchbox.develop",
            "lunchbox.reports_📈_début",
            "lunchbox.print_weekly_résumé_for_every_subscribers",
        ];
        let placed = [
            "[afkd]",
            "afkd.selfdev",
            "afkd.prune_runs",
            "[lunchbox]",
            "lunchbox.develop",
            "lunchbox.reports_📈_début",
            "lunchbox.print_weekly_résumé_for_every_subscribers",
            "printouts",
        ];
        let orphan_last = [&placed[..7], &["printouts"]].concat();
        // (case, the order the reload states → the rows).
        let cases: [(&str, &[&str], Vec<&str>); 3] = [
            ("the reloaded order", &RELOADED_ORDER, placed.to_vec()),
            (
                "an orphan the order no longer names",
                &RELOADED_ORDER[..5],
                orphan_last,
            ),
            ("no order stated", &[], added.to_vec()),
        ];
        for (case, order, want) in cases {
            let mut m = pre_reload_dashboard();
            add_lunchbox(&mut m);
            assert_eq!(row_labels(&m), added, "{case}: the fold appended");
            let order: Vec<String> = order.iter().map(|n| (*n).to_string()).collect();
            m.apply_config_order(&order);
            assert_eq!(row_labels(&m), want, "{case}");
        }
    }

    #[test]
    fn a_reload_reorder_keeps_the_cursor_on_its_row() {
        // The cursor follows the *service* across the reorder, not the index — `printouts` is
        // row 3 before the added group lands and row 7 after it.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        grow_peek(&mut m, "afkd.selfdev");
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

        // The other anchor: a selected **group header** is re-found by name, so a
        // cursor resting on `[afkd]`'s header does not slide onto the inserted group's.
        let mut m = pre_reload_dashboard();
        add_lunchbox(&mut m);
        m.apply_intent(UiIntent::SelectFirst); // the `[afkd]` header
                                               // Put a group *before* it in config order, so the
                                               // header genuinely moves.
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
    fn selection_moves_and_clamps_over_the_visible_rows() {
        // The cursor walks the visible rows — the group header (row 0, no card) included — and
        // clamps at both ends with no wrap; `g`/`G` jump to the first and last row. A needle that
        // removes the rows under it clamps it back onto a visible card, never a phantom row,
        // and one matching nothing clamps every move to row 0.
        use UiIntent::*;
        // (case, fixture, keys → the cursor's row, its card).
        type Case = (
            &'static str,
            fn() -> DashboardModel,
            Vec<UiIntent>,
            usize,
            Option<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "down to the bottom, no wrap",
                five,
                vec![SelectDown; 5],
                5,
                Some("rebuild_docs"),
            ),
            (
                "up onto the header, no wrap",
                five,
                vec![SelectDown, SelectUp, SelectUp, SelectUp],
                0,
                None,
            ),
            ("G", five, vec![SelectLast], 5, Some("rebuild_docs")),
            ("G then g", five, vec![SelectLast, SelectFirst], 0, None),
            (
                "a needle clamps onto its match",
                five,
                [vec![SelectLast], typed("poll")].concat(),
                1,
                Some("poll_inbox"),
            ),
            (
                "nothing matched",
                five,
                [
                    typed("zzz"),
                    vec![FilterConfirm, SelectDown, SelectUp, SelectLast],
                ]
                .concat(),
                0,
                None,
            ),
            (
                "a needle hides the cursor's group",
                grouped,
                [vec![SelectLast], typed("web")].concat(),
                2,
                Some("s2"),
            ),
        ];
        for (case, fixture, keys, row, card) in cases {
            let mut m = fixture();
            for key in keys {
                m.apply_intent(key);
            }
            assert_eq!(
                (
                    m.selected_index(),
                    m.selected_card().map(|c| c.name.as_str())
                ),
                (row, card),
                "{case}"
            );
        }

        // The cursor names its row, not an index: an event fold leaves it, the board shrinking
        // under it clamps it to the last row, and growing back returns it to its service.
        let mut m = five();
        m.apply_intent(SelectLast);
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            m.started,
        );
        assert_eq!(
            m.selected_card().map(|c| c.name.as_str()),
            Some("rebuild_docs")
        );
        m.cards.truncate(2);
        assert_eq!(
            (
                m.selected_index(),
                m.selected_card().map(|c| c.name.as_str())
            ),
            (2, Some("nightly_docs"))
        );
        m.cards = five().cards;
        assert_eq!(
            m.selected_card().map(|c| c.name.as_str()),
            Some("rebuild_docs")
        );
    }

    /// `/` then each char of `needle` — the keystrokes that type a filter.
    fn typed(needle: &str) -> Vec<UiIntent> {
        std::iter::once(UiIntent::FilterBegin)
            .chain(needle.chars().map(UiIntent::FilterPush))
            .collect()
    }

    #[test]
    fn the_filter_state_machine() {
        // `/` opens an empty filter that shows everything (and a reopen after `Esc` is the same
        // fresh first open, whatever the last needle matched); a needle matches names
        // case-insensitively; `Backspace` edits it while typing; `Enter` keeps an active filter
        // but ends the typing — or turns an empty one off — and is inert when not typing, as
        // are the typing keys on an active filter; `Esc` clears it.
        use UiIntent::*;
        let all = vec![
            "deploy_stage",
            "nightly_docs",
            "poll_inbox",
            "standup_prep",
            "rebuild_docs",
        ];
        let docs = vec!["nightly_docs", "rebuild_docs"];
        let typing = |s: &str| Filter::Typing(s.into());
        let active = |s: &str| Filter::Active(s.into());
        let cases: Vec<(&str, Vec<UiIntent>, Filter, Vec<&str>)> = vec![
            ("/ opens empty", typed(""), typing(""), all.clone()),
            (
                "a needle, case-insensitive",
                typed("DOC"),
                typing("DOC"),
                docs.clone(),
            ),
            (
                "Backspace edits it",
                [typed("docs"), vec![FilterPop]].concat(),
                typing("doc"),
                docs.clone(),
            ),
            (
                "Esc clears it",
                [typed("doc"), vec![FilterClear]].concat(),
                Filter::Off,
                all.clone(),
            ),
            (
                "Enter keeps it",
                [typed("doc"), vec![FilterConfirm]].concat(),
                active("doc"),
                docs.clone(),
            ),
            (
                "Enter on an empty needle",
                [typed(""), vec![FilterConfirm]].concat(),
                Filter::Off,
                all.clone(),
            ),
            (
                "Enter when not typing",
                vec![FilterConfirm],
                Filter::Off,
                all.clone(),
            ),
            (
                "Enter, keys and Backspace on an active filter",
                [
                    typed("doc"),
                    vec![FilterConfirm, FilterConfirm, FilterPush('x'), FilterPop],
                ]
                .concat(),
                active("doc"),
                docs,
            ),
            (
                "a reopen after a needle matching nothing",
                [typed("zzz"), vec![FilterClear], typed("")].concat(),
                typing(""),
                all,
            ),
        ];
        for (case, intents, filter, names) in cases {
            let mut m = five();
            for intent in intents {
                m.apply_intent(intent);
            }
            assert_eq!(
                m.is_filter_typing(),
                matches!(filter, Filter::Typing(_)),
                "{case}"
            );
            assert_eq!(m.ui.filter(), &filter, "{case}");
            assert_eq!(
                m.visible_cards()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                names,
                "{case}"
            );
        }
    }

    /// Drives a needle into `m` by beginning a filter and pushing each char (the shell's
    /// keystroke path). Leaves the filter `Typing(needle)`.
    fn type_needle(m: &mut DashboardModel, needle: &str) {
        m.apply_intent(UiIntent::FilterBegin);
        for c in needle.chars() {
            m.apply_intent(UiIntent::FilterPush(c));
        }
    }

    #[test]
    fn a_needle_matches_services_and_groups() {
        // ADR-0064: a group-name match shows the header and every member; a service-name match
        // keeps its own header (never an orphaned indented row); a match inside a folded group
        // force-expands it for display only — the collapse set is untouched, so clearing the
        // needle folds it again — while an empty needle (`/` alone, not searching yet) expands
        // nothing. A member matching twice (its group and its own name) is listed once, and a
        // needle matching nothing drops every row. The flat board matches group names too, so
        // a matched group's members stay on it, headerless.
        fn folded() -> DashboardModel {
            let mut m = grouped();
            m.apply_intent(UiIntent::SelectFirst);
            m.apply_intent(UiIntent::ToggleCollapse);
            m
        }
        fn webby() -> DashboardModel {
            let mut m = grouped();
            m.cards[0].name = "webby".to_string();
            m
        }
        fn flat() -> DashboardModel {
            let mut m = grouped();
            m.apply_intent(UiIntent::ViewToggle);
            m
        }
        let workers = ["G workers.conf d0 (1) last", "S s3 d1 last"];
        type Case = (
            &'static str,
            fn() -> DashboardModel,
            Vec<UiIntent>,
            Vec<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "a group name",
                grouped,
                typed("web"),
                vec!["G web.conf d0 (2) last", "S s1 d1", "S s2 d1 last"],
            ),
            ("a service name", grouped, typed("s3"), workers.to_vec()),
            (
                "inside a folded group",
                folded,
                typed("s1"),
                vec!["G web.conf d0 (1) last", "S s1 d1 last"],
            ),
            (
                "cleared",
                folded,
                [typed("s1"), vec![UiIntent::FilterClear]].concat(),
                [&["G web.conf d0 (2) collapsed last"][..], &workers].concat(),
            ),
            (
                "an empty needle",
                folded,
                typed(""),
                [&["G web.conf d0 (2) collapsed last"][..], &workers].concat(),
            ),
            (
                "matching twice",
                webby,
                typed("web"),
                vec!["G web.conf d0 (2) last", "S webby d1", "S s2 d1 last"],
            ),
            ("nothing", grouped, typed("zzz"), vec![]),
            (
                "a group name on the flat board",
                flat,
                typed("workers"),
                vec!["S s3 d0 last"],
            ),
        ];
        for (case, fixture, keys, want) in cases {
            let mut m = fixture();
            let folds_before = m.ui.is_collapsed("web.conf");
            for key in keys {
                m.apply_intent(key);
            }
            assert_eq!(shape(&m.visible_rows()), want, "{case}");
            assert_eq!(
                m.ui.is_collapsed("web.conf"),
                folds_before,
                "{case}: the fold is kept"
            );
        }

        // `/develop.1` names one copy; the board has no copy rows, so it keeps the family's,
        // and a needle no copy matches filters the family out.
        let mut m = family_board();
        for key in typed("develop.1") {
            m.apply_intent(key);
        }
        assert_eq!(service_row_names(&m), ["selfdev.develop"]);
        m.apply_intent(UiIntent::FilterPush('9'));
        assert!(service_row_names(&m).is_empty());
    }

    /// A board carrying **all eight** badges at once, over the names a real config produces:
    /// several packages, a wide-CJK leaf, an emoji/Cyrillic group, a long Swedish service
    /// name, and one bare top-level service. Config order is deliberately neither alphabetical
    /// nor badge-ordered, so a lens that quietly re-sorted the board would be visible. Parks
    /// **grouped**, with every group expanded, because the lens's group behaviour is half of
    /// what it does; a test that wants folds collapses what it needs.
    fn every_badge_board() -> DashboardModel {
        let cards = [
            ("lunchbox.reports_📈_début", "lunchbox", Badge::Idle),
            ("backup.夜間", "backup", Badge::Busy),
            ("afkd.builder", "afkd", Badge::Queued),
            ("internal.refine", "internal", Badge::Checking),
            ("printouts", "", Badge::Crashed),
            (
                "lunchbox.print_weekly_résumé_for_every_subscribers",
                "lunchbox",
                Badge::Stopping,
            ),
            (
                "研究 · агенты 🧪.wörker",
                "研究 · агенты 🧪",
                Badge::Starting,
            ),
            ("internal.deploy", "internal", Badge::Stopped),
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
                "backup.夜間",                                        // Busy
                "printouts",                                          // Crashed
                "lunchbox.print_weekly_résumé_for_every_subscribers", // Stopping
                "研究 · агенты 🧪.wörker",                            // Starting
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
            ("afkd.builder", "Queued: waiting at a lane's door"),
            ("internal.refine", "Checking: a vendor poll, not its work"),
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
                "lunchbox.reports_📈_début",
                "lunchbox.print_weekly_résumé_for_every_subscribers",
            ],
            "the needle alone keeps both members",
        );
        let needle = m.ui.filter().clone();

        m.apply_intent(UiIntent::FilterBusyToggle);
        assert_eq!(
            visible_names(&m),
            ["lunchbox.print_weekly_résumé_for_every_subscribers"],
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

    #[test]
    fn the_busy_lens_force_expands_surviving_groups_and_drops_empty_ones() {
        // Over a **collapsed** grouped board, the lens emits no header for a group with
        // no surviving member, and force-expands the ones that survive so a working member
        // inside a folded group is actually shown — display-only, so clearing the lens gives
        // the folds back. `lunchbox` straddles the lens (an `Idle` `reports` and a `Stopping`
        // promo); `internal` (`Checking` + `Stopped`) and `afkd` (`Queued`) drop out whole;
        // the backup and 研究 groups survive whole.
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
                ("backup", 1, false),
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
            services.contains(&"lunchbox.print_weekly_résumé_for_every_subscribers"),
            "the working member inside the folded group is on screen: {services:?}",
        );
        assert!(
            !services.contains(&"lunchbox.reports_📈_début"),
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

        // The other half, on an **expanded** board so the drop cannot be confused with a
        // fold: a group with no surviving member leaves the board entirely — header included
        // — rather than standing there empty. The fixture must be a group that **would
        // otherwise have survived**, or the test passes with its own setup deleted, so it
        // re-badges the board's lone `Busy` card `Idle` and watches its whole ancestor chain
        // go with it — not just the leaf group.
        let mut m = every_badge_board();
        for card in &mut m.cards {
            if card.name == "backup.夜間" {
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
        for path in ["ops", "ops.db", "backup"] {
            assert!(
                !headers.contains(&path),
                "a group with no survivor emits no header, {path} included: {headers:?}",
            );
        }
    }

    #[test]
    fn expand_all_groups_under_the_lens_leaves_no_group_collapsed() {
        // `L` sources its paths from `expanded_rows`, which reads the **needle** axis alone
        // since the column measurement is off the lens — so `L` under the lens expands the
        // all-quiet groups too, and dropping the lens reveals a fully open tree rather than the
        // half-open one a lensed set would leave. Deliberate: the lens is display-only
        // everywhere else in the model, so it has no business shaping a persistent write.
        let mut m = every_badge_board();
        m.apply_intent(UiIntent::GroupCollapseAll);
        m.apply_intent(UiIntent::FilterBusyToggle);
        m.apply_intent(UiIntent::GroupExpandAll);

        // Every group on the board. `afkd` (its only member is `Queued`) and `internal`
        // (`Checking` + `Stopped`) have no member the lens keeps — they are the ones a lensed
        // set would never reach.
        for path in ["lunchbox", "backup", "afkd", "internal", "研究 · агенты 🧪"] {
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

    // ---- ADR-0027 log view: view-mode toggle + scroll/follow -----------------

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

    /// Folds `tail` into `m`'s `service` ring via
    /// [`apply_served_log`](DashboardModel::apply_served_log), with `busy` on every line and `last`
    /// on the final one — the wire client's drain of a served `Frame::BackfillLog` burst.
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
    fn a_served_tail_seeds_the_ring_and_arms_the_seam_only_when_busy() {
        // Client fold: the served tail folds into the ring in order, and an unknown service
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

        // Wire analogue of `a_busy_log_backfill_then_live_overlap_is_idempotent`: a busy
        // service's served tail arms the seam, so the daemon's live replay of the run's trailing
        // lines folds once. Serve the tail busy, then replay its last three lines **through the
        // live path's shape** (a fresh `LogLine` with a *different* stamp and a `node`, as the
        // wire fold mints — so only the text can match), then two genuinely new lines. The ring
        // must read exactly `tail ++ new`.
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

        // Mirror of `a_not_busy_service_arms_no_seam_guard`: a not-busy service's served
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
    fn log_scroll_intents_drive_follow_and_the_top() {
        // The log opens following, its top pinned to the last page of physical rows (each line
        // one row, plus the head day marker). Scrolling up disengages follow and clamps at the
        // top; scrolling back to the bottom re-engages it; `g`/`G` jump to either end; `f`
        // freezes exactly where it looks, and again re-engages; the paging keys step half and a
        // whole viewport. Every one is inert outside the run view's log.
        use UiIntent::*;
        // (case, lines, keys → following, the top row).
        let cases: Vec<(&str, usize, Vec<UiIntent>, bool, usize)> = vec![
            ("opened", 50, vec![], true, 41),
            ("up, past the top", 50, vec![LogScrollUp; 100], false, 0),
            (
                "down from the top to the bottom",
                50,
                [vec![LogTop], vec![LogScrollDown; 100]].concat(),
                true,
                41,
            ),
            ("g", 50, vec![LogTop], false, 0),
            ("g then G", 50, vec![LogTop, LogBottom], true, 41),
            ("f", 50, vec![LogFollowToggle], false, 41),
            ("f, f", 50, vec![LogFollowToggle, LogFollowToggle], true, 41),
            ("½ page up", 100, vec![LogHalfPageUp], false, 86),
            (
                "then a page up",
                100,
                vec![LogHalfPageUp, LogPageUp],
                false,
                76,
            ),
            (
                "then ½ page down",
                100,
                vec![LogHalfPageUp, LogPageUp, LogHalfPageDown],
                false,
                81,
            ),
            (
                "then a page down to the bottom",
                100,
                vec![LogHalfPageUp, LogPageUp, LogHalfPageDown, LogPageDown],
                true,
                91,
            ),
        ];
        for (case, lines, keys, following, top) in cases {
            let mut m = opened_log(lines, 10);
            for key in keys {
                m.apply_intent(key);
            }
            let scroll = m.ui.log_scroll();
            assert_eq!(
                (scroll.is_following(), scroll.top_line(lines + 1, 10)),
                (following, top),
                "{case}"
            );
        }

        let mut list = five();
        let before = list.ui.log_scroll().clone();
        for key in [LogScrollUp, LogHalfPageUp, LogPageDown, LogFollowToggle] {
            list.apply_intent(key);
        }
        assert_eq!(list.ui.log_scroll(), &before, "inert in the list");

        // A front eviction moves a frozen anchor down with its content, saturating at the
        // oldest surviving line; a following view derives its top and is left alone.
        let mut frozen = LogScroll::Frozen { top: 5 };
        frozen.on_evict(2);
        assert_eq!(frozen, LogScroll::Frozen { top: 3 });
        frozen.on_evict(10);
        assert_eq!(frozen, LogScroll::Frozen { top: 0 });
        let mut following = LogScroll::Following;
        following.on_evict(3);
        assert_eq!(following, LogScroll::Following);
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
        m.apply_log(log_line("poll_inbox", "[sbox] enter lunchbox.sandbox"));
        topen_kind(&mut m, "poll_inbox", 1, None, NodeKind::Sandbox, "sbox");
        tclose(&mut m, "poll_inbox", 1, NodeStatus::Ok);
        m.apply_log(log_line("poll_inbox", "[sbox] leave lunchbox.sandbox"));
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
        m.apply_log(log_line("deploy_stage", "[sbox] enter afkd.sandbox"));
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
    fn entering_quitting_clears_what_the_drain_frame_needs() {
        // `q` and the daemon's `afkd_quit` (ADR-0049 §4, `QuitRequested`) fold onto the one
        // drain (ADR-0026), and entering it clears everything between the operator and the
        // drain frame: the run or info view (back to the list), filter typing and the needle
        // (else the shell keeps routing keys into it), the confirm modal and the help overlay.
        // The busy lens is a display choice and stays. Entering is idempotent and the first
        // stamp wins, so a live `Meta::Quitting` landing after a seeded drain never rewinds its
        // age. No card is touched: the drain frame reads the badges the fold set.
        type Enter = (&'static str, fn(&mut DashboardModel, Instant));
        let enter: [Enter; 2] = [
            ("q", |m, at| m.begin_quitting(at)),
            ("afkd_quit", |m, at| {
                m.apply(
                    ServiceEvent::QuitRequested {
                        service: "deploy_stage".into(),
                    },
                    at,
                )
            }),
        ];
        for (how, quit) in enter {
            let mut m = five();
            m.apply(
                ServiceEvent::RunStarted {
                    service: "deploy_stage".into(),
                },
                m.started,
            );
            m.apply_intent(UiIntent::FilterBusyToggle);
            m.apply_intent(UiIntent::TreeOpen);
            m.apply_intent(UiIntent::HelpToggle);
            m.request_confirm(ConfirmVerb::Force, vec!["deploy_stage".into()]);
            m.apply_intent(UiIntent::FilterBegin);
            m.apply_intent(UiIntent::FilterPush('d'));
            assert!(
                m.is_run_view() && m.is_help_open() && m.is_confirming() && m.is_filter_typing()
            );
            let at = m.started;
            quit(&mut m, at);
            quit(&mut m, at + Duration::from_secs(90));
            assert_eq!(
                m.run_state,
                RunState::Quitting { since: m.started },
                "{how}"
            );
            assert_eq!(*m.ui.view(), ViewMode::List, "{how}");
            assert_eq!(m.ui.filter(), &Filter::Off, "{how}");
            assert!(!m.is_help_open() && !m.is_confirming(), "{how}");
            assert!(m.is_busy_only(), "{how}: the lens stays");
            assert_eq!(card(&m, "deploy_stage").badge, Badge::Busy, "{how}");
        }
        // The lensed drain shows what has not settled: a card leaves the moment it does.
        let mut m = every_badge_board();
        m.apply_intent(UiIntent::FilterBusyToggle);
        m.begin_quitting(m.started);
        let draining = "lunchbox.print_weekly_résumé_for_every_subscribers";
        assert!(visible_names(&m).iter().any(|n| n == draining));
        for card in &mut m.cards {
            if card.badge == Badge::Stopping {
                card.badge = Badge::Stopped;
            }
        }
        assert!(!visible_names(&m).iter().any(|n| n == draining));
    }

    #[test]
    fn in_flight_count_counts_every_card_a_forced_stop_would_interrupt() {
        // The drain count is every card with a run in flight — not just the first, and a
        // `Stopping` card whose run is still live included, since a forced shutdown would
        // interrupt it — but not a card stopping with nothing running, and a closed run leaves
        // it with no further event.
        let mut m = five();
        let fold = |m: &mut DashboardModel, event: ServiceEvent| m.apply(event, m.started);
        for (event, want) in [
            (
                ServiceEvent::RunStarted {
                    service: "poll_inbox".into(),
                },
                1,
            ),
            (
                ServiceEvent::RunStarted {
                    service: "deploy_stage".into(),
                },
                2,
            ),
            (
                ServiceEvent::Stopping {
                    service: "deploy_stage".into(),
                },
                2,
            ),
            (
                ServiceEvent::Armed {
                    service: "nightly_docs".into(),
                },
                2,
            ),
            (
                ServiceEvent::Stopping {
                    service: "nightly_docs".into(),
                },
                2,
            ),
            (
                ServiceEvent::RunOk {
                    service: "poll_inbox".into(),
                    elapsed: Duration::ZERO,
                },
                1,
            ),
            // A run whose `with queue` block waits mid-run is still in flight, and a forced
            // stop would interrupt it.
            (
                ServiceEvent::RunStarted {
                    service: "poll_inbox".into(),
                },
                2,
            ),
            (
                ServiceEvent::RunQueueWaiting {
                    service: "poll_inbox".into(),
                    queue: "ops.重い".into(),
                },
                2,
            ),
            (
                ServiceEvent::RunQueueEntered {
                    service: "poll_inbox".into(),
                },
                2,
            ),
            (
                ServiceEvent::RunQueueWaiting {
                    service: "poll_inbox".into(),
                    queue: "ops.重い".into(),
                },
                2,
            ),
            (
                ServiceEvent::RunOk {
                    service: "poll_inbox".into(),
                    elapsed: Duration::ZERO,
                },
                1,
            ),
            // A run waiting at its lane's door has not started: nothing to interrupt.
            (
                ServiceEvent::Queued {
                    service: "standup_prep".into(),
                    queue: "ops.重い".into(),
                },
                1,
            ),
        ] {
            let what = format!("{event:?}");
            fold(&mut m, event);
            assert_eq!(m.in_flight_count(), want, "after {what}");
        }
    }

    #[test]
    fn a_mid_run_lane_wait_keeps_the_run_its_clock_and_its_own_lane() {
        // A running run whose block waits on another lane reads `Queued` from the wait's
        // start, naming the lane it waits on, while its run clock and its own lane stay; the
        // place taken, it is `Busy` again, dated from the run's start as if it never waited.
        let mut m = queue_board();
        let at = |secs| m.started + Duration::from_secs(secs);
        let (t10, t20, t50) = (at(10), at(20), at(50));
        let svc = || "shipping.io-sync".to_string();
        m.apply(ServiceEvent::RunStarted { service: svc() }, t10);
        m.apply(
            ServiceEvent::RunQueueWaiting {
                service: svc(),
                queue: "ops.gpu".into(),
            },
            t20,
        );
        let card = m.cards.iter().find(|c| c.name == svc()).unwrap();
        assert_eq!(card.badge, Badge::Queued);
        assert_eq!(
            card.in_flight_since,
            Some(t10),
            "the wait restarted the run clock"
        );
        assert_eq!(card.state_entered_at, Some(t20));
        assert_eq!(card.waiting_on, "ops.gpu");
        assert_eq!(card.queue, "ops.io", "the wait renamed the card's own lane");

        m.apply(ServiceEvent::RunQueueEntered { service: svc() }, t50);
        let card = m.cards.iter().find(|c| c.name == svc()).unwrap();
        assert_eq!(card.badge, Badge::Busy);
        assert_eq!(card.in_flight_since, Some(t10));
        assert_eq!(card.state_entered_at, Some(t10));
        assert!(card.waiting_on.is_empty());
    }

    #[test]
    fn queue_lanes_count_a_mid_run_waiter_held_not_waiting() {
        // A lane member whose run waits mid-run on another lane still holds its own lane's
        // place and waits at no door of it; a member waiting to start its run is the one
        // that waits.
        let mut m = queue_board();
        let lane = |m: &DashboardModel, name: &str| {
            let lanes = m.queue_lanes();
            let lane = lanes.iter().find(|l| l.lane == name).unwrap();
            (lane.held, lane.waiting)
        };
        let gpu = lane(&m, "ops.gpu");
        assert_eq!(gpu.1, 1, "the pre-run Queued member waits");
        let svc = || "shipping.io-sync".to_string();
        let t = m.started;
        m.apply(ServiceEvent::RunStarted { service: svc() }, t);
        m.apply(
            ServiceEvent::RunQueueWaiting {
                service: svc(),
                queue: "ops.gpu".into(),
            },
            t,
        );
        assert_eq!(lane(&m, "ops.io"), (1, 0));
        assert_eq!(
            lane(&m, "ops.gpu"),
            gpu,
            "a block's wait is not a lane member's"
        );
    }

    #[test]
    fn the_busy_lens_keeps_a_run_waiting_on_a_lane() {
        // The lens keeps a running run while its block waits on a lane, though it reads
        // `Queued`: the run is still something of the service's own in flight. A card
        // `Queued` before its run starts stays out, as the lens has always left it.
        let mut m = every_badge_board();
        let t = m.started;
        m.apply(
            ServiceEvent::RunStarted {
                service: "lunchbox.reports_📈_début".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunQueueWaiting {
                service: "lunchbox.reports_📈_début".into(),
                queue: "ops.重い".into(),
            },
            t,
        );
        m.apply_intent(UiIntent::FilterBusyToggle);
        let names = visible_names(&m);
        assert!(
            names.iter().any(|n| n == "lunchbox.reports_📈_début"),
            "{names:?}"
        );
        assert!(!names.iter().any(|n| n == "afkd.builder"), "{names:?}");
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
    /// against (`lunchbox.develop`), seeded at `at` so the timing anchors are known.
    fn no_op_model(at: Instant) -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            at,
            vec![CardModel::seed("lunchbox.develop", "interval 30s", false)],
        )
    }

    #[test]
    fn a_no_op_reverts_only_a_pending_optimistic_edge() {
        // `s`, `x` and `r` mint their badge optimistically, and a daemon that did nothing —
        // a `ControlNoOp`, or a `ControlRefused` from a quitting daemon — sends no settle
        // event, so the frame puts the card back exactly where the press found it: the badge,
        // the state's anchor and the start (a restore, not a fresh enter), and a `Next`
        // countdown the edge cleared; the status line says why the row flickered back. With
        // no edge pending — the real settle already won, or `[t]`/the force confirm minted
        // none, or the name is no card's — the frame moves nothing at all.
        let develop = || "lunchbox.develop".to_string();
        let ms = Duration::from_millis;
        let no_op = || ServiceEvent::ControlNoOp { service: develop() };
        let armed = || ServiceEvent::Armed { service: develop() };
        let stopping = || ServiceEvent::Stopping { service: develop() };
        let starting = || ServiceEvent::Starting { service: develop() };
        let stopped = || ServiceEvent::Paused {
            service: develop(),
            paused: true,
        };
        // (case, the events before the press (each at its offset), a quit begun, a `Next`
        // deadline stamped, the optimistic press, the outcome frame → the badge, the flash).
        type Case = (
            &'static str,
            Vec<(Duration, ServiceEvent)>,
            bool,
            Option<Duration>,
            Option<(Duration, ServiceEvent)>,
            (Duration, ServiceEvent),
            Badge,
            Option<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "a start refused by a quitting daemon",
                vec![(ms(0), stopped())],
                true,
                None,
                Some((ms(95_000), starting())),
                (
                    ms(95_004),
                    ServiceEvent::ControlRefused {
                        service: develop(),
                        message: "The daemon is shutting down".into(),
                    },
                ),
                Badge::Stopped,
                Some("✕ The daemon is shutting down"),
            ),
            (
                "a start on a crashed card, eleven minutes on",
                vec![(
                    ms(0),
                    ServiceEvent::Crashed {
                        service: develop(),
                        reason: "on_start faulted: test -f ready".into(),
                        poisoned: false,
                    },
                )],
                false,
                None,
                Some((ms(681_000), starting())),
                (ms(681_003), no_op()),
                Badge::Crashed,
                Some("✕ lunchbox.develop is already crashed"),
            ),
            (
                "a stop on an idle card with a countdown",
                vec![(ms(0), armed())],
                false,
                Some(ms(30_000)),
                Some((ms(7_000), stopping())),
                (ms(7_003), no_op()),
                Badge::Idle,
                Some("✕ lunchbox.develop is already idle"),
            ),
            (
                "a late no-op after the real settle",
                vec![
                    (ms(0), armed()),
                    (ms(1_000), stopping()),
                    (ms(2_000), stopped()),
                ],
                false,
                None,
                None,
                (ms(3_000), no_op()),
                Badge::Stopped,
                None,
            ),
            (
                "no edge on an idle card",
                vec![(ms(0), armed())],
                false,
                None,
                None,
                (ms(1_000), no_op()),
                Badge::Idle,
                Some("✕ lunchbox.develop has nothing to do"),
            ),
            (
                "a name that is no card's",
                vec![(ms(0), armed())],
                false,
                None,
                None,
                (
                    ms(1_000),
                    ServiceEvent::ControlNoOp {
                        service: "lunchbox.staging".into(),
                    },
                ),
                Badge::Idle,
                None,
            ),
            (
                "a run fired with `t`",
                vec![(ms(0), ServiceEvent::RunStarted { service: develop() })],
                false,
                None,
                None,
                (ms(4_000), no_op()),
                Badge::Busy,
                Some("✕ lunchbox.develop has nothing to do"),
            ),
            (
                "a forced stop",
                vec![(ms(0), ServiceEvent::Draining { service: develop() })],
                false,
                None,
                None,
                (ms(4_000), no_op()),
                Badge::Stopping,
                Some("✕ lunchbox.develop has nothing to do"),
            ),
        ];
        for (case, setup, quitting, next, press, (frame_at, frame), badge, flash) in cases {
            let at = Instant::now();
            let mut m = no_op_model(at);
            for (offset, event) in setup {
                m.apply(event, at + offset);
            }
            if quitting {
                m.begin_quitting(at);
            }
            if let Some(next) = next {
                m.stamp_next_run("lunchbox.develop", Some(at + next));
            }
            let before = card(&m, "lunchbox.develop").clone();
            let pressed = press.is_some();
            if let Some((offset, event)) = press {
                m.apply(event, at + offset);
                assert_ne!(card(&m, "lunchbox.develop").badge, before.badge, "{case}");
            }
            m.apply(frame, at + frame_at);
            let after = card(&m, "lunchbox.develop");
            if pressed {
                assert_eq!(
                    (
                        after.badge,
                        after.state_entered_at,
                        after.started_at,
                        after.next_run_at
                    ),
                    (
                        badge,
                        before.state_entered_at,
                        before.started_at,
                        before.next_run_at
                    ),
                    "{case}: the pre-press card is restored"
                );
            } else {
                // Nothing moves but the retired record of an edge the real settle already
                // overtook; `CardModel` has no `PartialEq`, so the whole card is compared by
                // its `{:?}`, every field included.
                let mut untouched = before.clone();
                untouched.optimistic = None;
                assert_eq!(after.badge, badge, "{case}");
                assert_eq!(
                    format!("{after:?}"),
                    format!("{untouched:?}"),
                    "{case}: untouched"
                );
            }
            assert_eq!(m.flash_message(at + frame_at).as_deref(), flash, "{case}");
            assert_eq!(m.is_quitting(), quitting, "{case}");
        }

        // The frame carries no verb, so a stop's late no-op reverts whichever edge is pending —
        // here a start pressed after the stop's own settle — and the start's settle edges heal
        // it with no user action.
        let at = Instant::now();
        let mut m = no_op_model(at);
        for (secs, event) in [
            (0, armed()),
            (1, stopping()),
            (2, stopped()),
            (3, starting()),
            (4, no_op()),
        ] {
            m.apply(event, at + Duration::from_secs(secs));
        }
        assert_eq!(card(&m, "lunchbox.develop").badge, Badge::Stopped);
        for (secs, event) in [
            (
                5,
                ServiceEvent::Paused {
                    service: develop(),
                    paused: false,
                },
            ),
            (6, armed()),
        ] {
            m.apply(event, at + Duration::from_secs(secs));
        }
        assert_eq!(card(&m, "lunchbox.develop").badge, Badge::Idle);
    }

    // ---- ADR-0030 info view: detail toggle + busy_total / last_error fold -----

    // ---- ADR-0034 info-view timing: started_at / state_entered_at / last_run ----

    #[test]
    fn the_state_anchor_moves_only_on_a_real_change() {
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

    // ---- ADR-0028 cold reload: orphan flag + reconcile fold ------------------

    #[test]
    fn flash_posts_resets_timer_and_expires() {
        let mut m = model();
        let t0 = Instant::now();
        let lane = || Notice::Lane {
            queue: "ops.heavy".into(),
            capacity: 0,
        };
        m.flash(lane(), t0);
        // Live for the whole window, gone at the boundary (R1: boundary behaviour, not a
        // hard-coded duration literal).
        assert_eq!(
            m.flash_message(t0).as_deref(),
            Some("Queue ops.heavy paused")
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
    /// A lane row's capacity as the three flatteners below spell it: the number, or the `?` the
    /// `Queues` section's own `Capacity` cell paints when no member reported one.
    fn lane_capacity(capacity: Option<u32>) -> String {
        capacity.map_or_else(|| "?".to_string(), |n| n.to_string())
    }

    /// The lane rows of `m`'s flatten, as `lane c{capacity} h{held} w{waiting}` — read off
    /// the rows themselves, so no assertion below hand-writes what the fold produced.
    fn lane_rows(m: &DashboardModel) -> Vec<String> {
        m.visible_rows()
            .iter()
            .filter_map(|row| match row {
                VisibleRow::Queue {
                    lane,
                    capacity,
                    held,
                    waiting,
                } => Some(format!(
                    "{lane} c{} h{held} w{waiting}",
                    lane_capacity(*capacity)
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
            // Sorted by name; the stale `0` member does not blank `ops.gpu`'s capacity (the
            // lane's `max` holds it at 3), a `Checking` mate counts held beside the `Busy`
            // one, and the `Queued` one waits.
            assert_eq!(
                lane_rows(&m),
                ["ops.gpu c3 h2 w1", "ops.io c1 h0 w0", "wide c12 h0 w0",],
                "{view}"
            );
            m.apply_intent(UiIntent::ViewToggle);
        }

        // The other half: with no card naming a lane the flatten appends nothing at all —
        // not even the header — so the row set is exactly the services. (The byte-for-byte
        // half of the promise is carried by the lane-less render goldens.)
        for m in [
            grouped_board(),
            ambiguous_leaves(),
            namespaced_boot(),
            model(),
        ] {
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

        // The section reads the cards, not the filtered set — hiding `ops.gpu` because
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
                        card.queue_capacity = Some(4);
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
                assert_eq!(lane_rows(&m), [format!("{lane} c4 h2 w0")]);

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
                    [format!("{lane} c4 h2 w0")],
                    "the draining run still holds its slot"
                );

                // The run settles: the card keeps draining (its cleanup), the slot is free.
                m.apply(settle(svc("webshop.develop")), at + Duration::from_secs(5));
                let webshop = card(&m, "webshop.develop");
                assert_eq!(webshop.badge, Badge::Stopping);
                assert_eq!(webshop.in_flight_since, None);
                assert_eq!(
                    lane_rows(&m),
                    [format!("{lane} c4 h1 w0")],
                    "a settled run holds nothing, Stopping or not"
                );

                // An armed mate stopped without ever running holds nothing either.
                m.apply(stop(svc("selfdev.develop")), at + Duration::from_secs(6));
                let selfdev = card(&m, "selfdev.develop");
                assert_eq!(selfdev.badge, Badge::Stopping);
                assert_eq!(selfdev.in_flight_since, None);
                assert_eq!(
                    lane_rows(&m),
                    [format!("{lane} c4 h1 w0")],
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
            ["ops.gpu c3 h2 w1", "ops.io c1 h0 w0", "wide c12 h0 w0"],
            "the needle does not reach the lanes"
        );
    }

    #[test]
    fn the_lane_cursor_steps_holds_and_settles() {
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
        assert_eq!(m.selected_queue().map(|(l, _)| l), Some("ops.gpu"));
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

        // The other two halves. The cursor is an identity, so a reload that adds and removes
        // services keeps it on `ops.io` — and a `QueueCapacity` frame arriving with no
        // keypress here (a second dashboard pressing `l`) re-stamps every member, so the row
        // the fold derives from them moves too.
        let mut m = queue_board();
        m.apply_intent(UiIntent::SelectLast);
        m.apply_intent(UiIntent::SelectUp);
        assert_eq!(m.selected_queue(), Some(("ops.io", Some(1))));

        let now = m.started;
        m.apply(
            ServiceEvent::Dropped {
                service: "lonely".to_string(),
            },
            now,
        );
        m.apply(
            ServiceEvent::Added {
                service: "shipping.io-drain".to_string(),
                spec: ServiceSpec {
                    trigger_label: "Every 1m".to_string(),
                    group: "shipping".to_string(),
                    ..ServiceSpec::default()
                },
            },
            now,
        );
        assert_eq!(
            m.selected_queue(),
            Some(("ops.io", Some(1))),
            "the cursor holds the lane, not the row index"
        );

        m.apply(
            ServiceEvent::QueueCapacity {
                queue: "ops.io".to_string(),
                capacity: 4,
            },
            now,
        );
        assert_eq!(
            m.selected_queue(),
            Some(("ops.io", Some(4))),
            "a broadcast moves the row with no keypress here"
        );
        // …and every member moved with it — the row is derived from them, never stamped apart.
        for card in m.cards.iter().filter(|c| c.queue == "ops.io") {
            assert_eq!(card.queue_capacity, Some(4), "{} moved too", card.name);
        }

        // The `RowKey::Queue` fall-through: a lane has no header to climb to and no subtree to
        // descend into, so a cursor whose lane is gone lands positionally — never on nothing,
        // and never wedged on a row that no longer exists.
        let mut m = queue_board();
        m.apply_intent(UiIntent::SelectLast);
        assert_eq!(m.selected_queue().map(|(l, _)| l), Some("wide"));
        m.apply(
            ServiceEvent::Dropped {
                service: "backup.夜間".to_string(),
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

    #[test]
    fn every_operator_verb_is_inert_on_a_lane_row() {
        // The model half: a lane row is not a card and names no set of services, so the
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

    // ---- ADR-0047 #8 (amended 2026-10-20): a multi-copy service is one row ----------------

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

    /// Puts the cursor on the service row named `name`, as `g` then `j` presses would.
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
        assert_eq!(count.copies, 3);
        assert_eq!(count.states, [(Badge::Busy, 2), (Badge::Idle, 1)]);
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
    }

    #[test]
    fn the_family_badge_is_its_most_urgent_copy() {
        // The order, most urgent first — and the badge of every two-state family is the more urgent
        // one, whichever copy wears it.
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
        // …and two of three busy is `Busy`, and its breakdown counts them.
        let busy = fold(&[Badge::Busy, Badge::Busy, Badge::Idle]);
        assert_eq!(busy.badge, Badge::Busy);
        let count = busy.family.expect("a family count");
        assert_eq!(count.copies, 3);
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
            spec: ServiceSpec {
                trigger_label: "Every 1h".to_string(),
                ..ServiceSpec::default()
            },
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
            (row.queue.as_str(), row.queue_capacity),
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
    fn a_copys_close_relabel_and_log_land_on_its_own_node_in_the_family_tree() {
        // Both copies' allocators mint ids 1 and 2, so the family tree holds two nodes each
        // copy calls `2`. A close, a relabel and a log line from copy 1 must reach copy 1's
        // node — remapped onto the family's ids — and leave copy 0's same-numbered one alone.
        let a = "selfdev.develop.0";
        let b = "selfdev.develop.1";
        let mut m = family_board();
        topen_at(&mut m, a, 1, None, "run A1", tstamp_at(1, 0));
        topen_at(
            &mut m,
            a,
            2,
            Some(1),
            "cargo test — 解析",
            tstamp_at(1, 100),
        );
        topen_at(&mut m, b, 1, None, "run B1", tstamp_at(2, 0));
        topen_at(&mut m, b, 2, Some(1), "cargo build", tstamp_at(2, 100));
        tclose(&mut m, b, 2, afkd_engine::trace::NodeStatus::Failed);
        m.apply_trace(
            b,
            afkd_engine::trace::TraceEvent::Relabeled {
                id: 1,
                label: "run B1 · pass 2/3".into(),
            },
        );
        tpush(&mut m, b, Some(2), "error[E0425]: cannot find value `解析`");

        let row = m.row_card("selfdev.develop").unwrap();
        let tree = &row.trace;
        let [a1, b1] = tree.roots()[..] else {
            panic!("one root per copy: {:?}", tree.roots());
        };
        let leaf = |root: u64| tree.get(tree.get(root).unwrap().children[0]).unwrap();
        assert_eq!(
            (leaf(b1).label.as_str(), leaf(b1).status),
            ("cargo build", crate::tracetree::NodeStatus::Failed)
        );
        assert_eq!(
            (leaf(a1).label.as_str(), leaf(a1).status),
            ("cargo test — 解析", crate::tracetree::NodeStatus::Running),
            "copy 0's node 2 is not the one that closed"
        );
        assert_eq!(
            tree.get(b1).unwrap().relabel.as_deref(),
            Some("run B1 · pass 2/3")
        );
        assert_eq!(tree.get(a1).unwrap().relabel, None);
        assert_eq!(
            row.log.iter().last().and_then(|e| e.node),
            Some(leaf(b1).id),
            "the family ring's line points at copy 1's leaf"
        );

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
                    spec: ServiceSpec {
                        trigger_label: "Every 1h".into(),
                        group: "selfdev".into(),
                        ..ServiceSpec::default()
                    },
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
}
