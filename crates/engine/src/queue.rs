//! The named cross-service mutual-exclusion lane (`queue NAME`): the slot, the
//! process-wide registry sharing one slot per name, and the [`StepsRunner`] decorator
//! that runs a service's runs through it.
//!
//! A lane is `capacity` runs wide (1 by default). A run that comes due on a full lane
//! waits, announced as [`Reporter::queue_waiting`](crate::report::Reporter::queue_waiting),
//! and a freed slot goes to the highest [`QueuePriority`] waiting, ties by arrival.
//! Nothing is preempted, a free lane is taken at any level, and priority is strict with
//! no ageing. `init`/`cleanup` never take the lane: a service parked on `init` has not
//! armed, and a `Restart` would hang for a lane-mate's run.
//!
//! A claim-bearing (unit-driven) trigger acquires before it polls, because its beat does
//! irreversible remote work, and announces its wait as
//! [`Reporter::queue_waiting_to_poll`](crate::report::Reporter::queue_waiting_to_poll),
//! since it has claimed nothing yet. The [`QueuedRunner`] beneath it re-acquires on the
//! same thread, which is why [`QueueSlot`] is re-entrant per owning thread. The waiting line is
//! bounded by structure: each service has at most one run waiting, so a paused lane banks
//! one run per member. The lane is process-local.
//!
//! Every taker counts alike: a run on a member service, a claim-bearing poll and a
//! `with queue(…)` block each hold a place or wait for one. [`QueueRegistry::readings`] is
//! the one census of the declared lanes the daemon's clients read.
//!
//! A machine joined to an organization also holds a run limit: one slot, as wide as the limit
//! the server sends, above every service. A service on a declared lane runs under it, and a
//! service on no lane has it as its one slot. A run or a claim-bearing poll takes the limit
//! first and then its own lane, holding nothing while it waits on the limit; a `with queue(…)`
//! block takes a declared lane and never the limit. So a waiter on the limit holds no place
//! anyone waits for, and every wait-for edge a limit holder adds ends on a declared lane, where
//! the lanes' own rules apply: no new cycle. The other order, its own lane and then the limit,
//! deadlocks a limit of 1: a run holding `heavy` waits on the limit, whose holder waits on
//! `heavy` in a `with queue(heavy)` block. A run held by the limit is announced on its own
//! lane, [`RUN_LIMIT`] for a service on no lane, since a front-end draws the announced lane as
//! the service's. The registry keeps the limit out of its name map, so no operator verb that
//! names a lane can reach it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::ThreadId;

use afkd_lang::QueuePriority;

use crate::context::RunContext;
use crate::report::ReportHandle;
use crate::signal::Signal;
use crate::step::{Body, RunFacts, StepsRunner};
use crate::sync::{lock, StopToken, STOP_POLL};

/// The name of the machine's run limit: the lane a run on no lane is announced on.
pub const RUN_LIMIT: &str = "";

/// How the daemon's narration, log and status name the machine's run limit.
pub const RUN_LIMIT_WORDS: &str = "the machine's run limit";

/// What a run announced on `lane` waits for, as narration and status say it: `queue heavy`,
/// or the machine's run limit.
#[must_use]
pub fn waiting_for(lane: &str) -> String {
    if lane == RUN_LIMIT {
        RUN_LIMIT_WORDS.to_owned()
    } else {
        format!("queue {lane}")
    }
}

/// One lane: a counted mutual-exclusion slot, `capacity` holders wide, with a priority
/// waiting line granted by level and then arrival rather than OS wake order.
pub struct QueueSlot {
    /// The lane's resolved name, carried only for the wait's announcement.
    name: String,
    state: Mutex<SlotState>,
    woken: Condvar,
}

struct SlotState {
    /// How many guards are out; may briefly exceed `capacity` after a narrowing, which
    /// admits nobody until it drains.
    held: usize,
    /// How many guards may be out at once. Not a `Default`, since a default of 0 would
    /// silently wedge the lane shut; a declared 0 is a pause the operator asked for.
    capacity: usize,
    /// The threads the live guards belong to. A second acquire from a thread already here is
    /// a re-entry, granted a no-op guard with no ticket. This exists only for a unit-driven trigger
    /// that holds the lane above its poll and then runs through [`QueuedRunner`] inline on the
    /// same thread; a runner that handed a run to another thread would park that thread until
    /// the stop. A set, because past capacity 1 several threads hold the lane at once.
    holders: HashSet<ThreadId>,
    /// The next ticket to hand out; monotonic for the slot's lifetime.
    next_ticket: u64,
    /// The live waiters in arrival order, removed by ticket id when one wins or abandons on
    /// a flipped stop, since the winner need not be at the front. An abandoned waiter left in
    /// the line could wedge everyone behind it.
    waiting: VecDeque<Waiter>,
}

/// One caller parked on the lane: its arrival ticket and the level it waits at.
#[derive(Clone, Copy, Debug)]
struct Waiter {
    /// The monotonic arrival ticket: the tie-break between equal levels and the removal id.
    ticket: u64,
    /// The level the caller's service wrote on its lane reference.
    priority: QueuePriority,
}

impl QueueSlot {
    /// A free lane named `name`, one run wide, as a bare `queue NAME` buys.
    pub fn new(name: impl Into<String>) -> Arc<Self> {
        Self::with_capacity(name, 1)
    }

    /// A free lane named `name`, `capacity` runs wide; `0` is written verbatim, a paused lane.
    pub fn with_capacity(name: impl Into<String>, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            state: Mutex::new(SlotState {
                held: 0,
                capacity,
                holders: HashSet::new(),
                next_ticket: 0,
                waiting: VecDeque::new(),
            }),
            woken: Condvar::new(),
        })
    }

    /// The lane's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Takes the lane at `priority`, abandoning the wait if `stop` flips first: `Some(guard)`
    /// once this caller is the best waiter on a free lane, `None` when the stop won.
    ///
    /// The wait parks in [`STOP_POLL`] slices, so a drain is never held up by a queue. The
    /// stop cuts the wait, not the acquire: a free lane is taken even under a flipped token,
    /// so an uncontended queued run behaves exactly like an unqueued one.
    pub fn acquire(&self, priority: QueuePriority, stop: &StopToken) -> Option<QueueGuard<'_>> {
        self.acquire_notifying(priority, stop, || {})
    }

    /// [`acquire`](Self::acquire), calling `on_wait` once if this caller actually has to
    /// wait, so a wait is never silent.
    ///
    /// The decision is taken under the slot lock, so a caller that waits always notifies;
    /// `on_wait` runs with the lock dropped, so a lane freed in that gap may narrate a wait
    /// of microseconds. A free lane and a re-entrant acquire notify nothing.
    pub fn acquire_notifying(
        &self,
        priority: QueuePriority,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<QueueGuard<'_>> {
        let mut state = lock(&self.state);
        let me = std::thread::current().id();
        if state.holders.contains(&me) {
            return Some(QueueGuard::reentrant());
        }
        let ticket = take_ticket(&mut state, priority);
        let mut notify = Some(on_wait);
        loop {
            if is_next(&state, ticket) {
                grant(&mut state, ticket, me);
                // Past capacity 1 a grant can leave a slot free with waiters parked as not
                // best and nothing to wake them; wake the line so the cascade runs at once.
                let cascade = state.held < state.capacity && !state.waiting.is_empty();
                drop(state);
                if cascade {
                    self.woken.notify_all();
                }
                return Some(QueueGuard::held(self, me));
            }
            if stop.is_stopped() {
                // Nothing else will ever remove this waiter, and someone else is now best.
                state.waiting.retain(|w| w.ticket != ticket);
                self.woken.notify_all();
                return None;
            }
            if let Some(notify) = notify.take() {
                // Announce off the mutex, then let the loop head decide afresh.
                drop(state);
                notify();
                state = lock(&self.state);
                continue;
            }
            let (next, _timeout) = self
                .woken
                .wait_timeout(state, STOP_POLL)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    /// Takes a free lane, for a test that needs it held while it asserts. `pub` because the
    /// drive and app lane tests live outside this crate.
    ///
    /// # Panics
    ///
    /// If the lane admits nothing: every slot held by other threads, or paused at
    /// `capacity 0`.
    pub fn hold(&self) -> QueueGuard<'_> {
        let stop = StopToken::new();
        stop.stop();
        match self.acquire(QueuePriority::Normal, &stop) {
            Some(guard) => guard,
            None => panic!(
                "`{}` admits nothing (full, or paused at 0); `hold` takes a free slot",
                self.name
            ),
        }
    }

    /// How many callers are in the waiting line, so a test can assert a service is blocked
    /// as a fact rather than a sleep. Production reads the count through
    /// [`reading`](Self::reading).
    pub fn waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    /// How many runs may hold this lane at once.
    pub fn capacity(&self) -> usize {
        lock(&self.state).capacity
    }

    /// How many guards are out; may exceed [`capacity`](Self::capacity) while a narrowing
    /// drains.
    pub fn held(&self) -> usize {
        lock(&self.state).held
    }

    /// The lane's capacity, held places and waiting takers, read under one lock so the three
    /// agree with each other.
    pub fn reading(&self) -> LaneReading {
        let state = lock(&self.state);
        LaneReading {
            name: self.name.clone(),
            capacity: state.capacity,
            held: state.held,
            waiting: state.waiting.len(),
        }
    }

    /// Sets how many runs may hold this lane at once and wakes the line, so a widen frees its
    /// waiters at once.
    ///
    /// Narrowing never touches a live guard: the in-flight runs end on their own and nothing
    /// new is admitted meanwhile. `0` is a pause; a later widen releases the whole line.
    pub fn set_capacity(&self, capacity: usize) {
        lock(&self.state).capacity = capacity;
        self.woken.notify_all();
    }

    /// Releases one slot and wakes the line; called from [`QueueGuard::drop`] only.
    ///
    /// `notify_all`, because the wake condition is per-ticket and a `notify_one` may wake a
    /// waiter that is not best. The granted thread is released rather than the dropping one,
    /// since a guard may cross threads and would otherwise leave a phantom holder.
    fn release(&self, thread: ThreadId) {
        {
            let mut state = lock(&self.state);
            state.held -= 1;
            state.holders.remove(&thread);
        }
        self.woken.notify_all();
    }
}

