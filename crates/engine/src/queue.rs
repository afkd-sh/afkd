//! The named cross-service mutual-exclusion lane (`queue NAME`): the slot itself, the
//! process-wide registry that shares one slot per name, and the [`StepsRunner`]
//! decorator that runs a service's bodies through it.
//!
//! A queue's parallelism is always **1**, and it covers a joined service's **fires**:
//! every fire of `run` holds the lane for its whole extent, so no two services on one
//! queue ever overlap in the work they do. A fire that comes due while the lane is held
//! **waits** and runs when the holder finishes — announcing that wait as
//! [`Reporter::queue_waiting`](crate::report::Reporter::queue_waiting), which the
//! front-end renders as its own `Queued` state rather than as a fire that has begun.
//!
//! When the lane frees it goes to the waiting fire with the **highest**
//! [`QueuePriority`] — the level its service wrote on its own `queue NAME { priority … }`
//! reference — ties broken by **arrival order**, so lane-mates at one level are granted
//! in the plain FIFO order they have always been. Three properties fall out of that and
//! are deliberate: **nothing is preempted** (the level decides who goes next, never who
//! is interrupted, so a `Low` fire that takes an hour holds the lane for an hour); a
//! **free** lane is taken by whoever asks, at any level; and priority is **strict**, so a
//! `Low` service behind a lane-mate that is always ready at a higher level can wait
//! indefinitely. There is no ageing rule — that is what asking for priority buys.
//!
//! A service's `init`/`cleanup` never take the lane, in either direction. The lane
//! serializes jobs, not the brackets around them: a service parked on its `init` has
//! not armed — its trigger is not watching, and an edit or a delivery in that window is
//! gone — and a control `Restart`, which tears the service down through `cleanup` and
//! back up through `init`, would hang for as long as a lane-mate's fire. A lifecycle
//! body therefore runs the moment the service thread reaches it, on a held lane exactly
//! as on a free one, which is byte-for-byte an unqueued service's path.
//!
//! A **claim-bearing** (forge) trigger takes the same lane one level higher: its beat
//! does irreversible remote work — the claim lock, the vendor's `on_claim` moves —
//! before it ever reaches the runner, so it acquires before it polls and holds across
//! its own fire. The [`QueuedRunner`] beneath it then re-acquires on that same thread,
//! which is why [`QueueSlot`] is **re-entrant per owning thread**: the decorator stays
//! the unconditional backstop for every trigger kind without deadlocking against a
//! trigger that already owns the lane.
//!
//! Nothing is ever dropped and no waiter limit is needed, because the depth is
//! structural: a service is one thread with a synchronous drive loop and a single
//! coalescing pending slot ([`crate::fire`]), so it can have at most **one** thing
//! waiting on the lane and the line never grows past *(services naming it) − 1*. The
//! ticket exists only to make the order fair, not to bound it — which is also why the
//! grant scans the line rather than indexing it: at that length a scan is the honest
//! implementation, and it is the same reason a fourth priority level would not pay.
//!
//! The lane is **process-local**: an in-memory `Arc`, not a file lock, so two daemons
//! on one host share nothing.
//!
//! Shaped on [`crate::active_runs`]: a small, self-contained primitive plus the one
//! decorator that uses it, both unit-tested here.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;

use afkd_config::{QueuePriority, Step};

use crate::context::RunContext;
use crate::report::ReportHandle;
use crate::signal::Signal;
use crate::step::{RunFacts, StepsRunner};
use crate::sync::{lock, StopToken, STOP_POLL};

/// One lane: a mutual-exclusion slot of parallelism 1 with a priority waiting line.
///
/// Waiters take a ticket on arrival and win only as the **best** waiter — the highest
/// [`QueuePriority`], then the lowest ticket — so the lane is granted by level and then
/// in arrival order, rather than to whoever the OS happens to wake.
pub struct QueueSlot {
    /// The lane's resolved name, carried for the wait's announcement only — never a
    /// lookup key (the registry owns the name → slot mapping).
    name: String,
    state: Mutex<SlotState>,
    woken: Condvar,
}

#[derive(Default)]
struct SlotState {
    /// Whether a guard is currently out.
    held: bool,
    /// The thread the live guard belongs to, `None` when the lane is free. A second
    /// acquire from that **same** thread is a re-entry, not a waiter: it is granted a
    /// no-op guard, takes no ticket, and leaves `held`/`holder` to the outer guard.
    ///
    /// This exists for exactly one shape: a claim-bearing (forge) trigger takes the lane
    /// above its poll and then fires through the [`QueuedRunner`] beneath it *inline, on
    /// its own service thread*. It is not a general recursive lock — a runner that ever
    /// handed a fire to **another** thread would make that thread a genuine waiter on a
    /// lane its own beat holds, and it would park until the stop.
    holder: Option<ThreadId>,
    /// The next ticket to hand out; monotonic for the lifetime of the slot.
    next_ticket: u64,
    /// The live waiters, in arrival order. One is removed when it wins the lane **or**
    /// when its waiter abandons the wait on a flipped stop — an abandoned waiter left in
    /// the line could wedge everyone behind it. Both removals go by **ticket id**, never
    /// by position: the winner is not necessarily the front (see [`best_ticket`]).
    waiting: VecDeque<Waiter>,
}

/// One caller parked on the lane: its arrival ticket and the level it waits at.
#[derive(Clone, Copy, Debug)]
struct Waiter {
    /// The monotonic arrival ticket — the tie-break between equal levels, and the id
    /// both removal paths address a waiter by.
    ticket: u64,
    /// The level the caller's service wrote on its lane reference.
    priority: QueuePriority,
}

