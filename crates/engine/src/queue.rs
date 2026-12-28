//! The named cross-service mutual-exclusion lane (`queue NAME`): the slot, the
//! process-wide registry sharing one slot per name, and the [`StepsRunner`] decorator
//! that runs a service's runs through it.
//!
//! A lane is `capacity` runs wide (1 by default). A run that comes due on a full lane
//! waits, announced as [`Reporter::queue_waiting`](crate::report::Reporter::queue_waiting).
//! Each taker waits at a [`Place`]: a [`QueuePriority`] and a weight. A freed slot goes to the
//! highest level waiting, and within a level the lane is shared by weight through stride
//! scheduling: each member has a pass, the waiter with the lowest pass wins, ties by arrival,
//! and a grant adds [`STRIDE`]` / weight` to the winner's pass. A member that joins the line is
//! lifted to its level's floor, the pass the level's last grant was made at, so time away banks
//! no turns. Nothing is preempted, a free lane is taken at any level, and the level is strict
//! with no ageing. `init`/`cleanup` never take the lane: a service parked on `init` has not
//! armed, and a `Restart` would hang for a lane-mate's run.
//!
//! A claim-bearing (unit-driven) trigger acquires before it polls, because its beat does
//! irreversible remote work, and announces its wait as
//! [`Reporter::queue_waiting_to_poll`](crate::report::Reporter::queue_waiting_to_poll),
//! since it has claimed nothing yet. A poll that claims nothing gives its turn back
//! ([`QueueGuard::give_back`]), so an empty check spends none of the member's share. The
//! [`QueuedRunner`] beneath it re-acquires on the same thread, which is why [`QueueSlot`] is
//! re-entrant per owning thread, and a re-entry counts nothing. The waiting line is bounded
//! by structure: each service has at most one run waiting, so a paused lane banks one run per
//! member. The lane is process-local.
//!
//! Every taker counts alike: a run on a member service, a claim-bearing poll and a
//! `with queue(…)` block each hold a place or wait for one. [`QueueRegistry::readings`] is
//! the one census of the declared lanes the daemon's clients read.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Debug;
use std::num::NonZeroU32;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

use afkd_lang::QueuePriority;
use serde::{Deserialize, Serialize};

use crate::clock::Clock;
use crate::context::RunContext;
use crate::report::ReportHandle;
use crate::run::InFlightHold;
use crate::signal::Signal;
use crate::step::{Body, RunFacts, StepsRunner};
use crate::sync::{lock, StopToken, STOP_POLL};
use crate::trace::{NodeKind, NodeStatus};

/// What one grant adds to the pass of a member at weight 1; a member at weight `w` adds
/// `STRIDE / w`, rounded up. Large, so rounding shifts a member's share by far less than one
/// grant in a cycle.
pub const STRIDE: u64 = 1 << 32;

/// Where a taker waits on a lane: its level, then its share of the lane within the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// The level; a higher one always goes first.
    pub priority: QueuePriority,
    /// The share within the level: a member at weight 3 gets three grants to every one of a
    /// member at weight 1, while both keep waiting.
    pub weight: NonZeroU32,
}

impl Place {
    /// The place at `priority` with `weight`.
    #[must_use]
    pub const fn new(priority: QueuePriority, weight: NonZeroU32) -> Self {
        Self { priority, weight }
    }

    /// What one grant at this place adds to its member's pass.
    fn stride(self) -> u64 {
        STRIDE.div_ceil(u64::from(self.weight.get()))
    }
}

#[cfg(any(test, feature = "testutil"))]
impl Default for Place {
    /// The place a bare `queue NAME` takes: `normal`, weight 1, for a test.
    fn default() -> Self {
        Self::new(QueuePriority::Normal, NonZeroU32::MIN)
    }
}

/// One lane: a counted mutual-exclusion slot, `capacity` holders wide, with a waiting line
/// granted by level, then by pass, then by arrival rather than OS wake order.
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
    /// Each member's pass: how much of the lane it has had, in strides. A member is never
    /// removed, so a service that comes back starts from its level's floor, not from zero.
    passes: HashMap<String, u64>,
    /// Per level, indexed by [`level`], the pass the level's last grant was made at. A member
    /// that joins below its level's floor is lifted to it.
    floors: [u64; 3],
}