impl std::fmt::Debug for QueueSlot {
    /// Reports the lane's name and how full it is.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("QueueSlot")
            .field("name", &self.name)
            .field("held", &state.held)
            .field("capacity", &state.capacity)
            .finish_non_exhaustive()
    }
}

/// One lane at a moment: its capacity and how many places are held and how many takers wait,
/// as [`QueueSlot::reading`] takes them together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneReading {
    /// The lane's resolved canonical name.
    pub name: String,
    /// How many takers the lane admits at once; `0` is a pause.
    pub capacity: usize,
    /// How many places are held; may exceed `capacity` while a narrowing drains.
    pub held: usize,
    /// How many takers are parked at the door.
    pub waiting: usize,
}

/// Takes the next ticket and joins the back of the line at `priority`.
fn take_ticket(state: &mut SlotState, priority: QueuePriority) -> u64 {
    let ticket = state.next_ticket;
    state.next_ticket += 1;
    state.waiting.push_back(Waiter { ticket, priority });
    ticket
}

/// The ticket the lane would go to next: the highest priority, then the earliest ticket.
/// `max_by_key` keeps the last maximum, so the ticket half is reversed.
fn best_ticket(state: &SlotState) -> Option<u64> {
    state
        .waiting
        .iter()
        .max_by_key(|w| (w.priority, std::cmp::Reverse(w.ticket)))
        .map(|w| w.ticket)
}

/// Whether `ticket` may take a slot now. While `held` exceeds a lowered `capacity` this
/// admits nobody.
fn is_next(state: &SlotState, ticket: u64) -> bool {
    state.held < state.capacity && best_ticket(state) == Some(ticket)
}

/// Hands a slot to `thread`, removing the winning ticket by id.
fn grant(state: &mut SlotState, ticket: u64, thread: ThreadId) {
    state.held += 1;
    state.holders.insert(thread);
    state.waiting.retain(|w| w.ticket != ticket);
}

/// One held slot, released on drop.
#[derive(Debug)]
pub struct QueueGuard<'a> {
    /// The lane and the thread it was granted to, or `None` for a re-entrant guard, which
    /// owns nothing. The thread rides here so a guard that crosses threads still releases its
    /// own entry and stays `Send`.
    slot: Option<(&'a QueueSlot, ThreadId)>,
}

impl<'a> QueueGuard<'a> {
    /// The guard for `thread`, which just won a slot on `slot`.
    fn held(slot: &'a QueueSlot, thread: ThreadId) -> Self {
        Self {
            slot: Some((slot, thread)),
        }
    }

    /// The no-op guard for a thread that already holds the lane.
    fn reentrant() -> Self {
        Self { slot: None }
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if let Some((slot, thread)) = self.slot {
            slot.release(thread);
        }
    }
}

/// One service's place on a lane: the shared slot plus the level it waits at, so no seam
/// can carry the slot without the level, and the machine's run limit above it. Cloning shares
/// the slots.
#[derive(Clone, Debug)]
pub struct Lane {
    slot: Arc<QueueSlot>,
    priority: QueuePriority,
    /// The machine's run limit, taken before `slot`. `None` on a machine with no limit, and for
    /// a service on no lane, whose `slot` is the limit.
    limit: Option<Arc<QueueSlot>>,
}

impl Lane {
    /// A place on `slot` at `priority`, under no limit.
    pub fn new(slot: Arc<QueueSlot>, priority: QueuePriority) -> Self {
        Self {
            slot,
            priority,
            limit: None,
        }
    }

    /// This place under the machine's run limit `limit`, or under none.
    #[must_use]
    pub fn under(mut self, limit: Option<Arc<QueueSlot>>) -> Self {
        self.limit = limit;
        self
    }

    /// The shared slot, the identity two lane-mates have in common.
    #[must_use]
    pub fn slot(&self) -> &Arc<QueueSlot> {
        &self.slot
    }

    /// The level this service waits at.
    #[must_use]
    pub fn priority(&self) -> QueuePriority {
        self.priority
    }

    /// The lane's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.slot.name()
    }

    /// Takes the limit and then the lane at this service's own level.
    #[must_use]
    pub fn acquire(&self, stop: &StopToken) -> Option<LaneGuard<'_>> {
        self.acquire_notifying(stop, || {})
    }

    /// Takes the limit and then the lane at this service's own level, announcing a real wait
    /// once, at whichever door it waits.
    ///
    /// A stop that cuts the wait on the lane gives the limit back: nothing is held past a
    /// `None`.
    pub fn acquire_notifying(
        &self,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<LaneGuard<'_>> {
        let mut on_wait = Some(on_wait);
        let mut announce = || {
            if let Some(on_wait) = on_wait.take() {
                on_wait();
            }
        };
        let limit = match &self.limit {
            Some(limit) => Some(limit.acquire_notifying(self.priority, stop, &mut announce)?),
            None => None,
        };
        let own = self
            .slot
            .acquire_notifying(self.priority, stop, &mut announce)?;
        Some(LaneGuard {
            _own: own,
            _limit: limit,
        })
    }
}

impl From<Arc<QueueSlot>> for Lane {
    /// A place on `slot` at the default level.
    fn from(slot: Arc<QueueSlot>) -> Self {
        Self::new(slot, QueuePriority::default())
    }
}

/// A run's places on its lane and on the machine's run limit, released on drop.
#[derive(Debug)]
pub struct LaneGuard<'a> {
    /// The place on the run's own lane. Declared first, so it drops first and the limit frees
    /// last.
    _own: QueueGuard<'a>,
    /// The place on the limit, `None` under no limit.
    _limit: Option<QueueGuard<'a>>,
}

/// The process-wide name → lane registry. Minted once at the composition root and
/// threaded into every cold reload, so a reload re-derives the same slot rather than
/// letting two generations run at once. Keyed on the resolved canonical name.
#[derive(Debug, Default)]
pub struct QueueRegistry {
    slots: Mutex<HashMap<String, Arc<QueueSlot>>>,
    /// The lanes the last [`apply_capacity`](Self::apply_capacity) declared, which
    /// `afkd.reset_capacity` restores from.
    declared: Mutex<Vec<afkd_lang::Queue>>,
    /// The machine's run limit, `None` on a machine with no limit. Kept out of `slots`, so
    /// [`existing`](Self::existing), [`readings`](Self::readings) and
    /// [`apply_capacity`](Self::apply_capacity), and every operator verb that names a lane
    /// through them, cannot reach it.
    limit: Mutex<Option<Arc<QueueSlot>>>,
}