impl QueueSlot {
    /// A free lane named `name`.
    pub fn new(name: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            state: Mutex::new(SlotState::default()),
            woken: Condvar::new(),
        })
    }

    /// The lane's name — the lane a queued fire names on its `queue_waiting` event.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Take the lane at `priority`, **abandoning the wait** if `stop` flips first:
    /// `Some(guard)` once this caller is the best waiter on a free lane, `None` when the
    /// stop won.
    ///
    /// This is the lane's **only** entry, so every wait it can produce is stop-aware.
    /// The wait parks in [`STOP_POLL`] slices and re-checks the token on each wake, so a
    /// `q`/SIGINT drains a daemon whose services are all blocked on one queue within the
    /// normal grace.
    ///
    /// It is the **wait** the stop cuts, not the acquire: a free lane is taken at any
    /// level even under an already-flipped token, so a queued service's uncontended fire
    /// behaves exactly like an unqueued one and the decorator adds no second reason to
    /// skip a fire the drive loop already decided to run.
    ///
    /// The level is an **argument** rather than a defaulted one: every caller states the
    /// level it waits at, so none can silently inherit `Normal`. In production it always
    /// comes off a [`Lane`], which carries the service's configured level for it.
    pub fn acquire(&self, priority: QueuePriority, stop: &StopToken) -> Option<QueueGuard<'_>> {
        self.acquire_notifying(priority, stop, || {})
    }

    /// [`acquire`](Self::acquire), calling `on_wait` **once** if this caller actually has
    /// to wait — the seam a forge beat narrates its pre-poll block through and the one
    /// [`QueuedRunner`] announces a queued fire on, so a wait is never silent.
    ///
    /// The decision to notify is taken inside the acquire's own critical section, off the
    /// state the loop is looping on, so the harmful half of the race cannot happen: a
    /// caller that waits always notifies. The harmless half is not ruled out — `on_wait`
    /// runs with the state lock **dropped** (a notice must never run under the slot
    /// mutex), so a lane freed in that window narrates a wait that turned out to be
    /// microseconds. The line is true at the instant it was decided, and claims no more.
    ///
    /// A free lane and a re-entrant acquire both notify nothing: neither waited.
    pub fn acquire_notifying(
        &self,
        priority: QueuePriority,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<QueueGuard<'_>> {
        let mut state = lock(&self.state);
        if state.holder == Some(std::thread::current().id()) {
            return Some(QueueGuard::reentrant());
        }
        let ticket = take_ticket(&mut state, priority);
        let mut notify = Some(on_wait);
        loop {
            if is_next(&state, ticket) {
                grant(&mut state, ticket);
                return Some(QueueGuard::held(self));
            }
            if stop.is_stopped() {
                // Drop this waiter and wake the line: someone else is now the best
                // waiter, and nothing else will ever remove this one.
                state.waiting.retain(|w| w.ticket != ticket);
                self.woken.notify_all();
                return None;
            }
            if let Some(notify) = notify.take() {
                // Announce the wait off the mutex, then re-read: the loop head decides
                // afresh, so a lane freed in the gap is taken rather than waited on.
                drop(state);
                notify();
                state = lock(&self.state);
                continue;
            }
            let (next, _timeout) = self
                .woken
                .wait_timeout(state, STOP_POLL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }

    /// Take a **free** lane, for a test that needs it held while it asserts.
    ///
    /// A pure test seam with no production caller: it acquires under an already-flipped
    /// stop, so a fixture that meets a *contended* lane panics on the spot instead of
    /// parking on it. `pub` for the same reason [`waiting`](Self::waiting) is — the
    /// forge spine's and the app's lane tests live outside this crate, where a
    /// `pub(crate)` seam is invisible.
    ///
    /// The level is [`QueuePriority::Normal`] and does not matter: a free lane is taken
    /// at any level, and a held one panics rather than queueing at either.
    ///
    /// # Panics
    ///
    /// If the lane is already held by another thread.
    pub fn hold(&self) -> QueueGuard<'_> {
        let stop = StopToken::new();
        stop.stop();
        match self.acquire(QueuePriority::Normal, &stop) {
            Some(guard) => guard,
            None => panic!("`{}` was already held; `hold` takes a free lane", self.name),
        }
    }

    /// How many callers are currently in the waiting line — an observation point for
    /// the tests that need "the other service really *is* blocked on this lane" as a
    /// fact rather than as a sleep. `pub` because the forge spine's own lane tests live
    /// in `afkd-forge`, where a `pub(crate)` seam is invisible; nothing in the production
    /// path reads it, and the lane's behaviour must never depend on it.
    pub fn waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    /// Release the lane and wake the line. Called from [`QueueGuard::drop`] only.
    ///
    /// **`notify_all`, never `notify_one`:** one `Condvar` serves every waiter and the
    /// wake condition is *per-ticket* (being the best waiter), so a `notify_one` may
    /// wake a waiter that is not, which re-checks, fails, and parks again while the one
    /// that would win is never woken. Every wait on this lane is
    /// [`acquire`](Self::acquire)'s, which re-checks within a `STOP_POLL` slice, so that
    /// is promptness and ordering hygiene rather than a hang guard — the same choice
    /// [`crate::sync`]'s stop flip and the test doubles already make.
    fn release(&self) {
        {
            let mut state = lock(&self.state);
            state.held = false;
            state.holder = None;
        }
        self.woken.notify_all();
    }
}

impl std::fmt::Debug for QueueSlot {
    /// Report the lane's name and whether it is held; the `Condvar` internals are not
    /// meaningful to print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueueSlot")
            .field("name", &self.name)
            .field("held", &lock(&self.state).held)
            .finish()
    }
}

/// Take the next ticket and join the back of the line at `priority`.
fn take_ticket(state: &mut SlotState, priority: QueuePriority) -> u64 {
    let ticket = state.next_ticket;
    state.next_ticket += 1;
    state.waiting.push_back(Waiter { ticket, priority });
    ticket
}

