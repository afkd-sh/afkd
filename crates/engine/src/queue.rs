//! The named cross-service mutual-exclusion lane (`queue NAME`): the slot itself, the
//! process-wide registry that shares one slot per name, and the [`StepsRunner`]
//! decorator that runs a service's bodies through it.
//!
//! A queue is **`parallelism` runs wide** — 1 unless the declaration says otherwise —
//! and it covers a joined service's **runs**: every run of `run` holds the lane for its
//! whole extent, so at most `parallelism` of the services on one queue overlap in the
//! work they do. A run that comes due on a full lane **waits** and runs when a holder
//! finishes — announcing that wait as
//! [`Reporter::queue_waiting`](crate::report::Reporter::queue_waiting), which the
//! front-end renders as its own `Queued` state rather than as a run that has begun.
//!
//! When a slot frees it goes to the waiting run with the **highest**
//! [`QueuePriority`] — the level its service wrote on its own `queue NAME { priority … }`
//! reference — ties broken by **arrival order**, so lane-mates at one level are granted
//! in the plain FIFO order they have always been. Three properties fall out of that and
//! are deliberate: **nothing is preempted** (the level decides who goes next, never who
//! is interrupted, so a `Low` run that takes an hour holds the lane for an hour); a
//! **free** lane is taken by whoever asks, at any level; and priority is **strict**, so a
//! `Low` service behind a lane-mate that is always ready at a higher level can wait
//! indefinitely. There is no ageing rule — that is what asking for priority buys.
//!
//! A service's `init`/`cleanup` never take the lane, in either direction. The lane
//! serializes jobs, not the brackets around them: a service parked on its `init` has
//! not armed — its trigger is not watching, and an edit or a delivery in that window is
//! gone — and a control `Restart`, which tears the service down through `cleanup` and
//! back up through `init`, would hang for as long as a lane-mate's run. A lifecycle
//! body therefore runs the moment the service thread reaches it, on a held lane exactly
//! as on a free one, which is byte-for-byte an unqueued service's path.
//!
//! A **claim-bearing** (forge) trigger takes the same lane one level higher: its beat
//! does irreversible remote work — the claim lock, the vendor's `on_claim` moves —
//! before it ever reaches the runner, so it acquires before it polls and holds across
//! its own run. The [`QueuedRunner`] beneath it then re-acquires on that same thread,
//! which is why [`QueueSlot`] is **re-entrant per owning thread**: the decorator stays
//! the unconditional backstop for every trigger kind without deadlocking against a
//! trigger that already owns the lane.
//!
//! Nothing is ever dropped and no waiter limit is needed, because the depth is
//! structural: a service is one thread with a synchronous drive loop and a single
//! coalescing pending slot ([`crate::run`]), so it can have at most **one** thing
//! waiting on the lane and the line never grows past *(services naming it) − 1*. That
//! bound is also what a **paused** lane (`parallelism 0`, which grants to nobody) banks:
//! one run per member, not one per beat the pause covered, so an hourly member held for
//! six hours runs **once** when the lane reopens. The
//! ticket exists only to make the order fair, not to bound it — which is also why the
//! grant scans the line rather than indexing it: at that length a scan is the honest
//! implementation, and it is the same reason a fourth priority level would not pay.
//!
//! The lane is **process-local**: an in-memory `Arc`, not a file lock, so two daemons
//! on one host share nothing.
//!
//! Shaped on [`crate::active_runs`]: a small, self-contained primitive plus the one
//! decorator that uses it, both unit-tested here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;

use afkd_config::QueuePriority;

use crate::context::RunContext;
use crate::report::ReportHandle;
use crate::signal::Signal;
use crate::step::{Body, RunFacts, StepsRunner};
use crate::sync::{lock, StopToken, STOP_POLL};

/// One lane: a counted mutual-exclusion slot — `parallelism` holders wide, 1 by default —
/// with a priority waiting line.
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

struct SlotState {
    /// How many guards are currently out. Never decremented below zero; may briefly
    /// **exceed** `capacity` after a narrowing, which admits nobody until it drains.
    held: usize,
    /// How many guards may be out at once — the lane's declared parallelism. Not a
    /// `Default`: a `usize` default of 0 would wedge the lane shut *by omission*, so
    /// every construction path writes it ([`QueueSlot::with_parallelism`]). A
    /// **declared** 0 is the opposite — a pause the operator asked for, granting nothing
    /// until the lane is widened.
    capacity: usize,
    /// The threads the live guards belong to, empty when the lane is free. A second
    /// acquire from a thread **already in this set** is a re-entry, not a waiter: it is
    /// granted a no-op guard, takes no ticket, and leaves `held`/`holders` to the outer
    /// guard.
    ///
    /// This exists for exactly one shape: a claim-bearing (forge) trigger takes the lane
    /// above its poll and then runs through the [`QueuedRunner`] beneath it *inline, on
    /// its own service thread*. It is not a general recursive lock — a runner that ever
    /// handed a run to **another** thread would make that thread a genuine waiter on a
    /// lane its own beat holds, and it would park until the stop.
    ///
    /// A **set** rather than one `Option`: past parallelism 1 several threads hold the
    /// lane at once, and one slot cannot answer "is this thread one of them". There is
    /// still no depth counter — a re-entrant guard owns nothing, so only the outer guard
    /// removes the thread.
    holders: HashSet<ThreadId>,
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
    /// A free lane named `name`, one run wide — what a bare `queue NAME` buys.
    pub fn new(name: impl Into<String>) -> Arc<Self> {
        Self::with_parallelism(name, 1)
    }