/// One caller parked on the lane.
#[derive(Clone, Debug)]
struct Waiter {
    /// The monotonic arrival ticket: the tie-break between equal passes and the removal id.
    ticket: u64,
    /// The member whose pass the caller waits on and spends.
    member: String,
    /// The level and weight the caller waits at.
    place: Place,
    /// What joining the line lifted the member's pass by, given back with the grant's stride
    /// by [`QueueGuard::give_back`].
    lift: u64,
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
                passes: HashMap::new(),
                floors: [0; 3],
            }),
            woken: Condvar::new(),
        })
    }

    /// The lane's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// [`acquire_notifying`](Self::acquire_notifying) announcing nothing, for a test.
    #[cfg(any(test, feature = "testutil"))]
    pub fn acquire(&self, member: &str, place: Place, stop: &StopToken) -> Option<QueueGuard<'_>> {
        self.acquire_notifying(member, place, stop, || {})
    }

    /// Takes the lane for `member` at `place`, abandoning the wait if `stop` flips first:
    /// `Some(guard)` once this caller is the best waiter on a free lane, `None` when the stop
    /// won. Calls `on_wait` once if this caller actually has to wait, so a wait is never
    /// silent.
    ///
    /// The wait parks in [`STOP_POLL`] slices, so a drain is never held up by a queue. The
    /// stop cuts the wait, not the acquire: a free lane is taken even under a flipped token,
    /// so an uncontended queued run behaves exactly like an unqueued one.
    ///
    /// The decision to wait is taken under the slot lock, so a caller that waits always
    /// notifies; `on_wait` runs with the lock dropped, so a lane freed in that gap may narrate
    /// a wait of microseconds. A free lane and a re-entrant acquire notify nothing.
    pub fn acquire_notifying(
        &self,
        member: &str,
        place: Place,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<QueueGuard<'_>> {
        let state = lock(&self.state);
        let me = std::thread::current().id();
        if state.holders.contains(&me) {
            return Some(QueueGuard::reentrant());
        }
        let spent = self.wait_for_grant(
            state,
            member,
            place,
            stop,
            StopToken::is_stopped,
            on_wait,
            me,
        )?;
        Some(QueueGuard::held(self, me, member, spent))
    }

    /// [`acquire_notifying`](Self::acquire_notifying) for a wait inside a run that has begun:
    /// a drain does not cut it, only a cancel of `stop` does.
    ///
    /// A run a drain leaves to finish keeps its place in the line, so it takes the lane when
    /// its turn comes, as any run does. `None` only when `stop` was cancelled, an abandon, a
    /// second interrupt, a `parallel` fail-fast. A re-entrant acquire is granted at once, as in
    /// `acquire_notifying`.
    pub fn acquire_until_cancelled(
        &self,
        member: &str,
        place: Place,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<QueueGuard<'_>> {
        let state = lock(&self.state);
        let me = std::thread::current().id();
        if state.holders.contains(&me) {
            return Some(QueueGuard::reentrant());
        }
        let spent = self.wait_for_grant(
            state,
            member,
            place,
            stop,
            StopToken::is_cancelled,
            on_wait,
            me,
        )?;
        Some(QueueGuard::held(self, me, member, spent))
    }

    /// Waits in the line at `place` for `member` until the lane grants a slot to `owner`, and
    /// returns what the grant spent, or `None` when `cut` read true of `stop` first. `state`
    /// is the slot's lock, taken by the caller, which has checked that `owner` holds nothing.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per fact a wait in the line is made with"
    )]
    fn wait_for_grant<'a>(
        &'a self,
        mut state: MutexGuard<'a, SlotState>,
        member: &str,
        place: Place,
        stop: &StopToken,
        cut: fn(&StopToken) -> bool,
        on_wait: impl FnOnce(),
        owner: ThreadId,
    ) -> Option<u64> {
        let ticket = take_ticket(&mut state, member, place);
        let mut notify = Some(on_wait);
        loop {
            if is_next(&state, ticket) {
                let spent = grant(&mut state, ticket, owner);
                // Past capacity 1 a grant can leave a slot free with waiters parked as not
                // best and nothing to wake them; wake the line so the cascade runs at once.
                let cascade = state.held < state.capacity && !state.waiting.is_empty();
                drop(state);
                if cascade {
                    self.woken.notify_all();
                }
                return Some(spent);
            }
            if cut(stop) {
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
    #[cfg(any(test, feature = "testutil"))]
    pub fn hold(&self) -> QueueGuard<'_> {
        let stop = StopToken::new();
        stop.stop();
        match self.acquire("", Place::default(), &stop) {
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
    #[cfg(any(test, feature = "testutil"))]
    pub fn waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    /// The pass of `member`, or `None` before it first joins the line, so a test can assert
    /// how much of the lane a member has had. Nothing in production reads it.
    #[cfg(any(test, feature = "testutil"))]
    pub fn pass(&self, member: &str) -> Option<u64> {
        lock(&self.state).passes.get(member).copied()
    }

    /// How many runs may hold this lane at once.
    pub fn capacity(&self) -> usize {
        lock(&self.state).capacity
    }

    /// How many guards are out; may exceed [`capacity`](Self::capacity) while a narrowing
    /// drains.
    #[cfg(any(test, feature = "testutil"))]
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
    ///
    /// Does nothing when `thread` no longer holds a place, which is the case for a guard whose
    /// place a [`HeldPlace`] gave back and could not take again, so the place is never
    /// released twice.
    fn release(&self, thread: ThreadId) {
        {
            let mut state = lock(&self.state);
            if state.holders.remove(&thread) {
                state.held -= 1;
            }
        }
        self.woken.notify_all();
    }

    /// Takes `spent` back off `member`'s pass; called from [`QueueGuard::give_back`] only.
    fn refund(&self, member: &str, spent: u64) {
        if let Some(pass) = lock(&self.state).passes.get_mut(member) {
            *pass = pass.saturating_sub(spent);
        }
    }
}

impl Debug for QueueSlot {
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

/// The index of `priority` in [`SlotState::floors`].
fn level(priority: QueuePriority) -> usize {
    priority as usize
}

/// Takes the next ticket and joins the back of the line at `place`, first lifting `member`'s
/// pass to its level's floor, or creating it there.
fn take_ticket(state: &mut SlotState, member: &str, place: Place) -> u64 {
    let floor = state.floors[level(place.priority)];
    let pass = state.passes.entry(member.to_owned()).or_insert(0);
    let lift = floor.saturating_sub(*pass);
    *pass += lift;
    let ticket = state.next_ticket;
    state.next_ticket += 1;
    state.waiting.push_back(Waiter {
        ticket,
        member: member.to_owned(),
        place,
        lift,
    });
    ticket
}

/// The ticket the lane would go to next: the highest level, then the lowest pass, then the
/// earliest ticket. `max_by_key` keeps the last maximum, so the pass and ticket halves are
/// reversed.
fn best_ticket(state: &SlotState) -> Option<u64> {
    state
        .waiting
        .iter()
        .max_by_key(|w| {
            let pass = state.passes.get(&w.member).copied().unwrap_or_default();
            (w.place.priority, Reverse(pass), Reverse(w.ticket))
        })
        .map(|w| w.ticket)
}

/// Whether `ticket` may take a slot now. While `held` exceeds a lowered `capacity` this
/// admits nobody.
fn is_next(state: &SlotState, ticket: u64) -> bool {
    state.held < state.capacity && best_ticket(state) == Some(ticket)
}

/// Hands a slot to `thread`: removes the winning ticket by id, raises its level's floor to its
/// member's pass and adds the stride. Returns what this acquire spent, the lift and the
/// stride.
fn grant(state: &mut SlotState, ticket: u64, thread: ThreadId) -> u64 {
    state.held += 1;
    state.holders.insert(thread);
    let Some(waiter) = state
        .waiting
        .iter()
        .position(|w| w.ticket == ticket)
        .and_then(|at| state.waiting.remove(at))
    else {
        return 0;
    };
    let stride = waiter.place.stride();
    let pass = state.passes.entry(waiter.member).or_insert(0);
    let floor = &mut state.floors[level(waiter.place.priority)];
    *floor = (*floor).max(*pass);
    *pass = pass.saturating_add(stride);
    waiter.lift.saturating_add(stride)
}

/// One held slot, released on drop.
#[derive(Debug)]
pub struct QueueGuard<'a> {
    /// What the guard holds, or `None` for a re-entrant guard, which owns nothing.
    slot: Option<Held<'a>>,
}

/// The slot a [`QueueGuard`] was granted, and what the grant cost its member.
#[derive(Debug)]
struct Held<'a> {
    slot: &'a QueueSlot,
    /// The thread the slot was granted to. It rides here so a guard that crosses threads still
    /// releases its own entry and stays `Send`.
    thread: ThreadId,
    /// The member whose pass the grant spent.
    member: String,
    /// What the grant added to the member's pass and has not given back.
    spent: u64,
}

impl<'a> QueueGuard<'a> {
    /// The guard for `thread`, which just won a slot on `slot` for `member` at a cost of
    /// `spent`.
    fn held(slot: &'a QueueSlot, thread: ThreadId, member: &str, spent: u64) -> Self {
        Self {
            slot: Some(Held {
                slot,
                thread,
                member: member.to_owned(),
                spent,
            }),
        }
    }

    /// The no-op guard for a thread that already holds the lane.
    fn reentrant() -> Self {
        Self { slot: None }
    }

    /// Gives this grant's turn back: takes what the acquire added to its member's pass back
    /// off it, so a claim-bearing poll that claimed nothing spends none of the member's share.
    /// The slot stays held until the drop. A no-op on a re-entrant guard, which spent nothing,
    /// and on a guard already given back.
    pub fn give_back(&mut self) {
        if let Some(held) = &mut self.slot {
            let spent = std::mem::take(&mut held.spent);
            if spent > 0 {
                held.slot.refund(&held.member, spent);
            }
        }
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if let Some(held) = &self.slot {
            held.slot.release(held.thread);
        }
    }
}

/// A place a run holds on a lane, as a handle the interpreter can give back for an
/// `unqueue` block and take again after it, while the guard that holds it stays on the stack
/// of whoever took it. Cloning shares the handle and its count of open blocks.
///
/// The place belongs to the thread that took it ([`HeldPlace::new`] runs on that thread), so
/// a retake from another thread, a tool call's, grants the slot to that owner again, and the
/// guard's drop releases it as it would have.
///
/// A retake is cut only by a cancel of the stop of the scope that took the place, the run's
/// own, never by a drain of it nor by the stop of the thread that asks: a tool call that is
/// cancelled, or whose agent ended, still waits until the owner holds the place again, so the
/// run never goes on without it.
#[derive(Clone, Debug)]
pub struct HeldPlace {
    /// The lane's name.
    name: String,
    /// How the place is given back and taken again: on this process's own slot, or through a
    /// port to the process that holds it.
    steps: Arc<dyn PlaceSteps>,
}

/// How a [`HeldPlace`] steps aside for an `unqueue` block and back, which the form of the
/// place decides: the local one works the slot it was granted on, a remote one asks the
/// process that holds the slot.
pub trait PlaceSteps: Send + Sync + Debug {
    /// Opens an `unqueue` block: gives the place back when it is the first one open.
    fn step_aside(&self);

    /// Closes an `unqueue` block: when it is the last one open, waits until the place is held
    /// again, calling `on_wait` once if it has to wait. `false` only when a cancel of the
    /// place's own stop cut the wait, in which case the place is not held.
    fn step_back(&self, on_wait: &mut dyn FnMut()) -> bool;
}

/// The place a run holds on a slot of this process: [`PlaceSteps`] over the slot itself.
#[derive(Debug)]
struct LocalPlace {
    slot: Arc<QueueSlot>,
    member: String,
    place: Place,
    /// The thread the guard was granted to.
    owner: ThreadId,
    /// The stop of the scope the place was taken in, the only one whose cancel cuts a retake.
    stop: StopToken,
    /// How many `unqueue` blocks are open on this place. Held across a retake, so a block
    /// that opens meanwhile waits for it rather than giving back a place not yet held.
    aside: Arc<Mutex<usize>>,
}

impl PlaceSteps for LocalPlace {
    fn step_aside(&self) {
        let mut open = lock(&self.aside);
        *open += 1;
        if *open == 1 {
            self.slot.release(self.owner);
        }
    }

    fn step_back(&self, on_wait: &mut dyn FnMut()) -> bool {
        let mut open = lock(&self.aside);
        *open = open.saturating_sub(1);
        if *open > 0 {
            return true;
        }
        let state = lock(&self.slot.state);
        if state.holders.contains(&self.owner) {
            return true;
        }
        let back = self
            .slot
            .wait_for_grant(
                state,
                &self.member,
                self.place,
                &self.stop,
                StopToken::is_cancelled,
                on_wait,
                self.owner,
            )
            .is_some();
        if !back {
            self.stop.stop();
        }
        back
    }
}

impl HeldPlace {
    /// `member`'s place at `place` on `slot`, held by the calling thread, whose retake is cut
    /// by `stop` alone. A retake that is cut cancels `stop`, so it must be the run's own
    /// child of the scope's token, which the run then also runs under: never a token that
    /// others share, a drain winds those down and never cancels them.
    pub fn new(
        slot: Arc<QueueSlot>,
        member: impl Into<String>,
        place: Place,
        stop: StopToken,
    ) -> Self {
        Self {
            name: slot.name().to_owned(),
            steps: Arc::new(LocalPlace {
                slot,
                member: member.into(),
                place,
                owner: std::thread::current().id(),
                stop,
                aside: Arc::new(Mutex::new(0)),
            }),
        }
    }

    /// A place on the lane `name` that `steps` gives back and takes again, as a place held by
    /// another process is.
    pub fn ported(name: impl Into<String>, steps: Arc<dyn PlaceSteps>) -> Self {
        Self {
            name: name.into(),
            steps,
        }
    }

    /// The lane's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Opens an `unqueue` block: gives the place back when it is the first one open, which
    /// lets the next waiter go.
    pub fn step_aside(&self) {
        self.steps.step_aside();
    }

    /// Closes an `unqueue` block: when it is the last one open, waits in the line at the
    /// place's own level, member and weight until the owner holds the place again, calling
    /// `on_wait` once if it has to wait. Returns `false` only when a cancel of the place's own
    /// stop cut the wait, in which case the place is not held; a drain of it waits on. The
    /// stop is already cancelled then, so a run whose tool call lost the place ends at its
    /// next statement and does not go on without it.
    pub fn step_back(&self, on_wait: impl FnOnce()) -> bool {
        let mut on_wait = Some(on_wait);
        self.steps.step_back(&mut || {
            if let Some(on_wait) = on_wait.take() {
                on_wait();
            }
        })
    }
}

/// One service's place on a lane: the shared slot, the member whose pass it spends and the
/// [`Place`] it waits at, so no seam can carry the slot without the place. Cloning shares the
/// slot.
#[derive(Clone, Debug)]
pub struct Lane {
    slot: Arc<QueueSlot>,
    member: String,
    place: Place,
}

impl Lane {
    /// `member`'s place on `slot` at `place`.
    pub fn new(slot: Arc<QueueSlot>, member: impl Into<String>, place: Place) -> Self {
        Self {
            slot,
            member: member.into(),
            place,
        }
    }

    /// The shared slot, the identity two lane-mates have in common.
    #[must_use]
    pub fn slot(&self) -> &Arc<QueueSlot> {
        &self.slot
    }

    /// The member whose pass this service's grants spend; a service's copies share one.
    #[must_use]
    pub fn member(&self) -> &str {
        &self.member
    }

    /// The level and weight this service waits at.
    #[must_use]
    pub fn place(&self) -> Place {
        self.place
    }

    /// The lane's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.slot.name()
    }

    /// Takes the lane at this service's own place, announcing a real wait.
    pub fn acquire_notifying(
        &self,
        stop: &StopToken,
        on_wait: impl FnOnce(),
    ) -> Option<QueueGuard<'_>> {
        self.slot
            .acquire_notifying(&self.member, self.place, stop, on_wait)
    }
}