impl QueueRegistry {
    /// A registry with no lanes yet, shared as an `Arc`.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The lane named `name`, minted at capacity 1 on first use. That cannot leak a run past
    /// a lane declared paused, because the apply lands before any service thread exists.
    pub fn slot(&self, name: &str) -> Arc<QueueSlot> {
        Arc::clone(
            lock(&self.slots)
                .entry(name.to_owned())
                .or_insert_with(|| QueueSlot::new(name)),
        )
    }

    /// The lane named `name`, or `None`: the non-minting twin of [`slot`](Self::slot), so an
    /// operator verb can refuse an unknown lane rather than conjure one.
    pub fn existing(&self, name: &str) -> Option<Arc<QueueSlot>> {
        lock(&self.slots).get(name).map(Arc::clone)
    }

    /// Writes each declared lane's `capacity` onto its slot, minting it when needed. Called
    /// only at boot and on an accepted reload, never inside a build that may be refused; a
    /// reload that drops a `capacity 2` puts that lane back to 1.
    pub fn apply_capacity(&self, queues: &[afkd_lang::Queue]) {
        *lock(&self.declared) = queues.to_vec();
        // The slots are collected under the registry lock and retuned with it dropped:
        // Retuned with the registry lock dropped: `set_capacity` notifies waiters.
        let slots: Vec<(Arc<QueueSlot>, usize)> = {
            let mut map = lock(&self.slots);
            queues
                .iter()
                .map(|q| {
                    let slot = map
                        .entry(q.name.clone())
                        .or_insert_with(|| QueueSlot::with_capacity(&q.name, q.capacity));
                    (Arc::clone(slot), q.capacity)
                })
                .collect()
        };
        for (slot, capacity) in slots {
            slot.set_capacity(capacity);
        }
    }

    /// The lanes the last apply declared; a clone, so no caller holds the lock.
    pub fn declared(&self) -> Vec<afkd_lang::Queue> {
        lock(&self.declared).clone()
    }

    /// Each declared lane's reading, sorted by name. A lane [`slot`](Self::slot) minted that no
    /// config declares, or one a reload dropped, is left out.
    pub fn readings(&self) -> Vec<LaneReading> {
        // Read the names first and each slot after, so no two of these locks are held at once.
        let mut readings: Vec<LaneReading> = self
            .declared()
            .iter()
            .filter_map(|queue| self.existing(&queue.name))
            .map(|slot| slot.reading())
            .collect();
        readings.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        readings
    }

    /// Sets the machine's run limit to `limit` runs at once, minting it on first use; a raise
    /// admits its waiters at once, and a cut ends no run. `None` clears it: the registry
    /// forgets it, so no service built after is under it, and it is widened past any count,
    /// so a service built before is bounded by nothing.
    pub fn set_limit(&self, limit: Option<usize>) {
        let mut held = lock(&self.limit);
        let (slot, capacity) = if let Some(capacity) = limit {
            let slot = held.get_or_insert_with(|| QueueSlot::with_capacity(RUN_LIMIT, capacity));
            (Arc::clone(slot), capacity)
        } else {
            let Some(slot) = held.take() else {
                return;
            };
            (slot, usize::MAX)
        };
        // Retuned with this lock dropped: `set_capacity` notifies waiters.
        drop(held);
        slot.set_capacity(capacity);
    }

    /// The machine's run limit, `None` on a machine with no limit.
    pub fn limit(&self) -> Option<Arc<QueueSlot>> {
        lock(&self.limit).as_ref().map(Arc::clone)
    }

    /// The place a service declaring `queue` runs on: its declared lane under the machine's run
    /// limit, the limit alone for a service on no lane, or `None` for a service on no lane on a
    /// machine with no limit. Keyed on the canonical name alone, so spellings and levels share
    /// one slot.
    pub fn service_lane(&self, queue: Option<&afkd_lang::QueueRef>) -> Option<Lane> {
        let limit = self.limit();
        match queue {
            Some(queue) => Some(Lane::new(self.slot(&queue.name), queue.priority).under(limit)),
            None => limit.map(Lane::from),
        }
    }
}

/// A [`StepsRunner`] decorator that runs the service's runs through one [`Lane`];
/// `init`/`cleanup` pass straight through.
///
/// Wired outside the `ReportingRunner` so the wait can be announced before the run: the
/// run span then excludes the wait, and a run whose wait the stop cuts short returns
/// [`RunFacts::none`] without reaching the reporter. A unit-driven trigger already holds the
/// lane, so its acquire here is a re-entrant no-op; its beat announced both edges.
pub struct QueuedRunner {
    inner: Arc<dyn StepsRunner + Send + Sync>,
    lane: Lane,
    /// The service's report handle, carried because the context reaching here is not yet
    /// stamped.
    report: ReportHandle,
}

impl std::fmt::Debug for QueuedRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedRunner")
            .field("lane", &self.lane)
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}

impl QueuedRunner {
    /// Gates `inner`'s every run on `lane`, announcing a real wait on `report`.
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

    /// Takes the lane for a run at the service's level, announcing the wait once if it
    /// actually parks; the reporter's `run_started` beneath is the matching close.
    fn acquire(&self, base: &RunContext) -> Option<LaneGuard<'_>> {
        self.lane
            .acquire_notifying(&base.stop, || self.report.queue_waiting(self.lane.name()))
    }
}