/// The ticket the lane would go to next: the **highest** priority waiting, ties broken
/// by the **lowest** (earliest) ticket. `None` when nobody is waiting.
///
/// Ordering on [`QueuePriority::rank`] rather than on variant order is what leaves a
/// numeric spelling of the level a grammar-only change later. `max_by_key` keeps the
/// *last* maximum, so the ticket half is reversed to make the earliest arrival win.
fn best_ticket(state: &SlotState) -> Option<u64> {
    state
        .waiting
        .iter()
        .max_by_key(|w| (w.priority, std::cmp::Reverse(w.ticket)))
        .map(|w| w.ticket)
}

/// Whether `ticket` may take the lane now: it is the best waiter and no guard is out.
fn is_next(state: &SlotState, ticket: u64) -> bool {
    !state.held && best_ticket(state) == Some(ticket)
}

/// Hand the lane to the calling thread: mark it held, record the holder, and remove the
/// **winning** ticket — by id, since the winner need not be at the front. Both grant
/// sites go through here so the two cannot drift.
fn grant(state: &mut SlotState, ticket: u64) {
    state.held = true;
    state.holder = Some(std::thread::current().id());
    state.waiting.retain(|w| w.ticket != ticket);
}

/// The held lane, released on drop.
pub struct QueueGuard<'a> {
    /// The lane to release when this guard drops, or `None` for a **re-entrant** guard:
    /// one handed to a thread that already holds the lane, which owns nothing and must
    /// release nothing. Only the outer guard's drop frees the lane.
    slot: Option<&'a QueueSlot>,
}

impl<'a> QueueGuard<'a> {
    /// The guard for a caller that just won `slot`.
    fn held(slot: &'a QueueSlot) -> Self {
        Self { slot: Some(slot) }
    }

    /// The no-op guard for a thread that already holds the lane.
    fn reentrant() -> Self {
        Self { slot: None }
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            slot.release();
        }
    }
}

/// One service's **place on a lane**: the shared slot plus the level that service waits
/// at — the runtime twin of [`afkd_config::QueueRef`].
///
/// The value that threads a lane through every seam that used to carry a bare
/// `Arc<QueueSlot>` ([`SupervisedService::queue`](crate::SupervisedService::queue), the
/// forge trigger, [`QueuedRunner`]), so no seam can carry the slot without the level.
/// Two services on one lane hold two `Lane`s over **one** `Arc`, differing only in the
/// level each carries into its acquire — which is exactly what the exclusion needs and
/// what the priority means.
///
/// `Clone` because the app hands the same lane to a claim-bearing trigger and to the
/// service's runner; cloning shares the slot, it never mints a second one.
#[derive(Clone, Debug)]
pub struct Lane {
    slot: Arc<QueueSlot>,
    priority: QueuePriority,
}

impl Lane {
    /// A place on `slot` at `priority`.
    pub fn new(slot: Arc<QueueSlot>, priority: QueuePriority) -> Self {
        Self { slot, priority }
    }

    /// The shared slot — the identity two lane-mates have in common.
    pub fn slot(&self) -> &Arc<QueueSlot> {
        &self.slot
    }

    /// The level this service waits at.
    pub fn priority(&self) -> QueuePriority {
        self.priority
    }

    /// The lane's name — what a queued fire announces its wait on.
    pub fn name(&self) -> &str {
        self.slot.name()
    }

    /// Take the lane at this service's own level ([`QueueSlot::acquire`]).
    pub fn acquire(&self, stop: &StopToken) -> Option<QueueGuard<'_>> {
        self.slot.acquire(self.priority, stop)
    }

    /// Take the lane at this service's own level, announcing a real wait
    /// ([`QueueSlot::acquire_notifying`]).
    pub fn acquire_notifying(
        &self,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<QueueGuard<'_>> {
        self.slot.acquire_notifying(self.priority, stop, on_wait)
    }
}

impl From<Arc<QueueSlot>> for Lane {
    /// A place on `slot` at the default level — the one a bare `queue NAME` buys.
    fn from(slot: Arc<QueueSlot>) -> Self {
        Self::new(slot, QueuePriority::default())
    }
}

/// The process-wide name → lane registry: every service naming `heavy` shares one
/// [`QueueSlot`].
///
/// Minted once at the composition root (beside [`ActiveRuns`](crate::active_runs)) and
/// threaded into the boot build **and** every cold reload, so a reload re-derives the
/// *same* slot rather than minting a second `heavy` and letting two generations run
/// concurrently. Keyed on the **resolved** canonical name `validate` stamped onto the
/// service, so a bare cross-namespace reference and its qualified spelling land on one
/// lane.
#[derive(Debug, Default)]
pub struct QueueRegistry {
    slots: Mutex<HashMap<String, Arc<QueueSlot>>>,
}

impl QueueRegistry {
    /// A registry with no lanes yet, shared as an `Arc`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The lane named `name`, minting it on first use.
    pub fn slot(&self, name: &str) -> Arc<QueueSlot> {
        Arc::clone(
            lock(&self.slots)
                .entry(name.to_string())
                .or_insert_with(|| QueueSlot::new(name)),
        )
    }
}