#[cfg(any(test, feature = "testutil"))]
impl From<Arc<QueueSlot>> for Lane {
    /// A place on `slot` for the unnamed member at the default place, for a test.
    fn from(slot: Arc<QueueSlot>) -> Self {
        Self::new(slot, "", Place::default())
    }
}

/// Runs `take`, a wait for a place on `lane`, which calls the function it is given once if
/// it has to wait: a `QueueWait` node under the context's node and the wait announced to
/// the reporter until `take` returns. The node closes `Killed` when `take` gives `None`,
/// a stop that cut the wait, and `Ok` otherwise, its span read off `clock`. Gives what
/// `take` gave.
pub fn wait_for_lane<T>(
    lane: &str,
    ctx: &RunContext,
    clock: &dyn Clock,
    take: impl FnOnce(&dyn Fn()) -> Option<T>,
) -> Option<T> {
    let wait = Cell::new(None);
    let announce = || {
        let id = ctx.trace.opened(
            ctx.trace_node,
            NodeKind::QueueWait,
            lane.to_owned(),
            String::new(),
        );
        ctx.report.run_queue_waiting(lane);
        wait.set(Some((id, clock.now())));
    };
    let taken = take(&announce);
    if let Some((id, started)) = wait.get() {
        let status = match taken {
            Some(_) => NodeStatus::Ok,
            None => NodeStatus::Killed,
        };
        let waited = clock.now().saturating_duration_since(started);
        ctx.trace.closed(
            id,
            status,
            waited.as_millis() as u64,
            None,
            None,
            None,
            None,
        );
        ctx.report.run_queue_entered();
    }
    taken
}