    /// A free lane named `name`, `parallelism` runs wide — what the registry mints a
    /// declared lane through. The width is written **verbatim**, `0` included: a declared
    /// `0` is a **paused** lane, which grants nothing until it is widened, and that is the
    /// point of it. [`QueueSlot::new`] still mints **1**, since a bare `queue NAME` names
    /// no width and a default of 0 would be a pause nobody asked for.
    pub fn with_parallelism(name: impl Into<String>, parallelism: usize) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            state: Mutex::new(SlotState {
                held: 0,
                capacity: parallelism,
                holders: HashSet::new(),
                next_ticket: 0,
                waiting: VecDeque::new(),
            }),
            woken: Condvar::new(),
        })
    }

    /// The lane's name — the lane a queued run names on its `queue_waiting` event.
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
    /// level even under an already-flipped token, so a queued service's uncontended run
    /// behaves exactly like an unqueued one and the decorator adds no second reason to
    /// skip a run the drive loop already decided to run.
    ///
    /// The level is an **argument** rather than a defaulted one: every caller states the
    /// level it waits at, so none can silently inherit `Normal`. In production it always
    /// comes off a [`Lane`], which carries the service's configured level for it.
    pub fn acquire(&self, priority: QueuePriority, stop: &StopToken) -> Option<QueueGuard<'_>> {
        self.acquire_notifying(priority, stop, || {})
    }

    /// [`acquire`](Self::acquire), calling `on_wait` **once** if this caller actually has
    /// to wait — the seam a forge beat narrates its pre-poll block through and the one
    /// [`QueuedRunner`] announces a queued run on, so a wait is never silent.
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
        let me = std::thread::current().id();
        if state.holders.contains(&me) {
            return Some(QueueGuard::reentrant());
        }
        let ticket = take_ticket(&mut state, priority);
        let mut notify = Some(on_wait);
        loop {
            if is_next(&state, ticket) {
                grant(&mut state, ticket, me);
                // Past parallelism 1 a grant can leave a slot free with the line still
                // occupied — and the waiter that is now best may have parked as
                // *not* best, with nothing left to wake it inside its `STOP_POLL`
                // slice. Wake the line so the cascade runs at once rather than one
                // 50 ms slice per grant.
                let cascade = state.held < state.capacity && !state.waiting.is_empty();
                drop(state);
                if cascade {
                    self.woken.notify_all();
                }
                return Some(QueueGuard::held(self, me));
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
    /// If the lane admits nothing — every slot held by other threads, or the lane
    /// **paused** at `parallelism 0`, which grants to nobody at all.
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

    /// How many callers are currently in the waiting line — an observation point for
    /// the tests that need "the other service really *is* blocked on this lane" as a
    /// fact rather than as a sleep. `pub` because the forge spine's own lane tests live
    /// in `afkd-forge`, where a `pub(crate)` seam is invisible; nothing in the production
    /// path reads it, and the lane's behaviour must never depend on it.
    pub fn waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    /// How many runs may hold this lane at once. `pub` for the same reason
    /// [`waiting`](Self::waiting) is — the app's and the forge spine's lane tests live
    /// outside this crate.
    pub fn parallelism(&self) -> usize {
        lock(&self.state).capacity
    }

    /// How many guards are currently out — the observation point a test needs for "the
    /// lane really is full" as a fact rather than as a sleep. May exceed
    /// [`parallelism`](Self::parallelism) while a narrowing drains.
    pub fn held(&self) -> usize {
        lock(&self.state).held
    }

    /// Set how many runs may hold this lane at once and wake the line, so a **widen**
    /// frees its waiters at once rather than one `STOP_POLL` slice later.
    ///
    /// **Narrowing never touches a live guard.** `held` may exceed the new `capacity`
    /// until those guards drop, and [`is_next`]'s `held < capacity` admits nobody
    /// meanwhile — so a narrowed lane runs its in-flight runs to their own end and simply
    /// stops granting. That rule lives here, in the slot, so no front-end can re-implement
    /// it wrongly.
    ///
    /// `0` is that narrowing taken to its limit — a **pause**. It is written verbatim,
    /// not clamped: the live guards run to their own end, nothing new is admitted after
    /// they drop, and a later widen releases the whole line at once.
    pub fn set_parallelism(&self, parallelism: usize) {
        lock(&self.state).capacity = parallelism;
        self.woken.notify_all();
    }

    /// Release one slot and wake the line. Called from [`QueueGuard::drop`] only.
    ///
    /// **`notify_all`, never `notify_one`:** one `Condvar` serves every waiter and the
    /// wake condition is *per-ticket* (being the best waiter), so a `notify_one` may
    /// wake a waiter that is not, which re-checks, fails, and parks again while the one
    /// that would win is never woken. Every wait on this lane is
    /// [`acquire`](Self::acquire)'s, which re-checks within a `STOP_POLL` slice, so that
    /// is promptness and ordering hygiene rather than a hang guard — the same choice
    /// [`crate::sync`]'s stop flip and the test doubles already make.
    ///
    /// The **granted** thread is released, not the dropping one: a guard may cross
    /// threads, and removing `current().id()` would then leave the granting thread in
    /// `holders` forever — a phantom holder every later acquire of that thread would
    /// mistake for a re-entry.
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
    /// Report the lane's name and how full it is; the `Condvar` internals are not
    /// meaningful to print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("QueueSlot")
            .field("name", &self.name)
            .field("held", &state.held)
            .field("parallelism", &state.capacity)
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

/// Whether `ticket` may take a slot now: it is the best waiter and the lane has room.
///
/// `held < capacity` is the whole of the counting, and it is also where a narrowing
/// lands: while `held` still exceeds a lowered `capacity` this admits nobody.
fn is_next(state: &SlotState, ticket: u64) -> bool {
    state.held < state.capacity && best_ticket(state) == Some(ticket)
}

/// Hand a slot to `thread`: count it held, record the holder, and remove the **winning**
/// ticket — by id, since the winner need not be at the front.
fn grant(state: &mut SlotState, ticket: u64, thread: ThreadId) {
    state.held += 1;
    state.holders.insert(thread);
    state.waiting.retain(|w| w.ticket != ticket);
}

/// One held slot, released on drop.
pub struct QueueGuard<'a> {
    /// The lane to release when this guard drops **and the thread it was granted to**, or
    /// `None` for a **re-entrant** guard: one handed to a thread that already holds the
    /// lane, which owns nothing and must release nothing. Only the outer guard's drop
    /// frees the slot.
    ///
    /// The thread rides here rather than being read at drop time so a guard that crosses
    /// threads still releases *its own* entry; that also keeps `QueueGuard` `Send`, which
    /// a per-thread holder table would not.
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

    /// The lane's name — what a queued run announces its wait on.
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
    /// The lanes the last [`apply_parallelism`](Self::apply_parallelism) declared, which
    /// `daemon.reset_capacity` restores a lane's width from. Empty until the first apply.
    declared: Mutex<Vec<afkd_config::Queue>>,
}

impl QueueRegistry {
    /// A registry with no lanes yet, shared as an `Arc`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The lane named `name`, minting it on first use at parallelism 1. The per-service
    /// build path knows the name, not the number — [`apply_parallelism`](Self::apply_parallelism)
    /// is what writes the declared width.
    ///
    /// Minting at 1 cannot leak a run past a lane declared **paused**, because the apply
    /// lands before any service thread exists: the first build calls the per-service build
    /// and then `apply_parallelism` inside one function, and the daemon only constructs
    /// and starts the supervisor from that function's `Ready`.
    pub fn slot(&self, name: &str) -> Arc<QueueSlot> {
        Arc::clone(
            lock(&self.slots)
                .entry(name.to_string())
                .or_insert_with(|| QueueSlot::new(name)),
        )
    }

    /// The lane named `name`, or `None` when nothing has minted it — the **non-minting**
    /// twin of [`slot`](Self::slot).
    ///
    /// The seam a front-end needs in order to *refuse* an unknown lane rather than conjure
    /// one: an operator verb naming a lane no service declares must answer "there is no
    /// such lane", and `slot()` would silently create it (and then widen the phantom).
    pub fn existing(&self, name: &str) -> Option<Arc<QueueSlot>> {
        lock(&self.slots).get(name).map(Arc::clone)
    }

    /// Write each declared lane's `parallelism` onto its slot, minting the slot when the
    /// name has none yet.
    ///
    /// Called at the two **apply** points — the boot build and an accepted reload — never
    /// inside a build, which may be for a reload that is later refused or that fails to
    /// load. Because it writes **every** declared lane, a reload that drops a
    /// `parallelism 2` puts that lane back to 1; a lane no longer declared at all is left
    /// alone, since nothing references it any more. The list itself is kept as the
    /// [`declared`](Self::declared) lanes, so a run reads the widths of the config that is
    /// live now rather than the one its service was built under.
    pub fn apply_parallelism(&self, queues: &[afkd_config::Queue]) {
        *lock(&self.declared) = queues.to_vec();
        // The slots are collected under the registry lock and retuned with it dropped:
        // `set_parallelism` notifies waiters, and a notice must never run under a lock a
        // waking thread might want.
        let slots: Vec<(Arc<QueueSlot>, usize)> = {
            let mut map = lock(&self.slots);
            queues
                .iter()
                .map(|q| {
                    let slot = map
                        .entry(q.name.clone())
                        .or_insert_with(|| QueueSlot::with_parallelism(&q.name, q.parallelism));
                    (Arc::clone(slot), q.parallelism)
                })
                .collect()
        };
        for (slot, parallelism) in slots {
            slot.set_parallelism(parallelism);
        }
    }

    /// The lanes the last [`apply_parallelism`](Self::apply_parallelism) declared, empty
    /// before any apply. A clone, so no caller holds the registry's lock across a run.
    pub fn declared(&self) -> Vec<afkd_config::Queue> {
        lock(&self.declared).clone()
    }
}

/// A [`StepsRunner`] decorator that runs the service's **runs** through one
/// [`QueueSlot`]; `init`/`cleanup` pass straight through (see
/// [`run_body`](StepsRunner::run_body)).
///
/// Wired **outside** the `ReportingRunner` (`QueuedRunner { ReportingRunner {
/// ServiceRunner } }`), deliberately: the wait is a state of its own
/// (`Reporter::queue_waiting`, the front-end's `Queued` badge), and it can only be
/// announced *before* the run if it happens above the bracket. Two consequences fall
/// out of that order, and they are the point of it: the engine-measured run span
/// **excludes** the wait, so a run that queued an hour still reports its body time; and
/// a run whose wait the stop cuts short returns [`RunFacts::none`] without ever reaching
/// the reporter, so a shutdown never logs a run that did not run.
///
/// Because the decorator is outermost, **both** of its run entries are live production
/// paths: a keyless trigger's bare-signal run enters at `run_once` here and is funnelled
/// into `run_once_facts` by the reporter beneath.
///
/// A claim-bearing (forge) trigger holds the lane from before its poll, so by the time
/// its run reaches here the acquire is a re-entrant no-op that neither waits nor can be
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
    /// Gate `inner`'s every run on `lane`, announcing a real wait on `report`.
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

    /// Take the lane for a run **at the service's configured level**, announcing the
    /// wait **once** if it actually parks: the service is `Queued` for as long as this
    /// call takes, and the `run_started` the reporter beneath emits on the way in is the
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
        // funnelling would silently re-route an inner runner's bare-signal run into its
        // facts entry. (With the decorator outermost this is a live production path — a
        // keyless trigger's bare-signal run enters here first, and the reporter beneath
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

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // Deliberately transparent: the lane serializes jobs, not the brackets around
        // them. Gating `init` would park a service un-armed behind a lane-mate's run —
        // trigger not yet watching, an edit in that window gone — and gating `cleanup`
        // would make a control `Restart` hang for the length of that run, since it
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
            lock(&self.runs).push(tag.to_string());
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
    /// panics on the second — which is exactly the contract parallelism > 1 buys.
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

        /// Let every parked run — and every later one — run to its end.
        fn release(&self) {
            self.released.store(1, Ordering::SeqCst);
        }

        fn enter(&self, tag: &str) -> Signal {
            lock(&self.runs).push(tag.to_string());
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
    fn declared(name: &str, parallelism: usize) -> afkd_config::Queue {
        afkd_config::Queue {
            name: name.to_string(),
            namespace: String::new(),
            parallelism,
            line: 1,
            file: std::path::PathBuf::new(),
            order: 0,
        }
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

    /// Park (in small sips) until `cond` holds, **giving up** past a bounded grace — the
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
            assert_eq!(slot.held(), 1);
        }
        assert_eq!(slot.held(), 0);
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
    fn a_paused_lanes_waiters_all_abandon_on_the_stop_and_leave_it_usable() {
        // Quitting with a lane **paused** drains. Two waiters park on a lane that
        // holds nobody and can never grant, so nothing but the stop can free them: both
        // return `None` when it flips, the line is empty afterwards, and a later widen
        // still grants — so an abandoned waiter left no ticket wedging the head. Without
        // this, a daemon told to quit with a paused lane full of parked members would
        // hang on its own drain.
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 0);
        let stop = StopToken::new();
        thread::scope(|scope| {
            let waiters: Vec<_> = [QueuePriority::High, QueuePriority::Normal]
                .into_iter()
                .enumerate()
                .map(|(index, priority)| {
                    let handle = {
                        let slot = Arc::clone(&slot);
                        let stop = stop.clone();
                        scope.spawn(move || slot.acquire(priority, &stop).is_none())
                    };
                    wait_until(|| queued(&slot) == index + 1);
                    handle
                })
                .collect();
            stop.stop();
            for waiter in waiters {
                assert!(waiter.join().unwrap(), "a stop-cut wait took a paused lane");
            }
        });
        assert_eq!(queued(&slot), 0, "an abandoned ticket was left in the line");
        assert_eq!(slot.held(), 0, "the paused lane granted after all");
        // The line is usable again: widening grants to a fresh caller with nothing in
        // its way.
        slot.set_parallelism(1);
        assert!(
            slot.acquire(QueuePriority::Normal, &StopToken::new())
                .is_some(),
            "the abandoned waits left the line wedged"
        );
    }

    #[test]
    fn a_free_lane_is_taken_even_under_a_flipped_stop() {
        // It is the *wait* the stop cuts, not the acquire: an uncontended run on a
        // queued service behaves exactly like an unqueued one, so the decorator never
        // becomes a second reason to skip a run the drive loop already decided to run.
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        stop.stop();
        assert!(slot.acquire(QueuePriority::Normal, &stop).is_some());
    }

    #[test]
    fn a_reentrant_acquire_is_a_no_op_guard_and_only_the_outer_drop_releases() {
        // The shape a claim-bearing trigger creates: it holds the lane across its own
        // run, and the `QueuedRunner` beneath it acquires again on that same thread.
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
            // claim-bearing beat that holds the lane and then runs through the decorator
            // beneath it re-enters whatever either of the two says.
            let inner = slot
                .acquire(QueuePriority::High, &stop)
                .expect("a re-entry is granted at once");
            assert_eq!(queued(&slot), 1, "the re-entry took a ticket");
            assert_eq!(slot.held(), 1, "the re-entry counted a second holder");
            // Dropping the INNER guard releases nothing: the lane is still the outer
            // guard's, and the waiter is still parked behind it.
            drop(inner);
            assert_eq!(slot.held(), 1, "the inner drop freed the lane");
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
    fn a_paused_lane_grants_nothing_and_announces_the_wait_once() {
        // A lane at `parallelism 0` grants to nobody even when it is
        // otherwise **free** — `held == 0`, no holder anywhere — because `is_next`'s
        // `held < capacity` is the whole of the counting. That is what separates a pause
        // from a full lane, and it is why no new mechanism was needed for one.
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 0);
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
            slot.set_parallelism(1);
            assert!(waiter.join().unwrap(), "the widened lane never granted");
        });
        assert_eq!(
            notices.load(Ordering::SeqCst),
            1,
            "the release re-announced"
        );
    }

    #[test]
    fn a_queued_run_on_a_paused_lane_never_runs_its_body() {
        // A member of a paused lane still runs its lifecycle bodies (they never take the
        // lane), announces its wait exactly once, and its RUN does not reach the inner
        // runner until the lane is widened.
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 0);
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let reporter = RecordingReporter::shared();
        let runner = QueuedRunner::new(
            inner as Arc<_>,
            Lane::from(Arc::clone(&slot)),
            ReportHandle::new(Arc::clone(&reporter) as Arc<dyn Reporter>, "svc"),
        );
        let ctx = base();
        thread::scope(|scope| {
            // `init`/`cleanup` never take the lane, so a paused lane still arms, reloads
            // and restarts its members — only their runs wait.
            let started = Instant::now();
            for body in [Body::default(), a_body()] {
                assert!(matches!(runner.run_body(&ctx, &body), Signal::Proceed));
                assert_eq!(queued(&slot), 0, "a lifecycle body queued on a paused lane");
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "a lifecycle body waited on the paused lane"
            );

            let run = scope.spawn(|| runner.run_once_facts(&ctx));
            wait_until(|| queued(&slot) == 1);
            thread::sleep(STOP_POLL * 3);
            assert_eq!(
                *lock(&runs),
                vec!["empty".to_string(), "body".to_string()],
                "the run's body ran on a paused lane"
            );
            // Widening releases it, in the usual way and with no second announcement.
            slot.set_parallelism(1);
            run.join().unwrap();
        });
        assert_eq!(
            *lock(&runs),
            vec!["empty".to_string(), "body".to_string(), "run".to_string()],
            "the released run never reached the inner runner"
        );
        assert_eq!(
            reporter.snapshot(),
            vec!["queued:svc:ops::媒体-heavy".to_string()],
            "a run held by a pause names its lane exactly once, as a full lane's wait does"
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
    fn no_lifecycle_body_touches_the_lane() {
        // The carve-out, both halves: empty or not, a lifecycle body runs the moment the
        // service thread reaches it. A body that queued would park an un-armed service —
        // and a control `Restart` — behind a lane-mate's run.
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
            wait_until(|| slot.held() == 1);
            let started = Instant::now();
            for body in [Body::default(), a_body()] {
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
    fn every_run_of_one_runner_serializes_but_a_lifecycle_body_does_not() {
        // The decorator's two run entries share one lane — a facts run and a
        // bare-signal run driven concurrently never overlap (the recorder's live counter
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
        assert_eq!(seen, vec!["body", "run", "run"]);
    }

    #[test]
    fn a_waiting_run_names_its_lane_but_a_lifecycle_body_is_silent() {
        // The announcement is the **wait**, not the run: a run that genuinely parks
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
        // taken here would make the run's own acquire a silent re-entry, and `run_body`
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
            wait_until(|| slot.held() == 1);
            // Both lifecycle shapes, empty and not, against the held lane: silent.
            for body in [Body::default(), a_body()] {
                runner.run_body(&ctx, &body);
            }
            assert!(
                reporter.snapshot().is_empty(),
                "a lifecycle body announced a lane it never took: {:?}",
                reporter.snapshot()
            );
            // Now a run, which does park — and is released only once it is observably in
            // the line, so the wait it announces is a real one.
            let run = scope.spawn(|| runner.run_once_facts(&ctx));
            wait_until(|| queued(&slot) == 1);
            // Several `STOP_POLL` slices parked: one announcement per wait, not per wake.
            thread::sleep(STOP_POLL * 3);
            release.store(1, Ordering::SeqCst);
            run.join().unwrap();
        });
        // Every entry reached the inner runner, so each was un-gated or released rather
        // than skipped — the silence above is the announcement's, not a dead path's.
        assert_eq!(
            *lock(&runs),
            vec!["empty".to_string(), "body".to_string(), "run".to_string()]
        );
        assert_eq!(
            reporter.snapshot(),
            vec!["queued:svc:ops::heavy".to_string()],
            "a waiting run names its lane exactly once, and nothing else does"
        );
    }

    #[test]
    fn a_lane_at_any_level_gates_only_runs_and_announces_one_wait() {
        // The level decides who the lane goes to next,
        // and nothing else. Both lifecycle shapes (empty and non-empty) still run the
        // moment the service thread reaches them — on a held lane, taking no ticket and
        // announcing nothing — so a `high` service cannot arm sooner and a `low` one
        // cannot be delayed in arming or in a `[r]` restart. The run that follows is the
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
                vec!["empty".to_string(), "body".to_string(), "run".to_string()],
                "{priority:?}"
            );
            assert_eq!(
                reporter.snapshot(),
                vec!["queued:svc:ops::媒体-heavy".to_string()],
                "a waiting {priority:?} run names its lane exactly once, and nothing else does"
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

    // --- a wide lane (`queue NAME { parallelism N }`) ---------------------------

    #[test]
    fn a_wide_lane_runs_its_parallelism_of_runs_at_once_and_queues_the_rest() {
        // The feature: at parallelism 3, three runs hold the lane together and the
        // fourth waits — reading `Queued` on the dashboard, which is the
        // `queue_waiting` announcement and nothing else. The lane name is namespaced
        // and non-ASCII, since that is what the resolver stamps on a cross-namespace
        // reference and what the announcement has to carry.
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 3);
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
            "the lane never ran its full parallelism at once"
        );
        assert_eq!(lock(&runs).len(), 4, "a run was dropped rather than queued");
        assert_eq!(slot.held(), 0, "a slot was left held");
        assert_eq!(
            reporter.snapshot(),
            vec!["queued:svc:ops::媒体-heavy".to_string()],
            "exactly the one run that waited names its lane, exactly once"
        );
    }

    #[test]
    fn a_wide_lane_is_still_granted_by_priority_then_arrival_order() {
        // AC C: with a parallelism-2 lane held by two runs, a `high` that arrived LAST
        // takes the next free slot, and the two `low`s then go in arrival order. Each
        // waiter is demonstrably behind the previous one, each holder is released one at
        // a time, and every granted waiter keeps its guard until the end — so each
        // assertion below observes a single grant rather than a cascade.
        let slot = QueueSlot::with_parallelism("heavy", 2);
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
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 0);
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
            slot.set_parallelism(1);
            settle_or_cut(&stop, || lock(&order).len() == 1);
            assert_eq!(*lock(&order), vec!["high-first"]);
            // A second: the later `high` still outranks both waiting `low`s.
            slot.set_parallelism(2);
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
    fn narrowing_a_live_lane_never_cuts_a_running_run() {
        // AC D: a lane narrowed from 3 to 1 under three in-flight runs runs all three to
        // their own end and admits nothing new until it has drained past the new width.
        // The rule lives in the slot — `is_next`'s `held < capacity` — so `held` simply
        // exceeds `capacity` for as long as the guards are out.
        let slot = QueueSlot::with_parallelism("heavy", 3);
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

            slot.set_parallelism(1);
            assert_eq!(slot.held(), 3, "narrowing cut an in-flight run");
            assert_eq!(slot.parallelism(), 1);

            // One run ends. The lane is still over its new width, so the waiter stays
            // parked — given several poll slices to prove it, not a single re-check.
            stage.store(1, Ordering::SeqCst);
            wait_until(|| slot.held() == 2);
            thread::sleep(STOP_POLL * 2);
            assert_eq!(
                granted.load(Ordering::SeqCst),
                0,
                "a narrowed lane admitted"
            );
            assert_eq!(queued(&slot), 1, "the waiter left the line");

            // The rest end; the lane drains under its new width and the waiter goes in.
            stage.store(3, Ordering::SeqCst);
            wait_until(|| granted.load(Ordering::SeqCst) == 1);
        });
        // Sorted: the last two are freed together, so which records first is the OS's
        // business. That all three recorded is the claim.
        let mut ended = lock(&finished).clone();
        ended.sort_unstable();
        assert_eq!(
            ended,
            vec![0, 1, 2],
            "a narrowed lane must run every in-flight run to its own end"
        );
    }

    #[test]
    fn pausing_a_live_lane_never_cuts_a_running_run_and_admits_nothing_after() {
        // `set_parallelism(0)` is the narrowing above taken to its limit. Its first
        // half is the same claim — the three in-flight guards run to their own end — but
        // its second is the one a mere narrow cannot show: after the lane has drained
        // **all the way to `held == 0`** the waiter is STILL parked, because there is no
        // width left for it to fit in. That is what "nothing new is admitted after it
        // drops" means, and it is the difference between a pause and a narrow.
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 3);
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
            // The waiter arrives BEFORE the pause, so it is a run that was already in
            // the line when the operator held the lane — the case the pause is for.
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

            slot.set_parallelism(0);
            assert_eq!(slot.held(), 3, "pausing cut an in-flight run");
            assert_eq!(slot.parallelism(), 0);
            thread::sleep(STOP_POLL * 2);
            assert_eq!(queued(&slot), 1, "the paused lane released its waiter");
            assert_eq!(granted.load(Ordering::SeqCst), 0, "a paused lane admitted");

            // Every holder ends of its own accord, and the lane drains to empty.
            stage.store(3, Ordering::SeqCst);
            wait_until(|| slot.held() == 0);
            thread::sleep(STOP_POLL * 2);
            assert_eq!(
                granted.load(Ordering::SeqCst),
                0,
                "a drained but still-paused lane admitted"
            );
            assert_eq!(queued(&slot), 1, "the waiter left the line");

            // Widening is the only thing that releases it — also how the scope joins.
            slot.set_parallelism(1);
            wait_until(|| granted.load(Ordering::SeqCst) == 1);
        });
        let mut ended = lock(&finished).clone();
        ended.sort_unstable();
        assert_eq!(
            ended,
            vec![0, 1, 2],
            "a paused lane must run every in-flight run to its own end"
        );
    }

    #[test]
    fn widening_a_lane_wakes_its_waiter_without_a_poll_slice() {
        // AC D′: the widen's own `notify_all` is what makes the waiting run start now.
        // Without it every sample pays a full `STOP_POLL` (50 ms) before the waiter
        // re-checks, so the gate is on the **minimum** of several samples — a mean would
        // be satisfied by a lucky wake, and a single sample by nothing at all.
        //
        // Run from **both** starting widths: `1` with the lane held (today's narrow case)
        // and `0` with nothing held at all (a paused lane). The second is the one an
        // operator unpausing by reload takes, and it must be just as immediate — nothing
        // about the wake path is capacity-aware.
        for start in [1, 0] {
            let mut best = Duration::from_secs(60);
            for _ in 0..5 {
                let slot = QueueSlot::with_parallelism("heavy", start);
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
                    slot.set_parallelism(2);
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
        // AC E′: the forge shape — a claim-bearing beat holding the lane above its poll
        // and running through the decorator beneath it on the same thread — on a lane
        // several threads hold at once. The carve-out now asks the holder SET, so a
        // second holder beside this thread cannot make the re-entry look like a waiter.
        let slot = QueueSlot::with_parallelism("heavy", 3);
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
    fn no_lifecycle_body_touches_a_wide_lane_either() {
        // AC F: the carve-out at both widths. Empty or not, a lifecycle body runs the
        // moment the service thread reaches it — on a **full** lane of one and of three
        // alike, taking no ticket. The holders are other threads, which is load-bearing:
        // a hold taken here would make `run_body` a re-entry and pass with the carve-out
        // gone. They give up after a bounded grace, so a regression reds on the elapsed
        // assertion instead of deadlocking the suite.
        for parallelism in [1, 3] {
            let slot = QueueSlot::with_parallelism("ops::媒体-heavy", parallelism);
            let inner = Arc::new(Recorder::new());
            let runs = Arc::clone(&inner.runs);
            let runner = QueuedRunner::new(
                inner as Arc<_>,
                Lane::from(Arc::clone(&slot)),
                ReportHandle::noop(),
            );
            let release = Arc::new(AtomicUsize::new(0));
            thread::scope(|scope| {
                for _ in 0..parallelism {
                    let slot = Arc::clone(&slot);
                    let release = Arc::clone(&release);
                    scope.spawn(move || {
                        let _held = slot.hold();
                        park_until(|| release.load(Ordering::SeqCst) > 0);
                    });
                }
                wait_until(|| slot.held() == parallelism);
                let started = Instant::now();
                for body in [Body::default(), a_body()] {
                    assert!(matches!(runner.run_body(&base(), &body), Signal::Proceed));
                    assert_eq!(
                        queued(&slot),
                        0,
                        "a lifecycle body took a ticket at parallelism {parallelism}"
                    );
                }
                assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "a lifecycle body waited on a full lane of {parallelism}"
                );
                release.store(1, Ordering::SeqCst);
            });
            // Both reached the inner runner, so neither was skipped rather than un-gated.
            assert_eq!(
                *lock(&runs),
                vec!["empty".to_string(), "body".to_string()],
                "parallelism {parallelism}"
            );
        }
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

    #[test]
    fn apply_parallelism_writes_every_declared_lane() {
        // AC H's registry half: the declared width is written onto every lane named by
        // the config — minting the slot when the name has none — so a reload that DROPS
        // the key puts that lane back to 1. A lane no longer declared at all keeps
        // whatever it had; nothing references it any more.
        let registry = QueueRegistry::new();
        let live = registry.slot("heavy");
        let orphan = registry.slot("retired");
        assert_eq!(live.parallelism(), 1, "a bare mint is a lane of one");

        registry.apply_parallelism(&[declared("heavy", 3), declared("ops::媒体-gpu", 2)]);
        assert_eq!(live.parallelism(), 3);
        assert!(
            Arc::ptr_eq(&live, &registry.slot("heavy")),
            "the lane was re-minted rather than retuned"
        );
        // A declared lane with no slot yet is minted at its declared width, not at 1.
        assert_eq!(registry.slot("ops::媒体-gpu").parallelism(), 2);

        // The reload that drops the key: `heavy` goes back to one, and the lane the
        // config no longer mentions is left alone.
        registry.apply_parallelism(&[declared("heavy", 1)]);
        assert_eq!(live.parallelism(), 1);
        assert_eq!(orphan.parallelism(), 1);

        // A declared `0` rides the same path with no special case: the reload that pauses
        // a lane is the reload that widens one, and so is the reload that releases it.
        registry.apply_parallelism(&[declared("heavy", 0)]);
        assert_eq!(live.parallelism(), 0, "a declared pause was clamped away");
        registry.apply_parallelism(&[declared("heavy", 2)]);
        assert_eq!(live.parallelism(), 2);
        // …including onto a lane the registry mints for the first time already paused.
        registry.apply_parallelism(&[declared("ops::媒体-cold", 0)]);
        assert_eq!(registry.slot("ops::媒体-cold").parallelism(), 0);
    }

    #[test]
    fn apply_parallelism_records_the_declared_lanes() {
        // `daemon.reset_capacity` restores from this list, so it must be the config that
        // is live now: each apply replaces it whole, and a lane a reload drops is gone.
        let registry = QueueRegistry::new();
        assert!(
            registry.declared().is_empty(),
            "nothing is declared before an apply"
        );

        registry.apply_parallelism(&[declared("heavy", 3), declared("ops::媒体-gpu", 2)]);
        let widths = |registry: &QueueRegistry| -> Vec<(String, usize)> {
            registry
                .declared()
                .into_iter()
                .map(|q| (q.name, q.parallelism))
                .collect()
        };
        assert_eq!(
            widths(&registry),
            [("heavy".to_string(), 3), ("ops::媒体-gpu".to_string(), 2)]
        );

        registry.apply_parallelism(&[declared("heavy", 1)]);
        assert_eq!(widths(&registry), [("heavy".to_string(), 1)]);
    }

    #[test]
    fn a_declared_zero_is_written_verbatim_and_pauses_the_lane() {
        // The inverse of the floor this slot used to hold: `0` is a width the operator
        // declares, and it means **paused**. Both write paths take it verbatim — the mint
        // and the set — and a paused lane grants to nobody, which `hold` (a pre-flipped
        // stop, so it never parks) reports by panicking rather than by hanging.
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 0);
        assert_eq!(slot.parallelism(), 0);
        let held = std::panic::catch_unwind(|| drop(slot.hold()));
        assert!(
            held.is_err(),
            "a paused lane grants nothing, not even to `hold`"
        );

        // …and the set path is the same, from a lane that was wide.
        let live = QueueSlot::with_parallelism("ops::媒体-heavy", 3);
        live.set_parallelism(0);
        assert_eq!(live.parallelism(), 0);
        assert_eq!(
            live.held(),
            0,
            "pausing a free lane leaves it free, not held"
        );

        // A bare `queue NAME` names no width, so its slot still mints **1**: a default of
        // 0 would be a pause nobody asked for.
        assert_eq!(QueueSlot::new("ops::媒体-heavy").parallelism(), 1);
    }

    #[test]
    fn existing_finds_a_minted_lane_and_never_conjures_one() {
        // The refusal seam: a front-end asked to widen a lane no service declares must be
        // able to tell "there is no such lane" from "there is one, at 1" — which `slot()`
        // cannot, because asking it the question creates the lane.
        let registry = QueueRegistry::new();
        assert!(registry.existing("ops::媒体-gpu").is_none());
        // …and the miss left nothing behind: a second look is still a miss.
        assert!(registry.existing("ops::媒体-gpu").is_none());

        registry.apply_parallelism(&[declared("ops::媒体-gpu", 3)]);
        let found = registry
            .existing("ops::媒体-gpu")
            .expect("the declared lane is minted");
        assert_eq!(found.parallelism(), 3);
        // The same slot, not a copy: a widen through one handle is visible through the other.
        found.set_parallelism(2);
        assert_eq!(registry.slot("ops::媒体-gpu").parallelism(), 2);
        // A near-miss on the resolved name is still a miss — the registry keys on the exact
        // canonical string, so no prefix or unqualified spelling sneaks in.
        assert!(registry.existing("媒体-gpu").is_none());
        assert!(registry.existing("ops::媒体-gp").is_none());
    }

    #[test]
    fn a_slots_debug_reports_how_full_it_is() {
        let slot = QueueSlot::with_parallelism("ops::媒体-heavy", 3);
        let held = slot.hold();
        let printed = format!("{slot:?}");
        assert!(printed.contains("held: 1"), "{printed}");
        assert!(printed.contains("parallelism: 3"), "{printed}");
        drop(held);
        assert!(format!("{slot:?}").contains("held: 0"));
    }
}