/// A [`StepsRunner`] decorator that runs the service's **fires** through one
/// [`QueueSlot`]; `init`/`cleanup` pass straight through (see
/// [`run_body`](StepsRunner::run_body)).
///
/// Wired **outside** the `ReportingRunner` (`QueuedRunner { ReportingRunner {
/// ServiceRunner } }`), deliberately: the wait is a state of its own
/// (`Reporter::queue_waiting`, the front-end's `Queued` badge), and it can only be
/// announced *before* the fire if it happens above the bracket. Two consequences fall
/// out of that order, and they are the point of it: the engine-measured fire span
/// **excludes** the wait, so a fire that queued an hour still reports its body time; and
/// a fire whose wait the stop cuts short returns [`RunFacts::none`] without ever reaching
/// the reporter, so a shutdown never logs a fire that did not run.
///
/// Because the decorator is outermost, **both** of its fire entries are live production
/// paths: a keyless trigger's bare-signal fire enters at `run_once` here and is funnelled
/// into `run_once_facts` by the reporter beneath.
///
/// A claim-bearing (forge) trigger holds the lane from before its poll, so by the time
/// its fire reaches here the acquire is a re-entrant no-op that neither waits nor can be
/// cut short. It announces nothing **because the beat above already announced both
/// edges**: its pre-poll wait raises the `queue_waiting` (plus its narration), and the
/// `Reporter::check_started` it raises the instant it wins the lane is that wait's close
/// as well as the open of the vendor window that follows. The decorator stays the
/// unconditional backstop for every trigger kind.
pub struct QueuedRunner {
    inner: Arc<dyn StepsRunner + Send + Sync>,
    lane: Lane,
    /// The service's report handle. Carried rather than read off the context: sitting
    /// *above* the `ReportingRunner` means the context reaching here has not been
    /// stamped yet, so this is the same handle `build_retained` hands the reporter,
    /// cloned.
    report: ReportHandle,
}

impl QueuedRunner {
    /// Gate `inner`'s every fire on `lane`, announcing a real wait on `report`.
    pub fn new(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        lane: Lane,
        report: ReportHandle,
    ) -> Self {
        Self {
            inner,
            lane,
            report,
        }
    }

    /// Take the lane for a fire **at the service's configured level**, announcing the
    /// wait **once** if it actually parks: the service is `Queued` for as long as this
    /// call takes, and the `fire_started` the reporter beneath emits on the way in is the
    /// announcement's matching close. A free lane and a re-entrant (forge) acquire notify
    /// nothing — neither waited.
    fn acquire(&self, base: &RunContext) -> Option<QueueGuard<'_>> {
        self.lane
            .acquire_notifying(&base.stop, || self.report.queue_waiting(self.lane.name()))
    }
}