/// Where a `with queue(…)` block takes its place on a lane and `afkd.get_capacity` reads a
/// lane's capacity: the daemon's own [`QueueRegistry`], or a stand-in that reaches it.
pub trait LaneHost: Sync + Debug {
    /// Takes `member`'s place at `place` on the lane `lane`, waiting through
    /// [`wait_for_lane`] on `ctx`'s node and stop, and runs `body` with the place held, which
    /// is given back when `body` returns, however it ends. The guard that holds it never
    /// leaves the host. `retake_stop` is what cuts a retake of the place `body` is given, as
    /// [`HeldPlace::new`] takes it. `None` when a cancel cut the wait, `body` not run; a drain
    /// leaves the run to finish and does not cut it.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per fact a place on a lane is taken with"
    )]
    fn hold(
        &self,
        lane: &str,
        member: &str,
        place: Place,
        retake_stop: StopToken,
        ctx: &RunContext,
        clock: &dyn Clock,
        body: Box<dyn FnOnce(HeldPlace) -> Signal + '_>,
    ) -> Option<Signal>;

    /// The capacity of the lane `lane`, or `None` for one never minted.
    fn capacity(&self, lane: &str) -> Option<usize>;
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
        self.apply_capacity_where(queues, |_| true);
    }

    /// [`apply_capacity`](Self::apply_capacity) that writes the declared capacity back only onto
    /// the lanes whose name `reassert` accepts: every one of `queues` is still declared, and a
    /// missing lane is still minted at its declared capacity, but a live lane `reassert` refuses
    /// keeps the capacity it has, an operator's runtime `+` included.
    pub fn apply_capacity_where(
        &self,
        queues: &[afkd_lang::Queue],
        reassert: impl Fn(&str) -> bool,
    ) {
        *lock(&self.declared) = queues.to_vec();
        // The slots are collected under the registry lock and retuned with it dropped:
        // `set_capacity` notifies waiters.
        let slots: Vec<(Arc<QueueSlot>, usize)> = {
            let mut map = lock(&self.slots);
            queues
                .iter()
                .filter_map(|q| {
                    let minted = !map.contains_key(&q.name);
                    let slot = map
                        .entry(q.name.clone())
                        .or_insert_with(|| QueueSlot::with_capacity(&q.name, q.capacity));
                    (minted || reassert(&q.name)).then(|| (Arc::clone(slot), q.capacity))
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
}

impl LaneHost for QueueRegistry {
    fn hold(
        &self,
        lane: &str,
        member: &str,
        place: Place,
        retake_stop: StopToken,
        ctx: &RunContext,
        clock: &dyn Clock,
        body: Box<dyn FnOnce(HeldPlace) -> Signal + '_>,
    ) -> Option<Signal> {
        let slot = self.slot(lane);
        let guard = wait_for_lane(lane, ctx, clock, |announce| {
            slot.acquire_until_cancelled(member, place, &ctx.stop, announce)
        })?;
        // Taken by this thread, which the guard is held on.
        let held = HeldPlace::new(Arc::clone(&slot), member, place, retake_stop);
        let signal = body(held);
        // Held to here, so the place is given back however `body` ended.
        drop(guard);
        Some(signal)
    }

    fn capacity(&self, lane: &str) -> Option<usize> {
        self.existing(lane).map(|slot| QueueSlot::capacity(&slot))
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

impl Debug for QueuedRunner {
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
    fn acquire(&self, base: &RunContext) -> Option<QueueGuard<'_>> {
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

    fn run_once_settled(&self, base: &RunContext, parks: &dyn Fn(&RunFacts) -> bool) -> RunFacts {
        match self.acquire(base) {
            None => RunFacts::none(),
            Some(_guard) => self.inner.run_once_settled(base, parks),
        }
    }

    fn run_body(&self, base: &RunContext, body: &Body) -> Signal {
        // The lane serializes jobs, not the brackets around them: gating `init` parks a
        // service un-armed behind a lane-mate's run, and gating `cleanup` makes a
        // `Restart` hang for it.
        self.inner.run_body(base, body)
    }

    fn run_hook(&self, base: &RunContext, body: &Body) -> Signal {
        // Inside the failed run's own lane place, which its bracket still holds, so it
        // never takes the lane a second time.
        self.inner.run_hook(base, body)
    }

    fn hold(&self) -> Option<InFlightHold> {
        self.inner.hold()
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
    use crate::testutil::{FakeClock, RecordingReporter, RecordingRunner, ScriptRunner};

    #[test]
    fn a_place_round_trips_through_serde_json() {
        let place = Place::new(QueuePriority::High, NonZeroU32::new(3).unwrap());
        let text = serde_json::to_string(&place).unwrap();
        assert_eq!(serde_json::from_str::<Place>(&text).unwrap(), place);
    }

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

    /// The place at `priority`, weight 1.
    fn at(priority: QueuePriority) -> Place {
        Place::new(priority, NonZeroU32::MIN)
    }

    /// The place at `priority` with `weight`.
    fn weighted(priority: QueuePriority, weight: u32) -> Place {
        Place::new(
            priority,
            NonZeroU32::new(weight).expect("a weight of 1 or more"),
        )
    }

    /// A guard on `slot` granted to a thread of its own, so an acquire on the calling thread
    /// waits for it rather than re-entering.
    fn held_elsewhere(slot: &QueueSlot) -> QueueGuard<'_> {
        thread::scope(|scope| {
            scope
                .spawn(|| slot.hold())
                .join()
                .expect("the holder took the free lane")
        })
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
                            .acquire("", Place::default(), &stop)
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
                slot.acquire("", at(priority), &live).is_some(),
                "{priority:?} could not take an idle lane"
            );
            assert_eq!(queued(&slot), 0, "{priority:?} left a ticket behind");

            let flipped = StopToken::new();
            flipped.stop();
            let fresh = QueueSlot::new("heavy");
            assert!(
                fresh.acquire("", at(priority), &flipped).is_some(),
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
                    if slot.acquire("", at(QueuePriority::Low), &cut).is_some() {
                        served.store(1, Ordering::SeqCst);
                    }
                });
            }
            wait_until(|| queued(&slot) == 1);
            let abandoning = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                scope.spawn(move || slot.acquire("", at(QueuePriority::High), &stop).is_none())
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
                scope.spawn(move || slot.acquire("", Place::default(), &stop).is_none())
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
                        .acquire("", Place::default(), &StopToken::new())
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
    fn an_in_run_acquire_waits_through_a_drain_and_is_cut_by_a_cancel_alone() {
        let slot = QueueSlot::new("heavy");
        let held = slot.hold();
        let run = StopToken::new();
        run.wind_down();
        thread::scope(|scope| {
            let draining = {
                let slot = Arc::clone(&slot);
                let run = run.clone();
                scope.spawn(move || {
                    slot.acquire_until_cancelled("", Place::default(), &run, || {})
                        .is_some()
                })
            };
            wait_until(|| queued(&slot) == 1);
            // Several polls under a wound-down token: the wait is still in the line.
            thread::sleep(STOP_POLL * 4);
            assert_eq!(queued(&slot), 1, "a drain cut the in-run wait");
            drop(held);
            assert!(
                draining.join().unwrap(),
                "the drained run never took its place"
            );
        });
        assert_eq!(slot.held(), 0);

        // A cancel cuts a waiter at once and leaves nothing in the line.
        let held = slot.hold();
        let cancelled = StopToken::new();
        thread::scope(|scope| {
            let cut = {
                let slot = Arc::clone(&slot);
                let cancelled = cancelled.clone();
                scope.spawn(move || {
                    slot.acquire_until_cancelled("", Place::default(), &cancelled, || {})
                        .is_none()
                })
            };
            wait_until(|| queued(&slot) == 1);
            cancelled.stop();
            assert!(cut.join().unwrap(), "a cancel did not cut the wait");
        });
        assert_eq!(slot.waiting(), 0, "the cut waiter stayed in the line");
        drop(held);
        assert_eq!(slot.held(), 0);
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
            .acquire_notifying("", Place::default(), &stop, notice())
            .expect("a free lane");
        // …and neither does a re-entry on the holder's own thread.
        drop(slot.acquire_notifying("", Place::default(), &stop, notice()));
        assert_eq!(notices.load(Ordering::SeqCst), 0, "an unwaited lane spoke");
        thread::scope(|scope| {
            let waiter = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                let notice = notice();
                scope.spawn(move || {
                    slot.acquire_notifying("", Place::default(), &stop, notice)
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
                    slot.acquire_notifying("", Place::default(), &stop, notice)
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
                Lane::new(Arc::clone(&slot), "svc", at(priority)),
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
                    if let Some(_guard) = waiter.acquire("", at(priority), &stop) {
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
                    if let Some(_guard) = waiter.acquire("", at(priority), &stop) {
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
                            .acquire("", Place::default(), &StopToken::new())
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
                            .acquire("", Place::default(), &StopToken::new())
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
                                .acquire("", Place::default(), &StopToken::new())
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
                        .acquire("", Place::default(), &StopToken::new())
                        .expect("a free lane");
                    to_main.send(guard).expect("the main thread is listening");
                    from_main.recv().expect("the main thread answers");
                    // This thread is the one a stale holder entry would strand: a
                    // re-entrant guard owns nothing, so `held` would stay 0.
                    let _guard = lane
                        .acquire("", Place::default(), &StopToken::new())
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
                .acquire("", Place::default(), &StopToken::new())
                .expect("a free slot on a lane of three");
            assert_eq!(slot.held(), 2, "the outer acquire took a second slot");
            // The re-entry asks for a DIFFERENT level, which is as irrelevant on a wide
            // lane as on a narrow one: the no-op guard is keyed on the owning thread.
            let inner = slot
                .acquire("", at(QueuePriority::High), &StopToken::new())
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

    // --- the share within a level -------------------------------------------

    #[test]
    fn two_members_at_99_and_1_that_keep_waiting_share_the_lane_99_to_1() {
        // Two threads per member, and each holder lets go only once the three other threads
        // are parked, so both members are in line at every grant: the share is the lane's
        // choice, never the OS's wake order. The first 200 grants are two whole cycles.
        const GRANTS: usize = 200;
        let slot = QueueSlot::new("ops.媒体-heavy");
        let grants = Arc::new(Mutex::new(Vec::new()));
        let stop = StopToken::new();
        let held = slot.hold();
        thread::scope(|scope| {
            for (member, weight) in [("heavy", 99), ("light", 1), ("heavy", 99), ("light", 1)] {
                let slot = Arc::clone(&slot);
                let grants = Arc::clone(&grants);
                let stop = stop.clone();
                scope.spawn(move || {
                    let place = weighted(QueuePriority::Normal, weight);
                    while let Some(_guard) = slot.acquire(member, place, &stop) {
                        let done = {
                            let mut grants = lock(&grants);
                            if grants.len() < GRANTS {
                                grants.push(member);
                            }
                            grants.len() >= GRANTS
                        };
                        if done || stop.is_stopped() {
                            break;
                        }
                        park_until(|| {
                            slot.waiting() == 3
                                || lock(&grants).len() >= GRANTS
                                || stop.is_stopped()
                        });
                    }
                });
            }
            wait_until(|| queued(&slot) == 4);
            drop(held);
            let deadline = Instant::now() + Duration::from_secs(60);
            while lock(&grants).len() < GRANTS && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            stop.stop();
        });
        let grants = lock(&grants);
        let count = |member: &str| grants.iter().filter(|m| **m == member).count();
        assert_eq!(grants.len(), GRANTS, "the lane stopped granting");
        assert_eq!(
            (count("heavy"), count("light")),
            (198, 2),
            "weights 99 and 1 share 99 to 1: {grants:?}"
        );
    }

    #[test]
    fn a_higher_level_goes_before_any_weight() {
        // A `normal` member at the largest weight joins first, and its pass stays far below
        // the `high` member's, which spends a whole stride a grant. The level still decides:
        // the `high` member takes three grants in a row while the `normal` one waits in line.
        let slot = QueueSlot::new("heavy");
        let order = Arc::new(Mutex::new(Vec::new()));
        let stop = StopToken::new();
        let held = slot.hold();
        thread::scope(|scope| {
            {
                let slot = Arc::clone(&slot);
                let order = Arc::clone(&order);
                let stop = stop.clone();
                scope.spawn(move || {
                    let place = weighted(QueuePriority::Normal, 1000);
                    if let Some(_guard) = slot.acquire("bulk", place, &stop) {
                        lock(&order).push("bulk");
                    }
                });
            }
            wait_until(|| queued(&slot) == 1);
            for _ in 0..2 {
                let slot = Arc::clone(&slot);
                let order = Arc::clone(&order);
                let stop = stop.clone();
                scope.spawn(move || {
                    while let Some(_guard) = slot.acquire("urgent", at(QueuePriority::High), &stop)
                    {
                        let mut order_now = lock(&order);
                        if order_now.iter().filter(|m| **m == "urgent").count() == 3 {
                            break;
                        }
                        order_now.push("urgent");
                        drop(order_now);
                        // Let go only once the other `high` thread and `bulk` are in line.
                        park_until(|| queued(&slot) == 2 || stop.is_stopped());
                    }
                });
            }
            wait_until(|| queued(&slot) == 3);
            drop(held);
            settle_or_cut(&stop, || lock(&order).len() == 4);
        });
        assert_eq!(
            *lock(&order),
            ["urgent", "urgent", "urgent", "bulk"],
            "a weight outranked a level"
        );
    }

    #[test]
    fn a_given_back_turn_leaves_the_pass_where_it_was() {
        let slot = QueueSlot::new("ops.媒体-heavy");
        let stop = StopToken::new();
        let member = "ops.develop";
        assert_eq!(
            slot.pass(member),
            None,
            "a member has no pass before it joins"
        );
        drop(
            slot.acquire(member, Place::default(), &stop)
                .expect("a free lane"),
        );
        assert_eq!(
            slot.pass(member),
            Some(STRIDE),
            "a kept turn spends a stride"
        );

        let mut guard = slot
            .acquire(member, Place::default(), &stop)
            .expect("a free lane");
        assert_eq!(slot.pass(member), Some(2 * STRIDE));
        // A re-entry on the holder's thread spends nothing, so it has nothing to give back.
        let mut inner = slot
            .acquire(member, Place::default(), &stop)
            .expect("a re-entry is granted at once");
        inner.give_back();
        drop(inner);
        assert_eq!(slot.pass(member), Some(2 * STRIDE), "a re-entry counted");
        guard.give_back();
        assert_eq!(
            slot.pass(member),
            Some(STRIDE),
            "the turn was not given back"
        );
        guard.give_back();
        assert_eq!(
            slot.pass(member),
            Some(STRIDE),
            "a second give-back took more"
        );
        assert_eq!(slot.held(), 1, "giving the turn back let go of the lane");
        drop(guard);
        assert_eq!(slot.held(), 0);

        // A wait the stop cuts is granted nothing and spends nothing.
        let elsewhere = held_elsewhere(&slot);
        let flipped = StopToken::new();
        flipped.stop();
        assert!(slot.acquire(member, Place::default(), &flipped).is_none());
        assert_eq!(slot.pass(member), Some(STRIDE), "a cut wait spent a turn");
        drop(elsewhere);

        // At weight 4 a turn is a quarter of a stride, and giving it back takes just that off.
        let mut quarter = slot
            .acquire(member, weighted(QueuePriority::Normal, 4), &stop)
            .expect("a free lane");
        assert_eq!(slot.pass(member), Some(STRIDE + STRIDE / 4));
        quarter.give_back();
        assert_eq!(slot.pass(member), Some(STRIDE));
    }

    #[test]
    fn a_member_back_after_time_away_is_lifted_to_the_level_floor() {
        // `busy` has the lane to itself five times. `away`, joining only now, starts from the
        // pass the level's last grant was made at, not from 0, so its absence banks it no run
        // of five turns.
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        for _ in 0..5 {
            drop(
                slot.acquire("busy", Place::default(), &stop)
                    .expect("a free lane"),
            );
        }
        assert_eq!(slot.pass("busy"), Some(5 * STRIDE));
        let held = held_elsewhere(&slot);
        let flipped = StopToken::new();
        flipped.stop();
        assert!(slot.acquire("away", Place::default(), &flipped).is_none());
        assert_eq!(
            slot.pass("away"),
            Some(4 * STRIDE),
            "not lifted to the floor"
        );
        // The floor is the level's own: `normal` grants lift nobody who joins at `high`.
        assert!(slot
            .acquire("urgent", at(QueuePriority::High), &flipped)
            .is_none());
        assert_eq!(
            slot.pass("urgent"),
            Some(0),
            "lifted by another level's floor"
        );
        drop(held);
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
                scope.spawn(move || heavy.acquire("", Place::default(), &stop).is_some())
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

    #[test]
    fn a_partial_apply_records_every_lane_and_retunes_only_those_asked() {
        // A joined daemon's save in `develop` reads `ops` not again: `ops`'s lanes stay
        // declared, so the census and `reset_capacity` still see them, but an operator's `+`
        // on one stands.
        let registry = QueueRegistry::new();
        registry.apply_capacity(&[declared("develop/heavy", 1), declared("ops/重い", 1)]);
        for name in ["develop/heavy", "ops/重い"] {
            registry.slot(name).set_capacity(3);
        }
        registry.apply_capacity_where(
            &[
                declared("develop/heavy", 1),
                declared("ops/重い", 1),
                declared("develop/gpu", 2),
            ],
            |name| name.starts_with("develop/"),
        );
        let capacity = |name: &str| registry.existing(name).map(|slot| slot.capacity());
        assert_eq!(
            capacity("develop/heavy"),
            Some(1),
            "an asked lane is put back"
        );
        assert_eq!(
            capacity("ops/重い"),
            Some(3),
            "a lane not asked was retuned"
        );
        assert_eq!(
            capacity("develop/gpu"),
            Some(2),
            "a new lane is minted at its declared capacity"
        );
        let names: Vec<String> = registry.declared().into_iter().map(|q| q.name).collect();
        assert_eq!(names, ["develop/heavy", "ops/重い", "develop/gpu"]);
        let reading = |name: &str, capacity| LaneReading {
            name: name.to_owned(),
            capacity,
            held: 0,
            waiting: 0,
        };
        assert_eq!(
            registry.readings(),
            [
                reading("develop/gpu", 2),
                reading("develop/heavy", 1),
                reading("ops/重い", 3)
            ],
            "every lane is in the census, the one not asked at its live capacity"
        );

        // A lane not minted yet is minted at its declared capacity, asked or not.
        registry.apply_capacity_where(&[declared("ops/fresh", 4)], |_| false);
        assert_eq!(capacity("ops/fresh"), Some(4));
    }

    /// A place taken by the calling thread, with the guard that holds it, whose retake is cut
    /// by `stop`. The place is the member `m`'s, which the lane has not seen, so its pass
    /// shows what a retake spent.
    fn held_here<'a>(slot: &'a Arc<QueueSlot>, stop: &StopToken) -> (HeldPlace, QueueGuard<'a>) {
        let guard = slot.hold();
        (
            HeldPlace::new(Arc::clone(slot), "m", Place::default(), stop.clone()),
            guard,
        )
    }

    #[test]
    fn a_step_aside_lets_a_waiter_in() {
        let slot = QueueSlot::new("heavy");
        let (place, guard) = held_here(&slot, &StopToken::new());
        thread::scope(|scope| {
            let waiter = {
                let slot = Arc::clone(&slot);
                scope.spawn(move || {
                    slot.acquire("w", Place::default(), &StopToken::new())
                        .is_some()
                })
            };
            wait_until(|| queued(&slot) == 1);
            place.step_aside();
            assert!(waiter.join().unwrap(), "the waiter never got the place");
        });
        assert_eq!(slot.held(), 0);
        drop(guard);
        assert_eq!(slot.held(), 0, "the guard released a place it gave back");
    }

    #[test]
    fn a_step_back_from_another_thread_regains_the_place_for_the_owner() {
        let slot = QueueSlot::new("heavy");
        let (place, guard) = held_here(&slot, &StopToken::new());
        place.step_aside();
        assert_eq!(slot.held(), 0);
        thread::scope(|scope| {
            let back = scope.spawn(|| place.step_back(|| {}));
            assert!(back.join().unwrap(), "the free lane was not retaken");
        });
        assert_eq!(slot.held(), 1, "the place is not held again");
        assert_eq!(slot.pass("m"), Some(STRIDE), "the retake is at the member");
        drop(guard);
        assert_eq!(slot.held(), 0, "the original guard left the place held");
    }

    #[test]
    fn a_step_back_cut_by_a_stop_leaves_nothing_held_and_no_underflow() {
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        let (place, guard) = held_here(&slot, &stop);
        place.step_aside();
        let other = held_elsewhere(&slot);
        thread::scope(|scope| {
            let back = scope.spawn(|| place.step_back(|| {}));
            wait_until(|| queued(&slot) == 1);
            stop.stop();
            assert!(!back.join().unwrap(), "a stopped retake took the place");
        });
        assert_eq!(queued(&slot), 0);
        drop(other);
        assert_eq!(slot.held(), 0);
        drop(guard);
        assert_eq!(slot.held(), 0, "the guard released a place it never retook");
    }

    /// A retake asked from another thread is cut by the place's own stop and by nothing else:
    /// the asking thread's stop, a tool call's, cannot be the place's, and a cut retake
    /// cancels the place's stop so the run does not go on without the place.
    #[test]
    fn a_step_back_is_cut_by_the_places_stop_alone_and_cancels_it() {
        let slot = QueueSlot::new("heavy");
        let run = StopToken::new();
        let (place, guard) = held_here(&slot, &run);
        place.step_aside();
        let other = held_elsewhere(&slot);
        // The stop of the thread that asks: flipped, and not the place's.
        let call = run.child();
        thread::scope(|scope| {
            let back = scope.spawn(|| place.step_back(|| {}));
            wait_until(|| queued(&slot) == 1);
            call.stop();
            // Still waiting on the lane after the call's stop, with the place not held.
            thread::sleep(STOP_POLL * 3);
            assert_eq!(queued(&slot), 1, "the call's stop cut the retake");
            assert!(!run.is_stopped());
            drop(other);
            assert!(back.join().unwrap(), "the freed lane was not retaken");
        });
        assert_eq!(slot.held(), 1);
        drop(guard);
        assert_eq!(slot.held(), 0);

        // A drain of the place's stop leaves the retake waiting for the place: the run is left
        // to finish, so it gets its place back once the lane frees.
        let run = StopToken::new();
        let (place, guard) = held_here(&slot, &run);
        place.step_aside();
        let other = held_elsewhere(&slot);
        thread::scope(|scope| {
            let back = scope.spawn(|| place.step_back(|| {}));
            wait_until(|| queued(&slot) == 1);
            run.wind_down();
            thread::sleep(STOP_POLL * 3);
            assert_eq!(queued(&slot), 1, "a drain cut the retake");
            assert!(!run.is_cancelled());
            drop(other);
            assert!(back.join().unwrap(), "the freed lane was not retaken");
        });
        assert!(!run.is_cancelled(), "a drain was taken for a cancel");
        assert_eq!(slot.held(), 1);
        drop(guard);
        assert_eq!(slot.held(), 0);

        // Cut by a cancel of the place's stop, the retake gives up and the stop stays cancelled.
        let run = StopToken::new();
        let (place, guard) = held_here(&slot, &run);
        place.step_aside();
        let other = held_elsewhere(&slot);
        thread::scope(|scope| {
            let back = scope.spawn(|| place.step_back(|| {}));
            wait_until(|| queued(&slot) == 1);
            run.stop();
            assert!(!back.join().unwrap(), "a cancelled retake took the place");
        });
        assert!(run.is_cancelled(), "a lost place left the run going on");
        assert_eq!(queued(&slot), 0);
        drop(other);
        drop(guard);
        assert_eq!(slot.held(), 0);
    }

    #[test]
    fn nested_step_asides_give_back_and_retake_once() {
        let slot = QueueSlot::new("heavy");
        let (place, guard) = held_here(&slot, &StopToken::new());
        place.step_aside();
        place.step_aside();
        assert_eq!(slot.held(), 0);
        assert!(place.step_back(|| {}));
        assert_eq!(slot.held(), 0, "the inner end retook the place");
        assert!(place.step_back(|| {}));
        assert_eq!(slot.held(), 1, "the last end did not retake the place");
        drop(guard);
        assert_eq!(slot.held(), 0);
    }

    /// A place that records what it is asked and answers a retake as it was told to.
    #[derive(Debug)]
    struct RecordingSteps {
        calls: Mutex<Vec<&'static str>>,
        back: bool,
        /// How many times the stand-in calls the wait announcement it was given.
        announces: usize,
    }

    impl PlaceSteps for RecordingSteps {
        fn step_aside(&self) {
            lock(&self.calls).push("aside");
        }

        fn step_back(&self, on_wait: &mut dyn FnMut()) -> bool {
            lock(&self.calls).push("back");
            for _ in 0..self.announces {
                on_wait();
            }
            self.back
        }
    }

    #[test]
    fn a_ported_place_forwards_its_steps_and_their_result() {
        for back in [true, false] {
            let steps = Arc::new(RecordingSteps {
                calls: Mutex::new(Vec::new()),
                back,
                announces: 2,
            });
            let place =
                HeldPlace::ported("ops/重い-lane", Arc::clone(&steps) as Arc<dyn PlaceSteps>);
            assert_eq!(place.name(), "ops/重い-lane");
            place.step_aside();
            let announced = Cell::new(0);
            let got = place.step_back(|| announced.set(announced.get() + 1));
            assert_eq!(got, back);
            // The announcement is a `FnOnce`: taken once however often the form calls it.
            assert_eq!(announced.get(), 1);
            // A clone steps the same place.
            place.clone().step_aside();
            assert_eq!(*lock(&steps.calls), ["aside", "back", "aside"]);
        }
    }

    #[test]
    fn a_registry_holds_a_place_for_its_body_and_reads_a_minted_lanes_capacity() {
        let registry = QueueRegistry::new();
        let ctx = base();
        let clock = FakeClock::new([]);
        let host: &dyn LaneHost = &*registry;
        assert_eq!(host.capacity("ops/重い-lane"), None, "an unminted lane");
        let seen = Cell::new(None);
        let got = host.hold(
            "ops/重い-lane",
            "svc",
            Place::default(),
            ctx.stop.child(),
            &ctx,
            &clock,
            Box::new(|held| {
                let slot = registry
                    .existing("ops/重い-lane")
                    .expect("the lane is minted");
                seen.set(Some((held.name().to_owned(), slot.held())));
                Signal::Proceed
            }),
        );
        assert_eq!(got, Some(Signal::Proceed));
        assert_eq!(seen.take(), Some(("ops/重い-lane".to_owned(), 1)));
        let slot = registry.existing("ops/重い-lane").unwrap();
        assert_eq!(slot.held(), 0, "the place was not freed after the body");
        assert_eq!(host.capacity("ops/重い-lane"), Some(1));
        registry.apply_capacity(&[declared("ops/重い-lane", 3)]);
        assert_eq!(host.capacity("ops/重い-lane"), Some(3));
    }
}