impl StepsRunner for QueuedRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        // Not funnelled into `run_once_facts`: the two are distinct inner entry points,
        // and a keyless trigger's bare-signal run enters here first.
        match self.acquire(base) {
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

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // The lane serializes jobs, not the brackets around them: gating `init` parks a
        // service un-armed behind a lane-mate's run, and gating `cleanup` makes a
        // `Restart` hang for it.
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
    /// assert what ran. A **run** also increments a shared live-holder counter that
    /// **panics on a second holder**, so two overlapping runs fail loudly however brief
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
            lock(&self.runs).push(tag.to_owned());
            let exclusive = tag == "run";
            if exclusive {
                let seen = self.live.fetch_add(1, Ordering::SeqCst) + 1;
                assert_eq!(seen, 1, "two runs were inside the lane at once");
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
            self.enter("run")
        }

        fn run_body(&self, _base: &RunContext, body: &Body) -> Signal {
            self.enter(if body.is_empty() { "empty" } else { "body" })
        }
    }

    /// A bare run context — the shape every run/lifecycle call is handed.
    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// A non-empty lifecycle body — the shape a queued service's `init`/`cleanup` hands
    /// the decorator.
    fn a_body() -> Body {
        RecordingRunner::body("cleanup")
    }

    /// How many tickets are currently in the line.
    fn queued(slot: &QueueSlot) -> usize {
        slot.waiting()
    }

    /// The sibling [`Recorder`] a **wide** lane needs. It records each entry's kind and
    /// tracks the **maximum** number of runs inside the lane at once, where `Recorder`
    /// panics on the second — which is exactly the contract capacity > 1 buys.
    ///
    /// Each run also parks until the test [`release`](Self::release)s it, so the lane
    /// can be held full while the assertions run. The park gives up past a deadline
    /// rather than panicking: a panic inside a spawned closure unwinds into
    /// `thread::scope`'s join and **hangs** the suite instead of reddening it, so every
    /// assertion lives on the main thread and every spawned body terminates
    /// unconditionally. A lifecycle body is not counted, as in `Recorder`: it never takes
    /// the lane, so it may legitimately run beside anything.
    struct GatedRecorder {
        live: Arc<AtomicUsize>,
        max: Arc<AtomicUsize>,
        runs: Arc<Mutex<Vec<String>>>,
        released: Arc<AtomicUsize>,
    }

    impl GatedRecorder {
        fn new() -> Self {
            Self {
                live: Arc::new(AtomicUsize::new(0)),
                max: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(Mutex::new(Vec::new())),
                released: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// Lets every parked run — and every later one — run to its end.
        fn release(&self) {
            self.released.store(1, Ordering::SeqCst);
        }

        fn enter(&self, tag: &str) -> Signal {
            lock(&self.runs).push(tag.to_owned());
            if tag != "run" {
                return Signal::Proceed;
            }
            let seen = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(seen, Ordering::SeqCst);
            park_until(|| self.released.load(Ordering::SeqCst) > 0);
            self.live.fetch_sub(1, Ordering::SeqCst);
            Signal::Proceed
        }
    }

    impl StepsRunner for GatedRecorder {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.enter("run")
        }

        fn run_once_facts(&self, base: &RunContext) -> RunFacts {
            RunFacts::of(self.run_once(base))
        }

        fn run_body(&self, _base: &RunContext, body: &Body) -> Signal {
            self.enter(if body.is_empty() { "empty" } else { "body" })
        }
    }

    /// A declared lane, as `validate` hands it to the registry.
    fn declared(name: &str, capacity: usize) -> afkd_lang::Queue {
        afkd_lang::Queue {
            name: name.to_owned(),
            namespace: String::new(),
            capacity,
            line: 1,
            file: std::path::PathBuf::new(),
            order: 0,
        }
    }

    /// Spins (in small sips) until `cond` holds, panicking past a generous deadline so a
    /// wedged test fails rather than hangs.
    fn wait_until(cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "condition never became true");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Parks (in small sips) until `cond` holds, **giving up** past a bounded grace — the
    /// shape every spawned body in this module uses to hold a slot while the main thread
    /// asserts.
    ///
    /// Never a panic: raised on a spawned thread it would unwind into `thread::scope`'s
    /// join and hang the suite rather than red it. Giving up instead lets the scope join
    /// and the main thread's assertion fail out loud with what it actually saw.
    fn park_until(cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Spins until `cond` holds, and **flip `stop`** rather than panicking if it never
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
    fn a_paused_lane_grants_nothing_and_announces_the_wait_once() {
        // At the slot: a lane at `capacity 0` grants to nobody even when it is
        // otherwise **free** — `held == 0`, no holder anywhere — because `is_next`'s
        // `held < capacity` is the whole of the counting. That is what separates a pause
        // from a full lane, and it is why a pause needs no mechanism of its own.
        let slot = QueueSlot::with_capacity("ops.媒体-heavy", 0);
        let stop = StopToken::new();
        let notices = Arc::new(AtomicUsize::new(0));
        let notice = {
            let notices = Arc::clone(&notices);
            move || {
                notices.fetch_add(1, Ordering::SeqCst);
            }
        };
        thread::scope(|scope| {
            let waiter = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                scope.spawn(move || {
                    slot.acquire_notifying(QueuePriority::Normal, &stop, notice)
                        .is_some()
                })
            };
            // The waiter is observably IN the line before anything is asserted about it
            // not getting in — otherwise a broken acquire that never parked would read
            // exactly like a working pause.
            wait_until(|| queued(&slot) == 1);
            // Several `STOP_POLL` slices parked on a lane nobody holds: still nothing
            // granted, and the notice is once per wait rather than once per wake.
            thread::sleep(STOP_POLL * 3);
            assert_eq!(queued(&slot), 1, "the paused lane released its waiter");
            assert_eq!(slot.held(), 0, "the paused lane granted a slot");
            assert_eq!(notices.load(Ordering::SeqCst), 1, "one notice per wait");
            // Widening releases it, which is also how the scope joins.
            slot.set_capacity(1);
            assert!(waiter.join().unwrap(), "the widened lane never granted");
        });
        assert_eq!(
            notices.load(Ordering::SeqCst),
            1,
            "the release re-announced"
        );
    }

    #[test]
    fn a_queued_run_whose_stop_flips_never_runs_the_body() {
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
            let run = scope.spawn(|| runner.run_once_facts(&ctx));
            wait_until(|| queued(&slot) == 1);
            stop.stop();
            let facts = run.join().unwrap();
            // Nothing ran and nothing failed (D3), so the run proceeds.
            assert!(matches!(facts.outcome, Signal::Proceed));
        });
        drop(held);
        assert_eq!(inner.runs(), 0, "the queued body ran after the stop");
    }

    #[test]
    fn a_bare_signal_run_is_gated_and_stop_aware_too() {
        // With the decorator outermost, `run_once` is a live production path: a keyless
        // trigger's bare-signal run enters here, and the reporter *beneath* is what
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
            let run = scope.spawn(|| runner.run_once(&ctx));
            wait_until(|| queued(&slot) == 1);
            stop.stop();
            assert!(matches!(run.join().unwrap(), Signal::Proceed));
        });
        drop(held);
        assert_eq!(inner.runs(), 0, "the queued body ran after the stop");
        // With a free lane and a fresh token it does run the inner run.
        assert!(matches!(runner.run_once(&base()), Signal::Proceed));
        assert_eq!(inner.runs(), 1);
    }

    #[test]
    fn a_lane_at_any_level_gates_only_runs_and_announces_one_wait() {
        // At the two off-centre levels: the level decides who the lane goes to next,
        // and nothing else. Both lifecycle shapes (empty and non-empty) still run the
        // moment the service thread reaches them — on a held lane, taking no ticket and
        // announcing nothing — so a `high` service cannot arm sooner and a `low` one
        // cannot be delayed in arming or in a `[r]` restart. The run that follows is the
        // only thing that parks, and it names its lane exactly once.
        for priority in [QueuePriority::Low, QueuePriority::High] {
            let slot = QueueSlot::new("ops.媒体-heavy");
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
            // hold taken here would make the run's own acquire a silent re-entry, and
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
                wait_until(|| slot.held() == 1);
                let started = Instant::now();
                for body in [Body::default(), a_body()] {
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
                // Now a run, which does park — released only once it is observably in
                // the line, so the wait it announces is a real one.
                let run = scope.spawn(|| runner.run_once_facts(&ctx));
                wait_until(|| queued(&slot) == 1);
                // Several `STOP_POLL` slices parked: one announcement per wait, never one
                // per wake.
                thread::sleep(STOP_POLL * 3);
                release.store(1, Ordering::SeqCst);
                run.join().unwrap();
            });
            // Every entry reached the inner runner, so each was un-gated or released
            // rather than skipped — the silence above is the announcement's, not a dead
            // path's.
            assert_eq!(
                *lock(&runs),
                vec!["empty".to_owned(), "body".to_owned(), "run".to_owned()],
                "{priority:?}"
            );
            assert_eq!(
                reporter.snapshot(),
                vec!["queued:svc:ops.媒体-heavy".to_owned()],
                "a waiting {priority:?} run names its lane exactly once, and nothing else does"
            );
        }
    }

    // --- a wide lane (`queue NAME { capacity N }`) ---------------------------

    #[test]
    fn a_wide_lane_runs_its_capacity_of_runs_at_once_and_queues_the_rest() {
        // The feature: at capacity 3, three runs hold the lane together and the
        // fourth waits — reading `Queued` on the dashboard, which is the
        // `queue_waiting` announcement and nothing else. The lane name is packaged
        // and non-ASCII, since that is what the resolver stamps on a cross-package
        // reference and what the announcement has to carry.
        let slot = QueueSlot::with_capacity("ops.媒体-heavy", 3);
        let inner = Arc::new(GatedRecorder::new());
        let runs = Arc::clone(&inner.runs);
        let max = Arc::clone(&inner.max);
        let reporter = RecordingReporter::shared();
        let runner = QueuedRunner::new(
            Arc::clone(&inner) as Arc<_>,
            Lane::from(Arc::clone(&slot)),
            ReportHandle::new(Arc::clone(&reporter) as Arc<dyn Reporter>, "svc"),
        );
        let ctx = base();
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| runner.run_once_facts(&ctx));
            }
            // Three inside and the fourth demonstrably parked, so the overlap asserted
            // below is a fact rather than a scheduling hope.
            wait_until(|| slot.held() == 3 && queued(&slot) == 1);
            inner.release();
        });
        assert_eq!(
            max.load(Ordering::SeqCst),
            3,
            "the lane never ran its full capacity at once"
        );
        assert_eq!(lock(&runs).len(), 4, "a run was dropped rather than queued");
        assert_eq!(slot.held(), 0, "a slot was left held");
        assert_eq!(
            reporter.snapshot(),
            vec!["queued:svc:ops.媒体-heavy".to_owned()],
            "exactly the one run that waited names its lane, exactly once"
        );
    }

    #[test]
    fn a_wide_lane_is_still_granted_by_priority_then_arrival_order() {
        // AC C: with a capacity-2 lane held by two runs, a `high` that arrived LAST
        // takes the next free slot, and the two `low`s then go in arrival order. Each
        // waiter is demonstrably behind the previous one, each holder is released one at
        // a time, and every granted waiter keeps its guard until the end — so each
        // assertion below observes a single grant rather than a cascade.
        let slot = QueueSlot::with_capacity("heavy", 2);
        let order = Arc::new(Mutex::new(Vec::new()));
        // 0 → both holders in; 1 → the first holder leaves; 2 → the second; 3 → the
        // granted waiters let go.
        let stage = Arc::new(AtomicUsize::new(0));
        let stop = StopToken::new();
        thread::scope(|scope| {
            for id in 0..2 {
                let slot = Arc::clone(&slot);
                let stage = Arc::clone(&stage);
                scope.spawn(move || {
                    let _held = slot.hold();
                    park_until(|| stage.load(Ordering::SeqCst) > id);
                });
            }
            wait_until(|| slot.held() == 2);
            for (index, (tag, priority)) in [
                ("low-first", QueuePriority::Low),
                ("low-second", QueuePriority::Low),
                ("high", QueuePriority::High),
            ]
            .into_iter()
            .enumerate()
            {
                let waiter = Arc::clone(&slot);
                let order = Arc::clone(&order);
                let stage = Arc::clone(&stage);
                let stop = stop.clone();
                scope.spawn(move || {
                    if let Some(_guard) = waiter.acquire(priority, &stop) {
                        lock(&order).push(tag);
                        park_until(|| stage.load(Ordering::SeqCst) >= 3);
                    }
                });
                wait_until(|| queued(&slot) == index + 1);
            }
            // One slot frees: the `high` takes it, however late it arrived.
            stage.store(1, Ordering::SeqCst);
            settle_or_cut(&stop, || lock(&order).len() == 1);
            assert_eq!(*lock(&order), vec!["high"]);
            assert_eq!(queued(&slot), 2, "the two `low`s should still be waiting");
            // The second frees: the earlier `low` wins the tie.
            stage.store(2, Ordering::SeqCst);
            settle_or_cut(&stop, || lock(&order).len() == 2);
            assert_eq!(*lock(&order), vec!["high", "low-first"]);
            // And the last one follows once a granted waiter lets go.
            stage.store(3, Ordering::SeqCst);
            settle_or_cut(&stop, || lock(&order).len() == 3);
        });
        assert_eq!(*lock(&order), vec!["high", "low-first", "low-second"]);

        // The same order out of a **paused** lane. Four waiters at mixed levels park
        // on a lane of 0 — nothing is held, the pause alone is what holds them — and the
        // widen that releases them grants by the same `best_ticket` scan: both `high`s
        // first, in arrival order, then both `low`s in theirs. Widening one step at a time
        // so each assertion observes a single grant rather than a cascade.
        let slot = QueueSlot::with_capacity("ops.媒体-heavy", 0);
        let order = Arc::new(Mutex::new(Vec::new()));
        let stage = Arc::new(AtomicUsize::new(0));
        let stop = StopToken::new();
        thread::scope(|scope| {
            for (index, (tag, priority)) in [
                ("low-first", QueuePriority::Low),
                ("high-first", QueuePriority::High),
                ("low-second", QueuePriority::Low),
                ("high-second", QueuePriority::High),
            ]
            .into_iter()
            .enumerate()
            {
                let waiter = Arc::clone(&slot);
                let order = Arc::clone(&order);
                let stage = Arc::clone(&stage);
                let stop = stop.clone();
                scope.spawn(move || {
                    if let Some(_guard) = waiter.acquire(priority, &stop) {
                        // A granted waiter holds its slot until its own turn to leave, so
                        // the grants below are observed one at a time.
                        let mine = {
                            let mut order = lock(&order);
                            order.push(tag);
                            order.len() - 1
                        };
                        park_until(|| stage.load(Ordering::SeqCst) > mine);
                    }
                });
                wait_until(|| queued(&slot) == index + 1);
            }
            assert!(lock(&order).is_empty(), "the paused lane granted");

            // One slot opens: the earlier `high` takes it, however late it arrived.
            slot.set_capacity(1);
            settle_or_cut(&stop, || lock(&order).len() == 1);
            assert_eq!(*lock(&order), vec!["high-first"]);
            // A second: the later `high` still outranks both waiting `low`s.
            slot.set_capacity(2);
            settle_or_cut(&stop, || lock(&order).len() == 2);
            assert_eq!(*lock(&order), vec!["high-first", "high-second"]);
            // Now the released lane behaves as any lane of two: each departure admits the
            // best waiter left, which is the earlier `low` and then the later one.
            stage.store(1, Ordering::SeqCst);
            settle_or_cut(&stop, || lock(&order).len() == 3);
            stage.store(2, Ordering::SeqCst);
            settle_or_cut(&stop, || lock(&order).len() == 4);
            stage.store(4, Ordering::SeqCst);
        });
        assert_eq!(
            *lock(&order),
            vec!["high-first", "high-second", "low-first", "low-second"],
            "unpausing grants in priority-then-ticket order, as any widen does"
        );
    }

    #[test]
    fn resizing_a_live_lane_never_cuts_a_running_run() {
        // A lane narrowed from 3 to 1, or paused (`set_capacity(0)`, the
        // narrowing taken to its limit), under three in-flight runs runs all three to
        // their own end and admits nothing new until it has drained past the new
        // capacity. The rule lives in the slot (`is_next`'s `held < capacity`), so `held`
        // simply exceeds `capacity` for as long as the guards are out. A pause shows what
        // a narrow cannot: drained **all the way to `held == 0`**, the waiter is STILL
        // parked, because there is no capacity left for it to fit in; widening is the only
        // thing that releases it.
        for capacity in [1, 0] {
            let slot = QueueSlot::with_capacity("ops.媒体-heavy", 3);
            let finished = Arc::new(Mutex::new(Vec::new()));
            let granted = Arc::new(AtomicUsize::new(0));
            let stage = Arc::new(AtomicUsize::new(0));
            thread::scope(|scope| {
                for id in 0..3 {
                    let slot = Arc::clone(&slot);
                    let finished = Arc::clone(&finished);
                    let stage = Arc::clone(&stage);
                    scope.spawn(move || {
                        let _held = slot
                            .acquire(QueuePriority::Normal, &StopToken::new())
                            .expect("a free slot on a lane of three");
                        park_until(|| stage.load(Ordering::SeqCst) > id);
                        lock(&finished).push(id);
                    });
                }
                wait_until(|| slot.held() == 3);
                // The waiter arrives BEFORE the resize, so it is a run that was already in
                // the line when the operator narrowed or held the lane.
                {
                    let slot = Arc::clone(&slot);
                    let granted = Arc::clone(&granted);
                    scope.spawn(move || {
                        let _held = slot
                            .acquire(QueuePriority::Normal, &StopToken::new())
                            .expect("an un-flipped stop");
                        granted.store(1, Ordering::SeqCst);
                    });
                }
                wait_until(|| queued(&slot) == 1);

                slot.set_capacity(capacity);
                assert_eq!(slot.held(), 3, "capacity {capacity} cut an in-flight run");
                assert_eq!(slot.capacity(), capacity);

                // One run ends. The lane is still over its new capacity, so the waiter
                // stays parked, given several poll slices to prove it, not one re-check.
                stage.store(1, Ordering::SeqCst);
                wait_until(|| slot.held() == 2);
                thread::sleep(STOP_POLL * 2);
                assert_eq!(
                    granted.load(Ordering::SeqCst),
                    0,
                    "capacity {capacity} admitted"
                );
                assert_eq!(queued(&slot), 1, "the waiter left the line");

                stage.store(3, Ordering::SeqCst);
                if capacity == 0 {
                    wait_until(|| slot.held() == 0);
                    thread::sleep(STOP_POLL * 2);
                    assert_eq!(
                        granted.load(Ordering::SeqCst),
                        0,
                        "a drained but still-paused lane admitted"
                    );
                    assert_eq!(queued(&slot), 1, "the paused lane released its waiter");
                    slot.set_capacity(1);
                }
                wait_until(|| granted.load(Ordering::SeqCst) == 1);
            });
            // Sorted: the last two are freed together, so which records first is the OS's
            // business. That all three recorded is the claim.
            let mut ended = lock(&finished).clone();
            ended.sort_unstable();
            assert_eq!(ended, vec![0, 1, 2], "capacity {capacity}");
        }
    }

    #[test]
    fn widening_a_lane_wakes_its_waiter_without_a_poll_slice() {
        // The widen's own `notify_all` is what makes the waiting run start now.
        // Without it every sample pays a full `STOP_POLL` (50 ms) before the waiter
        // re-checks, so the gate is on the **minimum** of several samples — a mean would
        // be satisfied by a lucky wake, and a single sample by nothing at all.
        //
        // Run from **both** starting capacities: `1` with the lane held (the narrow case)
        // and `0` with nothing held at all (a paused lane). The second is the one an
        // operator unpausing by reload takes, and it must be just as immediate — nothing
        // about the wake path is capacity-aware.
        for start in [1, 0] {
            let mut best = Duration::from_secs(60);
            for _ in 0..5 {
                let slot = QueueSlot::with_capacity("heavy", start);
                let granted: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
                // A paused lane needs no holder to make the waiter wait — that is the
                // point of it — so only the lane of one takes one.
                let held = (start == 1).then(|| slot.hold());
                thread::scope(|scope| {
                    {
                        let slot = Arc::clone(&slot);
                        let granted = Arc::clone(&granted);
                        scope.spawn(move || {
                            let _guard = slot
                                .acquire(QueuePriority::Normal, &StopToken::new())
                                .expect("an un-flipped stop");
                            *lock(&granted) = Some(Instant::now());
                        });
                    }
                    wait_until(|| queued(&slot) == 1);
                    // A ticket in the line is not yet a thread inside `wait_timeout`: the
                    // announcement hop re-reads the state once first. Let it settle, so an
                    // un-woken waiter would owe the whole slice from here.
                    thread::sleep(Duration::from_millis(5));
                    let widened = Instant::now();
                    slot.set_capacity(2);
                    wait_until(|| lock(&granted).is_some());
                    let latency = lock(&granted).expect("just observed") - widened;
                    best = best.min(latency);
                });
                drop(held);
            }
            assert!(
                best < STOP_POLL / 2,
                "from {start} the fastest widen took {best:?}, i.e. the waiter sat out a \
                 poll slice"
            );
        }
    }

    #[test]
    fn a_guard_dropped_on_another_thread_releases_the_slot_it_was_granted() {
        // AC E: a `QueueGuard` is `Send` — sending it over this channel is that fact,
        // structurally — so it may be granted on one thread and dropped on another. It
        // must release the slot **it** was granted: releasing `current().id()` instead
        // would leave the granting thread in the holder set forever, a phantom holder
        // every later acquire of that thread mistakes for a re-entry.
        let slot = QueueSlot::new("heavy");
        let (to_main, from_worker) = std::sync::mpsc::channel();
        let (to_worker, from_main) = std::sync::mpsc::channel::<()>();
        let regranted = Arc::new(AtomicUsize::new(0));
        let lane = &slot;
        thread::scope(|scope| {
            {
                let regranted = Arc::clone(&regranted);
                scope.spawn(move || {
                    let guard = lane
                        .acquire(QueuePriority::Normal, &StopToken::new())
                        .expect("a free lane");
                    to_main.send(guard).expect("the main thread is listening");
                    from_main.recv().expect("the main thread answers");
                    // This thread is the one a stale holder entry would strand: a
                    // re-entrant guard owns nothing, so `held` would stay 0.
                    let _guard = lane
                        .acquire(QueuePriority::Normal, &StopToken::new())
                        .expect("an un-flipped stop");
                    regranted.store(lane.held(), Ordering::SeqCst);
                });
            }
            let guard = from_worker.recv().expect("the worker granted");
            assert_eq!(slot.held(), 1);
            drop(guard);
            assert_eq!(slot.held(), 0, "the cross-thread drop released nothing");
            to_worker.send(()).expect("the worker is listening");
        });
        assert_eq!(
            regranted.load(Ordering::SeqCst),
            1,
            "the granting thread was left in the holder set, so its next acquire was \
             mistaken for a re-entry"
        );
        // And the lane is takeable again from here.
        drop(slot.hold());
    }

    #[test]
    fn a_reentrant_acquire_on_a_wide_lane_takes_no_ticket_and_frees_nothing() {
        // The unit-driven shape — a claim-bearing beat holding the lane above its poll
        // and running through the decorator beneath it on the same thread — on a lane
        // several threads hold at once. The carve-out now asks the holder SET, so a
        // second holder beside this thread cannot make the re-entry look like a waiter.
        let slot = QueueSlot::with_capacity("heavy", 3);
        let stage = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            {
                let slot = Arc::clone(&slot);
                let stage = Arc::clone(&stage);
                scope.spawn(move || {
                    let _held = slot.hold();
                    park_until(|| stage.load(Ordering::SeqCst) > 0);
                });
            }
            wait_until(|| slot.held() == 1);
            let outer = slot
                .acquire(QueuePriority::Normal, &StopToken::new())
                .expect("a free slot on a lane of three");
            assert_eq!(slot.held(), 2, "the outer acquire took a second slot");
            // The re-entry asks for a DIFFERENT level, which is as irrelevant on a wide
            // lane as on a narrow one: the no-op guard is keyed on the owning thread.
            let inner = slot
                .acquire(QueuePriority::High, &StopToken::new())
                .expect("a re-entry is granted at once");
            assert_eq!(slot.held(), 2, "the re-entry took a third slot");
            assert_eq!(queued(&slot), 0, "the re-entry took a ticket");
            drop(inner);
            assert_eq!(slot.held(), 2, "the inner drop freed a slot");
            drop(outer);
            assert_eq!(slot.held(), 1, "the outer drop freed nothing");
            stage.store(1, Ordering::SeqCst);
        });
        assert_eq!(slot.held(), 0);
    }

    #[test]
    fn the_registry_applies_the_declared_capacities() {
        // One slot per name, minted by `slot()` at 1: a bare `queue NAME` names no
        // capacity, and a default of 0 would be a pause nobody asked for.
        let registry = QueueRegistry::new();
        let live = registry.slot("ops.媒体-heavy");
        assert!(Arc::ptr_eq(&live, &registry.slot("ops.媒体-heavy")));
        assert!(!Arc::ptr_eq(&live, &registry.slot("light")));
        assert_eq!(live.name(), "ops.媒体-heavy");
        assert_eq!(live.capacity(), 1, "a bare mint is a lane of one");
        let orphan = registry.slot("retired");

        // The refusal seam: a front-end asked to widen a lane no service declares must
        // tell "no such lane" from "one, at 1", which `slot()` cannot (asking creates
        // it). A miss leaves nothing behind, and a near-miss on the canonical name misses.
        assert!(registry.existing("ops.媒体-gpu").is_none());
        assert!(registry.existing("ops.媒体-gpu").is_none());
        assert!(
            registry.declared().is_empty(),
            "nothing is declared before an apply"
        );

        // AC H's registry half: the declared capacity is written onto every lane the
        // config names, retuning a live slot in place and minting a missing one at its
        // declared capacity, not at 1.
        registry.apply_capacity(&[declared("ops.媒体-heavy", 3), declared("ops.媒体-gpu", 2)]);
        assert_eq!(live.capacity(), 3);
        assert!(Arc::ptr_eq(&live, &registry.slot("ops.媒体-heavy")));
        let gpu = registry
            .existing("ops.媒体-gpu")
            .expect("the declared lane is minted");
        assert_eq!(gpu.capacity(), 2);
        assert!(registry.existing("媒体-gpu").is_none());
        assert!(registry.existing("ops.媒体-gp").is_none());
        let declared_now = |registry: &QueueRegistry| -> Vec<(String, usize)> {
            registry
                .declared()
                .into_iter()
                .map(|q| (q.name, q.capacity))
                .collect()
        };
        assert_eq!(
            declared_now(&registry),
            [
                ("ops.媒体-heavy".to_owned(), 3),
                ("ops.媒体-gpu".to_owned(), 2)
            ]
        );

        // The reload that drops a key puts that lane back to one and replaces the list
        // whole; a lane the config no longer mentions is left alone.
        registry.apply_capacity(&[declared("ops.媒体-heavy", 1)]);
        assert_eq!(live.capacity(), 1);
        assert_eq!(orphan.capacity(), 1);
        assert_eq!(declared_now(&registry), [("ops.媒体-heavy".to_owned(), 1)]);

        // A declared `0` rides the same path verbatim and means **paused**: a paused lane
        // grants to nobody, which `hold` (a pre-flipped stop, so it never parks) reports
        // by panicking rather than by hanging. The reload that releases it is the reload
        // that widens one, including onto a lane minted already paused.
        registry.apply_capacity(&[declared("ops.媒体-heavy", 0)]);
        assert_eq!(live.capacity(), 0, "a declared pause was clamped away");
        assert_eq!(
            live.held(),
            0,
            "pausing a free lane leaves it free, not held"
        );
        let held = std::panic::catch_unwind(|| drop(live.hold()));
        assert!(
            held.is_err(),
            "a paused lane grants nothing, not even to `hold`"
        );
        registry.apply_capacity(&[declared("ops.媒体-heavy", 2)]);
        assert_eq!(live.capacity(), 2);
        registry.apply_capacity(&[declared("ops.媒体-cold", 0)]);
        assert_eq!(registry.slot("ops.媒体-cold").capacity(), 0);
    }

    #[test]
    fn readings_list_the_declared_lanes_with_their_slot_counts() {
        // The census the daemon's clients read: every declared lane, a lane no service's
        // `queue` names included, with the slot's own held and waiting counts. A slot
        // `slot()` minted that no config declares is no lane to report.
        let registry = QueueRegistry::new();
        registry.apply_capacity(&[declared("重い.heavy", 1), declared("gpu", 2)]);
        let ghost = registry.slot("ghost");
        let reading = |name: &str, capacity, held, waiting| LaneReading {
            name: name.to_owned(),
            capacity,
            held,
            waiting,
        };
        assert_eq!(
            registry.readings(),
            [reading("gpu", 2, 0, 0), reading("重い.heavy", 1, 0, 0)],
            "sorted by name, the undeclared mint left out"
        );

        let heavy = registry.existing("重い.heavy").expect("a declared lane");
        let held = heavy.hold();
        let _ghost_held = ghost.hold();
        let stop = StopToken::new();
        thread::scope(|scope| {
            let waiter = {
                let heavy = Arc::clone(&heavy);
                let stop = stop.clone();
                scope.spawn(move || heavy.acquire(QueuePriority::Normal, &stop).is_some())
            };
            wait_until(|| heavy.waiting() == 1);
            assert_eq!(
                registry.readings(),
                [reading("gpu", 2, 0, 0), reading("重い.heavy", 1, 1, 1)],
                "a held place and a parked taker are counted on their lane"
            );
            drop(held);
            assert!(waiter.join().unwrap(), "the waiter never got the lane");
        });
        assert_eq!(
            registry.readings(),
            [reading("gpu", 2, 0, 0), reading("重い.heavy", 1, 0, 0)],
            "the admitted taker gave its place back"
        );

        // A reload that drops a lane drops it from the census, though its slot lives on.
        registry.apply_capacity(&[declared("重い.heavy", 0)]);
        assert_eq!(registry.readings(), [reading("重い.heavy", 0, 0, 0)]);
        assert!(registry.existing("gpu").is_some());
    }

    // --- the machine's run limit ------------------------------------------------

    /// A service's reference to the lane `name`, at the default level.
    fn on(name: &str) -> afkd_lang::QueueRef {
        afkd_lang::QueueRef {
            name: name.to_owned(),
            priority: QueuePriority::Normal,
        }
    }

    /// A registry declaring `lanes`, each at its capacity, under a run limit of `limit`.
    fn limited(lanes: &[(&str, usize)], limit: usize) -> Arc<QueueRegistry> {
        let registry = QueueRegistry::new();
        let declared: Vec<afkd_lang::Queue> = lanes
            .iter()
            .map(|(name, capacity)| declared(name, *capacity))
            .collect();
        registry.apply_capacity(&declared);
        registry.set_limit(Some(limit));
        registry
    }

    /// The registry's limit, which the test set.
    fn the_limit(registry: &QueueRegistry) -> Arc<QueueSlot> {
        registry.limit().expect("the test set a limit")
    }

    #[test]
    fn two_lanes_under_a_limit_of_one_never_run_two_runs_at_once() {
        // Two services on lanes of their own, each lane a place wide: alone, each lane would
        // let its run beside the other's. The limit of 1 above both lets one run at a time, and
        // the shared `Recorder` panics on the second, however brief the overlap.
        let registry = limited(&[("ops.媒体-a", 1), ("b", 1)], 1);
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let runner = |lane: &str| {
            QueuedRunner::new(
                Arc::clone(&inner) as Arc<_>,
                registry
                    .service_lane(Some(&on(lane)))
                    .expect("a declared lane"),
                ReportHandle::noop(),
            )
        };
        let (a, b) = (runner("ops.媒体-a"), runner("b"));
        thread::scope(|scope| {
            for runner in [&a, &b] {
                scope.spawn(move || {
                    for _ in 0..30 {
                        runner.run_once(&base());
                    }
                });
            }
        });
        assert_eq!(lock(&runs).len(), 60, "a run was dropped");
        assert_eq!(
            the_limit(&registry).held(),
            0,
            "a place on the limit was kept"
        );
    }

    #[test]
    fn a_limit_of_two_does_not_widen_a_lane_of_one() {
        // Both services on `heavy`, a place wide, under a limit of 2: the second run takes the
        // limit's second place and still waits at `heavy`'s door.
        let registry = limited(&[("heavy", 1)], 2);
        let heavy = registry.existing("heavy").expect("a declared lane");
        let limit = the_limit(&registry);
        let inner = Arc::new(GatedRecorder::new());
        let max = Arc::clone(&inner.max);
        let runners: Vec<QueuedRunner> = (0..2)
            .map(|_| {
                QueuedRunner::new(
                    Arc::clone(&inner) as Arc<_>,
                    registry
                        .service_lane(Some(&on("heavy")))
                        .expect("a declared lane"),
                    ReportHandle::noop(),
                )
            })
            .collect();
        thread::scope(|scope| {
            for runner in &runners {
                scope.spawn(move || runner.run_once_facts(&base()));
            }
            wait_until(|| heavy.held() == 1 && heavy.waiting() == 1);
            assert_eq!(
                limit.held(),
                2,
                "the waiter at `heavy` holds the limit's second place"
            );
            // Several poll slices, so a second grant would have had its chance.
            thread::sleep(STOP_POLL * 2);
            assert_eq!(heavy.waiting(), 1, "the lane of one let its waiter in");
            inner.release();
        });
        assert_eq!(max.load(Ordering::SeqCst), 1, "two runs held a lane of one");
        assert_eq!((limit.held(), heavy.held()), (0, 0), "a place was kept");
    }

    #[test]
    fn a_service_on_no_lane_waits_on_the_limit_alone() {
        let registry = QueueRegistry::new();
        assert!(
            registry.service_lane(None).is_none(),
            "a service on no lane, on a machine with no limit, waits on nothing"
        );
        registry.apply_capacity(&[declared("heavy", 1)]);
        registry.set_limit(Some(1));
        let limit = the_limit(&registry);
        let lane = registry.service_lane(None).expect("the limit");
        assert!(
            Arc::ptr_eq(lane.slot(), &limit),
            "its one slot is the limit"
        );
        assert!(lane.limit.is_none(), "it takes the limit once");
        assert_eq!(lane.name(), RUN_LIMIT);
        // No verb that names a lane reaches the limit.
        assert!(registry.existing(RUN_LIMIT).is_none());
        assert!(registry.existing(RUN_LIMIT_WORDS).is_none());
        assert_eq!(
            registry
                .readings()
                .into_iter()
                .map(|reading| reading.name)
                .collect::<Vec<_>>(),
            ["heavy"]
        );
        registry.apply_capacity(&[declared("heavy", 3)]);
        assert_eq!(limit.capacity(), 1, "a lane's apply moved the limit");

        // A re-entry on the holding thread, the claim-bearing beat's runner beneath it, takes
        // no second place on either slot.
        let heavy = registry.existing("heavy").expect("a declared lane");
        let declared_lane = registry.service_lane(Some(&on("heavy"))).expect("a lane");
        let outer = declared_lane
            .acquire(&StopToken::new())
            .expect("free slots");
        let inner = declared_lane
            .acquire(&StopToken::new())
            .expect("a re-entry");
        assert_eq!(
            (limit.held(), heavy.held()),
            (1, 1),
            "the re-entry took a place"
        );
        drop(inner);
        assert_eq!(
            (limit.held(), heavy.held()),
            (1, 1),
            "the re-entry freed a place"
        );
        drop(outer);
        assert_eq!((limit.held(), heavy.held()), (0, 0));

        // Held elsewhere, the limit parks the lane-less run at its door.
        let script = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(Arc::clone(&script) as Arc<_>, lane, ReportHandle::noop());
        let held = limit.hold();
        thread::scope(|scope| {
            let run = scope.spawn(|| runner.run_once_facts(&base()));
            wait_until(|| limit.waiting() == 1);
            assert_eq!(script.runs(), 0, "the run went past the limit");
            drop(held);
            run.join().unwrap();
        });
        assert_eq!(script.runs(), 1, "the freed limit never let the run in");
    }

    #[test]
    fn raising_the_limit_admits_a_waiter_at_once() {
        // The raise retunes the live slot, whose widen wakes the line: the waiter starts now,
        // not a poll slice later. The minimum of several samples, as the lane's own widen test.
        let mut best = Duration::from_secs(60);
        for _ in 0..5 {
            let registry = limited(&[], 1);
            let limit = the_limit(&registry);
            let lane = registry.service_lane(None).expect("the limit");
            let granted: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
            let held = limit.hold();
            thread::scope(|scope| {
                {
                    let granted = Arc::clone(&granted);
                    let lane = &lane;
                    scope.spawn(move || {
                        let _guard = lane.acquire(&StopToken::new()).expect("an un-flipped stop");
                        *lock(&granted) = Some(Instant::now());
                    });
                }
                wait_until(|| limit.waiting() == 1);
                thread::sleep(Duration::from_millis(5));
                let raised = Instant::now();
                registry.set_limit(Some(2));
                wait_until(|| lock(&granted).is_some());
                best = best.min(lock(&granted).expect("just observed") - raised);
            });
            assert!(
                Arc::ptr_eq(&limit, &the_limit(&registry)),
                "the raise minted a new slot"
            );
            assert_eq!(limit.capacity(), 2);
            drop(held);
        }
        assert!(
            best < STOP_POLL / 2,
            "the fastest raise took {best:?}, i.e. the waiter sat out a poll slice"
        );
    }

    #[test]
    fn a_stop_that_cuts_a_wait_gives_back_every_slot_taken() {
        // `heavy` is held by a `with queue(heavy)` block, which never takes the limit. The run
        // takes the free limit, parks at `heavy`, and the stop cuts it there: the limit's place
        // is given back with the wait.
        let registry = limited(&[("heavy", 1)], 1);
        let heavy = registry.existing("heavy").expect("a declared lane");
        let limit = the_limit(&registry);
        let lane = registry.service_lane(Some(&on("heavy"))).expect("a lane");
        let block = heavy.hold();
        assert_eq!(limit.held(), 0, "a block took the limit");
        let stop = StopToken::new();
        thread::scope(|scope| {
            let waiter = scope.spawn(|| lane.acquire(&stop).is_none());
            wait_until(|| heavy.waiting() == 1);
            assert_eq!(
                limit.held(),
                1,
                "the run waits at `heavy` holding the limit"
            );
            stop.stop();
            assert!(waiter.join().unwrap(), "the stop-cut wait took the lane");
        });
        assert_eq!(
            limit.reading().held,
            0,
            "the cut wait kept its place on the limit"
        );
        assert_eq!(
            (limit.waiting(), heavy.waiting()),
            (0, 0),
            "a ticket was left"
        );
        drop(block);

        // Cut at the limit's own door, it took nothing at `heavy` either.
        let held = limit.hold();
        let stop = StopToken::new();
        thread::scope(|scope| {
            let waiter = scope.spawn(|| lane.acquire(&stop).is_none());
            wait_until(|| limit.waiting() == 1);
            stop.stop();
            assert!(waiter.join().unwrap(), "the stop-cut wait took the limit");
        });
        assert_eq!((limit.held(), heavy.held()), (1, 0));
        assert_eq!(
            (limit.waiting(), heavy.waiting()),
            (0, 0),
            "a ticket was left"
        );
        drop(held);
    }

    #[test]
    fn a_run_held_by_the_limit_is_announced_once_on_its_own_lane() {
        // The run waits at both doors in turn, the limit's and then its lane's, and names its
        // own lane once: a front-end draws the announced lane as the service's.
        let registry = limited(&[("ops.媒体-heavy", 1)], 1);
        let heavy = registry
            .existing("ops.媒体-heavy")
            .expect("a declared lane");
        let limit = the_limit(&registry);
        for (lane, door) in [
            (
                registry.service_lane(Some(&on("ops.媒体-heavy"))),
                Some(&heavy),
            ),
            (registry.service_lane(None), None),
        ] {
            let reporter = RecordingReporter::shared();
            let runner = QueuedRunner::new(
                Arc::new(ScriptRunner::proceeding()) as Arc<_>,
                lane.expect("a lane"),
                ReportHandle::new(Arc::clone(&reporter) as Arc<dyn Reporter>, "svc"),
            );
            let held_limit = limit.hold();
            let held_lane = door.map(|slot| slot.hold());
            thread::scope(|scope| {
                let run = scope.spawn(|| runner.run_once_facts(&base()));
                wait_until(|| limit.waiting() == 1);
                thread::sleep(STOP_POLL * 2);
                drop(held_limit);
                if let Some(slot) = door {
                    wait_until(|| slot.waiting() == 1);
                    thread::sleep(STOP_POLL * 2);
                }
                drop(held_lane);
                run.join().unwrap();
            });
            let own = door.map_or(RUN_LIMIT, |slot| slot.name());
            assert_eq!(reporter.snapshot(), [format!("queued:svc:{own}")]);
        }
    }

    #[test]
    fn leaving_clears_the_limit_and_frees_a_kept_lane() {
        let registry = limited(&[("heavy", 1)], 1);
        let kept = registry.service_lane(None).expect("the limit");
        registry.set_limit(None);
        assert!(registry.limit().is_none());
        assert!(
            registry.service_lane(None).is_none(),
            "a new service is under no limit"
        );
        let heavy = registry
            .service_lane(Some(&on("heavy")))
            .expect("a declared lane");
        assert!(
            heavy.limit.is_none(),
            "a new service on a lane is under no limit"
        );

        // A service a reload kept still has the old slot, widened past any count.
        let first = kept.slot().hold();
        thread::scope(|scope| {
            scope.spawn(|| drop(kept.slot().hold()));
        });
        drop(first);
        assert_eq!(kept.slot().capacity(), usize::MAX);

        // A later join mints a limit of its own.
        registry.set_limit(Some(2));
        assert!(!Arc::ptr_eq(kept.slot(), &the_limit(&registry)));
        assert_eq!(the_limit(&registry).capacity(), 2);
    }

    #[test]
    fn a_run_on_no_lane_waits_for_the_machines_run_limit() {
        assert_eq!(waiting_for(RUN_LIMIT), "the machine's run limit");
        assert_eq!(waiting_for("ops.媒体-heavy"), "queue ops.媒体-heavy");
    }
}