impl StepsRunner for QueuedRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        // NOT delegated to `self.run_once_facts` the way `ReportingRunner::run_once`
        // does: `run_once` and `run_once_facts` are distinct **inner** entry points, so
        // funnelling would silently re-route an inner runner's bare-signal fire into its
        // facts entry. (With the decorator outermost this is a live production path — a
        // keyless trigger's bare-signal fire enters here first, and the reporter beneath
        // is what funnels it onward.)
        match self.acquire(base) {
            // The stop cut the wait: nothing ran and nothing failed.
            None => Signal::Proceed,
            Some(_guard) => self.inner.run_once(base),
        }
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        match self.acquire(base) {
            None => RunFacts::none(),
            Some(_guard) => self.inner.run_once_facts(base),
        }
    }

    fn run_body(&self, base: &RunContext, body: &[Step]) -> Signal {
        // Deliberately transparent: the lane serializes jobs, not the brackets around
        // them. Gating `init` would park a service un-armed behind a lane-mate's fire —
        // trigger not yet watching, an edit in that window gone — and gating `cleanup`
        // would make a control `Restart` hang for the length of that fire, since it
        // tears the service down through `cleanup` and back up through `init`. Empty or
        // not, a lifecycle body runs the moment the service thread reaches it.
        self.inner.run_body(base, body)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::context::RunToken;
    use crate::report::{ReportHandle, Reporter};
    use crate::testutil::{RecordingReporter, RecordingRunner, ScriptRunner};

    /// A runner that holds each entry for a beat and records its kind, so the test can
    /// assert what ran. A **fire** also increments a shared live-holder counter that
    /// **panics on a second holder**, so two overlapping fires fail loudly however brief
    /// the overlap is. A lifecycle body is deliberately not counted: it never takes the
    /// lane, so it may legitimately run beside anything.
    struct Recorder {
        live: Arc<AtomicUsize>,
        runs: Arc<Mutex<Vec<String>>>,
    }

    impl Recorder {
        fn new() -> Self {
            Self {
                live: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn enter(&self, tag: &str) -> Signal {
            lock(&self.runs).push(tag.to_string());
            let exclusive = tag == "fire";
            if exclusive {
                let seen = self.live.fetch_add(1, Ordering::SeqCst) + 1;
                assert_eq!(seen, 1, "two fires were inside the lane at once");
            }
            thread::sleep(Duration::from_millis(5));
            if exclusive {
                self.live.fetch_sub(1, Ordering::SeqCst);
            }
            Signal::Proceed
        }
    }

    impl StepsRunner for Recorder {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.enter("fire")
        }

        fn run_body(&self, _base: &RunContext, body: &[Step]) -> Signal {
            self.enter(if body.is_empty() { "empty" } else { "body" })
        }
    }

    /// A bare run context — the shape every fire/lifecycle call is handed.
    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// A non-empty lifecycle body — the shape a queued service's `init`/`cleanup` hands
    /// the decorator.
    fn a_body() -> Vec<Step> {
        RecordingRunner::body("cleanup")
    }

    /// How many tickets are currently in the line.
    fn queued(slot: &QueueSlot) -> usize {
        slot.waiting()
    }

    /// Spin (in small sips) until `cond` holds, panicking past a generous deadline so a
    /// wedged test fails rather than hangs.
    fn wait_until(cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "condition never became true");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Spin until `cond` holds, and **flip `stop`** rather than panicking if it never
    /// does — the shape every grant-order test needs.
    ///
    /// A wedged line is the failure mode the ordering rewrite can actually produce (hand
    /// the lane to one ticket while dequeuing another and everyone behind parks forever),
    /// and a waiter parked forever is a *hang*, not a red test: a panic raised here would
    /// unwind into `thread::scope`'s join and stop there. Flipping the shared stop lets
    /// every parked waiter abandon, the scope join, and the caller's order assertion fail
    /// out loud with what it actually saw.
    fn settle_or_cut(stop: &StopToken, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            if Instant::now() >= deadline {
                stop.stop();
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_free_lane_is_taken_and_released_on_drop() {
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        {
            let _guard = slot.acquire(QueuePriority::Normal, &stop).unwrap();
            assert!(lock(&slot.state).held);
        }
        assert!(!lock(&slot.state).held);
        // And it is takeable again.
        drop(slot.acquire(QueuePriority::Normal, &stop).unwrap());
    }

    #[test]
    fn acquire_is_mutually_exclusive_under_contention() {
        let slot = QueueSlot::new("heavy");
        let live = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            for _ in 0..8 {
                let slot = Arc::clone(&slot);
                let live = Arc::clone(&live);
                scope.spawn(move || {
                    let stop = StopToken::new();
                    for _ in 0..50 {
                        let _guard = slot
                            .acquire(QueuePriority::Normal, &stop)
                            .expect("an un-flipped stop");
                        let seen = live.fetch_add(1, Ordering::SeqCst) + 1;
                        assert_eq!(seen, 1, "two holders were inside the lane at once");
                        thread::sleep(Duration::from_micros(50));
                        live.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn waiters_acquire_in_arrival_order() {
        // The equal-level case, which is the whole of today's behaviour: three waiters
        // at one level are granted in the order they arrived. Unchanged by priority —
        // the tie-break IS arrival order — so this test keeps its assertions and gains
        // only the level word at its call site.
        let slot = QueueSlot::new("heavy");
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = slot.hold();
        thread::scope(|scope| {
            // Each waiter is demonstrably behind the previous one: the next is spawned
            // only once this one has joined the line.
            for id in 0..3 {
                let waiter = Arc::clone(&slot);
                let order = Arc::clone(&order);
                scope.spawn(move || {
                    let _guard = waiter
                        .acquire(QueuePriority::Normal, &StopToken::new())
                        .expect("an un-flipped stop");
                    lock(&order).push(id);
                });
                wait_until(|| queued(&slot) == id + 1);
            }
            drop(held);
        });
        assert_eq!(*lock(&order), vec![0, 1, 2]);
    }

    #[test]
    fn the_lane_is_granted_by_priority_then_arrival_order() {
        // The feature, in one line of arrivals: with the lane held, a `low`, a `high`
        // and a second `low` join in that order. On release the lane goes to the `high`
        // — however late it arrived — and then to the two `low`s in the order THEY
        // arrived, so equal levels are byte-for-byte the FIFO above.
        //
        // Each waiter is demonstrably behind the previous one (the next is spawned only
        // once this one is observably in the line), so the arrival order is a fact rather
        // than a scheduling hope, and the winning ticket is chosen under the slot's own
        // mutex — the result is deterministic, not a race the test happens to win.
        let slot = QueueSlot::new("heavy");
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = slot.hold();
        // The waiters share one stop, flipped only if the line never drains — see
        // `settle_or_cut`. Nothing flips it on the healthy path.
        let stop = StopToken::new();
        thread::scope(|scope| {
            for (index, (tag, priority)) in [
                ("low-first", QueuePriority::Low),
                ("high", QueuePriority::High),
                ("low-second", QueuePriority::Low),
            ]
            .into_iter()
            .enumerate()
            {
                let waiter = Arc::clone(&slot);
                let order = Arc::clone(&order);
                let stop = stop.clone();
                scope.spawn(move || {
                    if let Some(_guard) = waiter.acquire(priority, &stop) {
                        lock(&order).push(tag);
                    }
                });
                wait_until(|| queued(&slot) == index + 1);
            }
            drop(held);
            settle_or_cut(&stop, || lock(&order).len() == 3);
        });
        assert_eq!(*lock(&order), vec!["high", "low-first", "low-second"]);
    }

    #[test]
    fn a_free_lane_is_taken_at_any_level_even_under_a_flipped_stop() {
        // A free lane is nobody's to lose: the acquire on an idle slot is the uncontended
        // fast path at every level, and it is the *wait* the stop cuts — so an
        // already-flipped token still takes it. A `low` service on an idle lane must not
        // pay a millisecond for being polite.
        for priority in [
            QueuePriority::Low,
            QueuePriority::Normal,
            QueuePriority::High,
        ] {
            let slot = QueueSlot::new("heavy");
            let live = StopToken::new();
            assert!(
                slot.acquire(priority, &live).is_some(),
                "{priority:?} could not take an idle lane"
            );
            assert_eq!(queued(&slot), 0, "{priority:?} left a ticket behind");

            let flipped = StopToken::new();
            flipped.stop();
            let fresh = QueueSlot::new("heavy");
            assert!(
                fresh.acquire(priority, &flipped).is_some(),
                "{priority:?} refused an idle lane under a flipped stop"
            );
        }
    }

    #[test]
    fn an_abandoned_wait_is_dropped_by_ticket_even_when_it_is_the_one_that_would_win() {
        // The second removal path, with priorities in play: a `low` waits first and a
        // `high` joins behind it, so the waiter that abandons is neither at the front of
        // the line nor the one a positional removal would take. If the abandon dropped
        // the front instead of the ticket, the `low` would vanish and the `high` would
        // park forever on a stop it already lost — the line would wedge.
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let stop = StopToken::new();
        let cut = StopToken::new();
        let served = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            {
                let slot = Arc::clone(&slot);
                let served = Arc::clone(&served);
                // The `low` waits on its OWN token — the one the test flips only if the
                // line never drains — so the deliberate flip below cuts the `high`'s wait
                // and nothing else, and a wedge reds on the assertion instead of hanging.
                let cut = cut.clone();
                scope.spawn(move || {
                    if slot.acquire(QueuePriority::Low, &cut).is_some() {
                        served.store(1, Ordering::SeqCst);
                    }
                });
            }
            wait_until(|| queued(&slot) == 1);
            let abandoning = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                scope.spawn(move || slot.acquire(QueuePriority::High, &stop).is_none())
            };
            wait_until(|| queued(&slot) == 2);
            stop.stop();
            assert!(
                abandoning.join().unwrap(),
                "the stop-cut wait took the lane"
            );
            assert_eq!(
                queued(&slot),
                1,
                "the abandoned ticket is still in the line"
            );
            drop(held);
            settle_or_cut(&cut, || served.load(Ordering::SeqCst) == 1);
        });
        assert_eq!(
            served.load(Ordering::SeqCst),
            1,
            "the line wedged behind the abandoned `high`"
        );
    }

    #[test]
    fn acquire_abandons_the_wait_when_the_stop_flips_and_leaves_the_line_usable() {
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let stop = StopToken::new();
        let next = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            let abandoning = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                scope.spawn(move || slot.acquire(QueuePriority::Normal, &stop).is_none())
            };
            // The abandoning waiter is at the head of the line and the second one is
            // behind it, so the second can only ever be served if the abandoned ticket
            // is really removed rather than left wedging the head.
            wait_until(|| queued(&slot) == 1);
            {
                let slot = Arc::clone(&slot);
                let next = Arc::clone(&next);
                scope.spawn(move || {
                    let _guard = slot
                        .acquire(QueuePriority::Normal, &StopToken::new())
                        .expect("an un-flipped stop");
                    next.store(1, Ordering::SeqCst);
                });
            }
            wait_until(|| queued(&slot) == 2);
            stop.stop();
            assert!(
                abandoning.join().unwrap(),
                "the stop-cut wait took the lane"
            );
            drop(held);
        });
        assert_eq!(next.load(Ordering::SeqCst), 1, "the line wedged behind it");
    }

    #[test]
    fn a_free_lane_is_taken_even_under_a_flipped_stop() {
        // It is the *wait* the stop cuts, not the acquire: an uncontended fire on a
        // queued service behaves exactly like an unqueued one, so the decorator never
        // becomes a second reason to skip a fire the drive loop already decided to run.
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        stop.stop();
        assert!(slot.acquire(QueuePriority::Normal, &stop).is_some());
    }

    #[test]
    fn a_reentrant_acquire_is_a_no_op_guard_and_only_the_outer_drop_releases() {
        // The shape a claim-bearing trigger creates: it holds the lane across its own
        // fire, and the `QueuedRunner` beneath it acquires again on that same thread.
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        let outer = slot
            .acquire(QueuePriority::Normal, &stop)
            .expect("a free lane");
        let granted = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            {
                let slot = Arc::clone(&slot);
                let granted = Arc::clone(&granted);
                scope.spawn(move || {
                    let _guard = slot
                        .acquire(QueuePriority::Normal, &StopToken::new())
                        .expect("an un-flipped stop");
                    granted.store(1, Ordering::SeqCst);
                });
            }
            wait_until(|| queued(&slot) == 1);
            // The re-entry asks for a DIFFERENT level than the outer guard took: the
            // no-op guard is keyed on the owning thread, never on the level, so a
            // claim-bearing beat that holds the lane and then fires through the decorator
            // beneath it re-enters whatever either of the two says.
            let inner = slot
                .acquire(QueuePriority::High, &stop)
                .expect("a re-entry is granted at once");
            assert_eq!(queued(&slot), 1, "the re-entry took a ticket");
            assert!(lock(&slot.state).held);
            // Dropping the INNER guard releases nothing: the lane is still the outer
            // guard's, and the waiter is still parked behind it.
            drop(inner);
            assert!(lock(&slot.state).held, "the inner drop freed the lane");
            assert_eq!(granted.load(Ordering::SeqCst), 0, "it took a held lane");
            drop(outer);
        });
        assert_eq!(
            granted.load(Ordering::SeqCst),
            1,
            "the outer drop never freed the lane"
        );
    }

    #[test]
    fn a_notifying_acquire_announces_a_real_wait_once_and_an_unwaited_lane_never() {
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        let notices = Arc::new(AtomicUsize::new(0));
        let notice = || {
            let notices = Arc::clone(&notices);
            move || {
                notices.fetch_add(1, Ordering::SeqCst);
            }
        };
        // A free lane waited for nothing, so it announces nothing…
        let outer = slot
            .acquire_notifying(QueuePriority::Normal, &stop, notice())
            .expect("a free lane");
        // …and neither does a re-entry on the holder's own thread.
        drop(slot.acquire_notifying(QueuePriority::Normal, &stop, notice()));
        assert_eq!(notices.load(Ordering::SeqCst), 0, "an unwaited lane spoke");
        thread::scope(|scope| {
            let waiter = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                let notice = notice();
                scope.spawn(move || {
                    slot.acquire_notifying(QueuePriority::Normal, &stop, notice)
                        .is_some()
                })
            };
            wait_until(|| queued(&slot) == 1);
            // Several `STOP_POLL` slices of waiting: the notice is once per wait, never
            // once per wake.
            thread::sleep(STOP_POLL * 3);
            drop(outer);
            assert!(waiter.join().unwrap(), "the waiter never got the lane");
        });
        assert_eq!(notices.load(Ordering::SeqCst), 1, "one notice per wait");
    }

    #[test]
    fn a_queued_fire_whose_stop_flips_never_runs_the_body() {
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(
            Arc::clone(&inner) as Arc<_>,
            Lane::from(Arc::clone(&slot)),
            ReportHandle::noop(),
        );
        let held = slot.hold();
        let stop = StopToken::new();
        let ctx = base().with_stop(stop.clone());
        thread::scope(|scope| {
            let fire = scope.spawn(|| runner.run_once_facts(&ctx));
            wait_until(|| queued(&slot) == 1);
            stop.stop();
            let facts = fire.join().unwrap();
            // Nothing ran and nothing failed (D3), so the fire proceeds.
            assert!(matches!(facts.outcome, Signal::Proceed));
        });
        drop(held);
        assert_eq!(inner.runs(), 0, "the queued body ran after the stop");
    }

    #[test]
    fn a_bare_signal_fire_is_gated_and_stop_aware_too() {
        // With the decorator outermost, `run_once` is a live production path: a keyless
        // trigger's bare-signal fire enters here, and the reporter *beneath* is what
        // funnels it onward — so both entries have to gate and both have to be stop-aware.
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(
            Arc::clone(&inner) as Arc<_>,
            Lane::from(Arc::clone(&slot)),
            ReportHandle::noop(),
        );
        let held = slot.hold();
        let stop = StopToken::new();
        let ctx = base().with_stop(stop.clone());
        thread::scope(|scope| {
            let fire = scope.spawn(|| runner.run_once(&ctx));
            wait_until(|| queued(&slot) == 1);
            stop.stop();
            assert!(matches!(fire.join().unwrap(), Signal::Proceed));
        });
        drop(held);
        assert_eq!(inner.runs(), 0, "the queued body ran after the stop");
        // With a free lane and a fresh token it does run the inner fire.
        assert!(matches!(runner.run_once(&base()), Signal::Proceed));
        assert_eq!(inner.runs(), 1);
    }

    #[test]
    fn no_lifecycle_body_touches_the_lane() {
        // The carve-out, both halves: empty or not, a lifecycle body runs the moment the
        // service thread reaches it. A body that queued would park an un-armed service —
        // and a control `Restart` — behind a lane-mate's fire.
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let runner = QueuedRunner::new(
            inner as Arc<_>,
            Lane::from(Arc::clone(&slot)),
            ReportHandle::noop(),
        );
        // The holder is a *different* thread, and that is load-bearing: `run_body` on the
        // holder's own thread would re-enter the lane and pass even with the carve-out
        // gone. The holder parks until the assertions are done — but gives up after a
        // bounded grace, so a regression fails on the elapsed assertion below instead of
        // deadlocking the suite.
        let release = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            {
                let slot = Arc::clone(&slot);
                let release = Arc::clone(&release);
                scope.spawn(move || {
                    let _held = slot.hold();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while release.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(2));
                    }
                });
            }
            wait_until(|| lock(&slot.state).held);
            let started = Instant::now();
            for body in [Vec::new(), a_body()] {
                assert!(matches!(runner.run_body(&base(), &body), Signal::Proceed));
                assert_eq!(queued(&slot), 0, "a lifecycle body took a ticket");
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "a lifecycle body waited on the lane"
            );
            release.store(1, Ordering::SeqCst);
        });
        // Both reached the inner runner, so neither was skipped rather than un-gated.
        assert_eq!(*lock(&runs), vec!["empty".to_string(), "body".to_string()]);
    }

    #[test]
    fn every_fire_of_one_runner_serializes_but_a_lifecycle_body_does_not() {
        // The decorator's two fire entries share one lane — a facts fire and a
        // bare-signal fire driven concurrently never overlap (the recorder's live counter
        // panics if two are ever inside at once) — while the lifecycle body alongside
        // them runs whenever it likes and is not counted.
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let runner = QueuedRunner::new(inner as Arc<_>, Lane::from(slot), ReportHandle::noop());
        let ctx = base();
        let body = a_body();
        thread::scope(|scope| {
            scope.spawn(|| runner.run_once_facts(&ctx));
            scope.spawn(|| runner.run_body(&ctx, &body));
            scope.spawn(|| runner.run_once(&ctx));
        });
        let mut seen = lock(&runs).clone();
        seen.sort();
        assert_eq!(seen, vec!["body", "fire", "fire"]);
    }

    #[test]
    fn a_waiting_fire_names_its_lane_but_a_lifecycle_body_is_silent() {
        // The announcement is the **wait**, not the fire: a fire that genuinely parks
        // names the lane it is parked on, once, before it has run a step — while a
        // lifecycle body, which never takes the lane at all, has no wait to announce.
        // The lane name is namespaced, since that is what the resolver stamps on a
        // cross-namespace reference and what the info view has to render.
        let slot = QueueSlot::new("ops::heavy");
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let reporter = RecordingReporter::shared();
        let runner = QueuedRunner::new(
            inner as Arc<_>,
            Lane::from(Arc::clone(&slot)),
            ReportHandle::new(Arc::clone(&reporter) as Arc<dyn Reporter>, "svc"),
        );
        let ctx = base();
        // The holder is a *different* thread, and that is load-bearing twice over: a hold
        // taken here would make the fire's own acquire a silent re-entry, and `run_body`
        // would re-enter too and pass with the carve-out gone. It gives up after a bounded
        // grace so a regression fails rather than deadlocking the suite.
        let release = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            {
                let slot = Arc::clone(&slot);
                let release = Arc::clone(&release);
                scope.spawn(move || {
                    let _held = slot.hold();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while release.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(2));
                    }
                });
            }
            wait_until(|| lock(&slot.state).held);
            // Both lifecycle shapes, empty and not, against the held lane: silent.
            for body in [Vec::new(), a_body()] {
                runner.run_body(&ctx, &body);
            }
            assert!(
                reporter.snapshot().is_empty(),
                "a lifecycle body announced a lane it never took: {:?}",
                reporter.snapshot()
            );
            // Now a fire, which does park — and is released only once it is observably in
            // the line, so the wait it announces is a real one.
            let fire = scope.spawn(|| runner.run_once_facts(&ctx));
            wait_until(|| queued(&slot) == 1);
            // Several `STOP_POLL` slices parked: one announcement per wait, not per wake.
            thread::sleep(STOP_POLL * 3);
            release.store(1, Ordering::SeqCst);
            fire.join().unwrap();
        });
        // Every entry reached the inner runner, so each was un-gated or released rather
        // than skipped — the silence above is the announcement's, not a dead path's.
        assert_eq!(
            *lock(&runs),
            vec!["empty".to_string(), "body".to_string(), "fire".to_string()]
        );
        assert_eq!(
            reporter.snapshot(),
            vec!["queued:svc:ops::heavy".to_string()],
            "a waiting fire names its lane exactly once, and nothing else does"
        );
    }

    #[test]
    fn a_lane_at_any_level_gates_only_fires_and_announces_one_wait() {
        // The level decides who the lane goes to next,
        // and nothing else. Both lifecycle shapes (empty and non-empty) still run the
        // moment the service thread reaches them — on a held lane, taking no ticket and
        // announcing nothing — so a `high` service cannot arm sooner and a `low` one
        // cannot be delayed in arming or in a `[r]` restart. The fire that follows is the
        // only thing that parks, and it names its lane exactly once.
        for priority in [QueuePriority::Low, QueuePriority::High] {
            let slot = QueueSlot::new("ops::媒体-heavy");
            let inner = Arc::new(Recorder::new());
            let runs = Arc::clone(&inner.runs);
            let reporter = RecordingReporter::shared();
            let runner = QueuedRunner::new(
                inner as Arc<_>,
                Lane::new(Arc::clone(&slot), priority),
                ReportHandle::new(Arc::clone(&reporter) as Arc<dyn Reporter>, "svc"),
            );
            let ctx = base();
            // The holder is a *different* thread, and that is load-bearing twice over: a
            // hold taken here would make the fire's own acquire a silent re-entry, and
            // `run_body` would re-enter too and pass with the carve-out gone. It gives up
            // after a bounded grace so a regression fails rather than deadlocking.
            let release = Arc::new(AtomicUsize::new(0));
            thread::scope(|scope| {
                {
                    let slot = Arc::clone(&slot);
                    let release = Arc::clone(&release);
                    scope.spawn(move || {
                        let _held = slot.hold();
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while release.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                            thread::sleep(Duration::from_millis(2));
                        }
                    });
                }
                wait_until(|| lock(&slot.state).held);
                let started = Instant::now();
                for body in [Vec::new(), a_body()] {
                    assert!(matches!(runner.run_body(&ctx, &body), Signal::Proceed));
                    assert_eq!(queued(&slot), 0, "a {priority:?} lifecycle body queued");
                }
                assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "a {priority:?} lifecycle body waited on the lane"
                );
                assert!(
                    reporter.snapshot().is_empty(),
                    "a {priority:?} lifecycle body announced a lane it never took: {:?}",
                    reporter.snapshot()
                );
                // Now a fire, which does park — released only once it is observably in
                // the line, so the wait it announces is a real one.
                let fire = scope.spawn(|| runner.run_once_facts(&ctx));
                wait_until(|| queued(&slot) == 1);
                // Several `STOP_POLL` slices parked: one announcement per wait, never one
                // per wake.
                thread::sleep(STOP_POLL * 3);
                release.store(1, Ordering::SeqCst);
                fire.join().unwrap();
            });
            // Every entry reached the inner runner, so each was un-gated or released
            // rather than skipped — the silence above is the announcement's, not a dead
            // path's.
            assert_eq!(
                *lock(&runs),
                vec!["empty".to_string(), "body".to_string(), "fire".to_string()],
                "{priority:?}"
            );
            assert_eq!(
                reporter.snapshot(),
                vec!["queued:svc:ops::媒体-heavy".to_string()],
                "a waiting {priority:?} fire names its lane exactly once, and nothing else does"
            );
        }
    }

    #[test]
    fn a_lane_carries_its_level_beside_a_shared_slot() {
        // Two lane-mates at different levels over ONE slot: the exclusion is the slot's
        // and the level is each service's own, which is exactly why the registry keys on
        // the name alone. `From` is the default-level shortcut the fixtures use.
        let slot = QueueSlot::new("ops::heavy");
        let hotfix = Lane::new(Arc::clone(&slot), QueuePriority::High);
        let reindex = Lane::new(Arc::clone(&slot), QueuePriority::Low);
        assert!(Arc::ptr_eq(hotfix.slot(), reindex.slot()));
        assert_eq!(hotfix.priority(), QueuePriority::High);
        assert_eq!(reindex.priority(), QueuePriority::Low);
        assert_eq!(hotfix.name(), "ops::heavy");
        assert_eq!(
            Lane::from(Arc::clone(&slot)).priority(),
            QueuePriority::Normal
        );
        // A clone shares the slot rather than minting a second lane.
        assert!(Arc::ptr_eq(hotfix.clone().slot(), &slot));
    }

    #[test]
    fn the_registry_shares_one_slot_per_name() {
        let registry = QueueRegistry::new();
        assert!(Arc::ptr_eq(
            &registry.slot("heavy"),
            &registry.slot("heavy")
        ));
        assert!(!Arc::ptr_eq(
            &registry.slot("heavy"),
            &registry.slot("light")
        ));
        assert_eq!(registry.slot("ops::heavy").name(), "ops::heavy");
    }
}
