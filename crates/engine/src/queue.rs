//! The named cross-service mutual-exclusion lane (`queue NAME`): the FIFO slot
//! itself, the process-wide registry that shares one slot per name, and the
//! [`StepsRunner`] decorator that runs a service's bodies through it.
//!
//! A queue's parallelism is always **1**. Everything a joined service does — `init`,
//! every fire of `run`, `cleanup` — holds the lane for its whole extent, so no two
//! services on one queue ever overlap in any of it. A body that comes due while the
//! lane is held **waits** its turn (FIFO) and runs when the holder finishes.
//!
//! Nothing is ever dropped and no waiter limit is needed, because the depth is
//! structural: a service is one thread with a synchronous drive loop and a single
//! coalescing pending slot ([`crate::fire`]), so it can have at most **one** thing
//! waiting on the lane and the line never grows past *(services naming it) − 1*. The
//! FIFO ticket exists only to make the order fair, not to bound it.
//!
//! The lane is **process-local**: an in-memory `Arc`, not a file lock, so two daemons
//! on one host share nothing.
//!
//! Shaped on [`crate::active_runs`]: a small, self-contained primitive plus the one
//! decorator that uses it, both unit-tested here.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

use afkd_config::Step;

use crate::context::RunContext;
use crate::signal::Signal;
use crate::step::{RunFacts, StepsRunner};
use crate::sync::{lock, StopToken, STOP_POLL};

/// One lane: a mutual-exclusion slot of parallelism 1 with a FIFO waiting line.
///
/// Waiters take a ticket on arrival and win only as the **head** of the line, so the
/// lane is granted in arrival order rather than to whoever the OS happens to wake.
pub struct QueueSlot {
    /// The lane's resolved name, carried for the fire breadcrumb only — never a
    /// lookup key (the registry owns the name → slot mapping).
    name: String,
    state: Mutex<SlotState>,
    woken: Condvar,
}

#[derive(Default)]
struct SlotState {
    /// Whether a guard is currently out.
    held: bool,
    /// The next ticket to hand out; monotonic for the lifetime of the slot.
    next_ticket: u64,
    /// The live tickets, in arrival order. A ticket is removed when it wins the lane
    /// **or** when its waiter abandons the wait on a flipped stop — an abandoned
    /// ticket left at the head would wedge everyone behind it.
    waiting: VecDeque<u64>,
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

    /// The lane's name — the breadcrumb a queued fire announces.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Take the lane, **abandoning the wait** if `stop` flips first: `Some(guard)` once
    /// this caller is the head of a free lane, `None` when the stop won.
    ///
    /// This is the **fire** entry. The wait parks in [`STOP_POLL`] slices and re-checks
    /// the token on each wake, so a `q`/SIGINT drains a daemon whose services are all
    /// blocked on one queue within the normal grace.
    ///
    /// It is the **wait** the stop cuts, not the acquire: a free lane is taken even
    /// under an already-flipped token, so a queued service's uncontended fire behaves
    /// exactly like an unqueued one and the decorator adds no second reason to skip a
    /// fire the drive loop already decided to run.
    pub fn acquire(&self, stop: &StopToken) -> Option<QueueGuard<'_>> {
        let mut state = lock(&self.state);
        let ticket = take_ticket(&mut state);
        loop {
            if is_head(&state, ticket) {
                state.held = true;
                state.waiting.pop_front();
                return Some(QueueGuard { slot: self });
            }
            if stop.is_stopped() {
                // Drop this ticket and wake the line: the next waiter is now the head,
                // and nothing else will ever pop this one.
                state.waiting.retain(|t| *t != ticket);
                self.woken.notify_all();
                return None;
            }
            let (next, _timeout) = self
                .woken
                .wait_timeout(state, STOP_POLL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }

    /// Take the lane, waiting **unconditionally** for the holder to release it.
    ///
    /// This is the **lifecycle** (`init`/`cleanup`) entry, and it cannot be stop-aware:
    /// on every drain and every control `Stop` the loop's token is already flipped by
    /// the time `cleanup` runs (the supervisor's §6 graceful-drain contract), so a
    /// stop-aware acquire would bail every time and the lane would be inert exactly
    /// where two heavy `cleanup` bodies collide. That adds no new way to hang: the
    /// waiters on a lane are other service threads and each releases when its body
    /// ends, so the queue drains in FIFO order under the flipped token. The only stuck
    /// case is a wedged run that never drops its guard — and a wedged run already parks
    /// the graceful drain forever, backstopped by the second interrupt.
    pub fn acquire_blocking(&self) -> QueueGuard<'_> {
        let mut state = lock(&self.state);
        let ticket = take_ticket(&mut state);
        loop {
            if is_head(&state, ticket) {
                state.held = true;
                state.waiting.pop_front();
                return QueueGuard { slot: self };
            }
            state = self
                .woken
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// How many callers are currently in the waiting line — an observation point for
    /// the tests that need "the other service really *is* blocked on this lane" as a
    /// fact rather than as a sleep. Test-only: nothing in the production path reads it,
    /// and the lane's behaviour must never depend on it.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        lock(&self.state).waiting.len()
    }

    /// Release the lane and wake the line. Called from [`QueueGuard::drop`] only.
    ///
    /// **`notify_all`, never `notify_one`:** one `Condvar` serves every waiter and the
    /// wake condition is *per-ticket* (the head of the line), so a `notify_one` may wake
    /// a non-head waiter, which re-checks, fails, and parks again while the head is
    /// never woken. On [`acquire`](Self::acquire) that self-heals within one
    /// `STOP_POLL` slice; on [`acquire_blocking`](Self::acquire_blocking), whose wait is
    /// unbounded, it is a permanent hang on the one path (`cleanup`) that cannot poll
    /// its way out.
    ///
    /// No test here can red on the difference, and that is the point rather than an
    /// omission: a waiter parks in the same critical section that hands it its ticket,
    /// so park order *equals* ticket order and a FIFO-waking condvar (glibc's) hands
    /// `notify_one` the head anyway. The wrong wake needs a spurious wakeup or a
    /// non-FIFO condvar to shuffle that order — unreproducible on demand, which is
    /// exactly why the correctness may not rest on it. `notify_all` is the same choice
    /// [`crate::sync`]'s stop flip and the test doubles already make.
    fn release(&self) {
        lock(&self.state).held = false;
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

/// Take the next ticket and join the back of the line.
fn take_ticket(state: &mut SlotState) -> u64 {
    let ticket = state.next_ticket;
    state.next_ticket += 1;
    state.waiting.push_back(ticket);
    ticket
}

/// Whether `ticket` may take the lane now: it is at the head of the line and no guard
/// is out.
fn is_head(state: &SlotState, ticket: u64) -> bool {
    !state.held && state.waiting.front() == Some(&ticket)
}

/// The held lane, released on drop.
pub struct QueueGuard<'a> {
    slot: &'a QueueSlot,
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        self.slot.release();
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

/// A [`StepsRunner`] decorator that runs the service's bodies through one
/// [`QueueSlot`].
///
/// Wired **beneath** the `ReportingRunner` (`ReportingRunner { QueuedRunner {
/// ServiceRunner } }`), deliberately: `fire_started` is emitted before the wait, so a
/// waiting service reads `Busy` rather than silently idle, and the wait announces itself
/// through the report handle already stamped on the context. Two costs come with that
/// order and are accepted: the engine-measured fire span *includes* the wait, and a fire
/// whose wait the stop cuts short is still bracketed by `fire_started`/`fire_ok`, so a
/// shutdown can log one fire that never ran.
pub struct QueuedRunner {
    inner: Arc<dyn StepsRunner + Send + Sync>,
    slot: Arc<QueueSlot>,
}

impl QueuedRunner {
    /// Gate `inner`'s every entry on `slot`.
    pub fn new(inner: Arc<dyn StepsRunner + Send + Sync>, slot: Arc<QueueSlot>) -> Self {
        Self { inner, slot }
    }

    /// Announce the lane on the context's report handle. Emitted on the **fire** path
    /// before the acquire, whether or not it ends up waiting: a breadcrumb marks
    /// entering a scope — the same contract `in_worktree`/`in_sandbox` have. A
    /// lifecycle acquire is silent: it runs outside the `fire_started`/`fire_ok`
    /// bracket, so a breadcrumb there would paint a crumb on a row that is not `Busy`.
    fn announce(&self, base: &RunContext) {
        base.report
            .step_entered(&format!("queue {}", self.slot.name()));
    }
}

impl StepsRunner for QueuedRunner {
    fn run_once(&self, base: &RunContext) -> Signal {
        // NOT delegated to `self.run_once_facts` the way `ReportingRunner::run_once`
        // does: `run_once` and `run_once_facts` are distinct **inner** entry points, so
        // funnelling would silently re-route an inner runner's bare-signal fire into its
        // facts entry. (In the wired stack this method is unreachable — the reporter
        // above funnels every fire through `run_once_facts` — so only its test
        // exercises it.)
        self.announce(base);
        match self.slot.acquire(&base.stop) {
            // The stop cut the wait: nothing ran and nothing failed.
            None => Signal::Proceed,
            Some(_guard) => self.inner.run_once(base),
        }
    }

    fn run_once_facts(&self, base: &RunContext) -> RunFacts {
        self.announce(base);
        match self.slot.acquire(&base.stop) {
            None => RunFacts::none(),
            Some(_guard) => self.inner.run_once_facts(base),
        }
    }

    fn run_body(&self, base: &RunContext, body: &[Step]) -> Signal {
        // ADR-0012: an empty `init`/`cleanup` is an immediate success that gates
        // nothing, so it never touches the lane. If it queued, every service on a busy
        // lane would sit un-armed at boot — trigger not yet watching — waiting to run
        // nothing.
        if body.is_empty() {
            return self.inner.run_body(base, body);
        }
        let _guard = self.slot.acquire_blocking();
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

    /// A runner that holds each entry for a beat and increments a shared live-holder
    /// counter that **panics on a second holder**, so an overlap fails loudly however
    /// brief it is. Each entry also records its kind, so the test can assert what ran.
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

        fn hold(&self, tag: &str) -> Signal {
            lock(&self.runs).push(tag.to_string());
            let seen = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            assert_eq!(seen, 1, "two holders were inside the lane at once");
            thread::sleep(Duration::from_millis(5));
            self.live.fetch_sub(1, Ordering::SeqCst);
            Signal::Proceed
        }
    }

    impl StepsRunner for Recorder {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.hold("fire")
        }

        fn run_body(&self, _base: &RunContext, _body: &[Step]) -> Signal {
            self.hold("body")
        }
    }

    /// A bare run context — the shape every fire/lifecycle call is handed.
    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// A non-empty lifecycle body; the decorator only reads `is_empty`.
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

    #[test]
    fn a_free_lane_is_taken_and_released_on_drop() {
        let slot = QueueSlot::new("heavy");
        let stop = StopToken::new();
        {
            let _guard = slot.acquire(&stop).unwrap();
            assert!(lock(&slot.state).held);
        }
        assert!(!lock(&slot.state).held);
        // And it is takeable again.
        drop(slot.acquire(&stop).unwrap());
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
                        let _guard = slot.acquire(&stop).expect("an un-flipped stop");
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
    fn acquire_blocking_serves_every_waiter_under_contention() {
        // Liveness on the **unbounded** path — the `cleanup` acquire, which has no
        // `STOP_POLL` slice to poll itself out of a lost wake. Every waiter must come
        // back, so a wake that never reaches the head of the line hangs here rather
        // than mis-counting, and the harness deadline is the assertion. (It does not
        // red on `notify_one`; see `QueueSlot::release` for why nothing can.)
        let slot = QueueSlot::new("heavy");
        let live = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            for _ in 0..8 {
                let slot = Arc::clone(&slot);
                let live = Arc::clone(&live);
                let done = Arc::clone(&done);
                scope.spawn(move || {
                    for _ in 0..50 {
                        let _guard = slot.acquire_blocking();
                        let seen = live.fetch_add(1, Ordering::SeqCst) + 1;
                        assert_eq!(seen, 1, "two holders were inside the lane at once");
                        thread::sleep(Duration::from_micros(50));
                        live.fetch_sub(1, Ordering::SeqCst);
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(done.load(Ordering::SeqCst), 8, "a waiter never came back");
    }

    #[test]
    fn waiters_acquire_in_arrival_order() {
        let slot = QueueSlot::new("heavy");
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = slot.acquire_blocking();
        thread::scope(|scope| {
            // Each waiter is demonstrably behind the previous one: the next is spawned
            // only once this one has joined the line.
            for id in 0..3 {
                let waiter = Arc::clone(&slot);
                let order = Arc::clone(&order);
                scope.spawn(move || {
                    let _guard = waiter.acquire_blocking();
                    lock(&order).push(id);
                });
                wait_until(|| queued(&slot) == id + 1);
            }
            drop(held);
        });
        assert_eq!(*lock(&order), vec![0, 1, 2]);
    }

    #[test]
    fn acquire_abandons_the_wait_when_the_stop_flips_and_leaves_the_line_usable() {
        let slot = QueueSlot::new("heavy");
        let held = slot.acquire_blocking();
        let stop = StopToken::new();
        let next = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            let abandoning = {
                let slot = Arc::clone(&slot);
                let stop = stop.clone();
                scope.spawn(move || slot.acquire(&stop).is_none())
            };
            // The abandoning waiter is at the head of the line and the second one is
            // behind it, so the second can only ever be served if the abandoned ticket
            // is really removed rather than left wedging the head.
            wait_until(|| queued(&slot) == 1);
            {
                let slot = Arc::clone(&slot);
                let next = Arc::clone(&next);
                scope.spawn(move || {
                    let _guard = slot.acquire_blocking();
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
        assert!(slot.acquire(&stop).is_some());
    }

    #[test]
    fn acquire_blocking_waits_out_a_holder_under_a_flipped_stop() {
        // The `cleanup` contract: on every drain the loop's token is already flipped by
        // the time `cleanup` runs, so where a *fire* abandons a contended wait, the
        // lifecycle acquire must sit it out — otherwise the lane would be inert exactly
        // where two heavy `cleanup` bodies collide.
        let slot = QueueSlot::new("heavy");
        let held = slot.acquire_blocking();
        let stop = StopToken::new();
        stop.stop();
        let ran = Arc::new(AtomicUsize::new(0));
        thread::scope(|scope| {
            // The fire gives up on the contended lane…
            assert!(slot.acquire(&stop).is_none());
            // …while the lifecycle acquire waits for the holder and then runs.
            {
                let slot = Arc::clone(&slot);
                let ran = Arc::clone(&ran);
                scope.spawn(move || {
                    let _guard = slot.acquire_blocking();
                    ran.store(1, Ordering::SeqCst);
                });
            }
            wait_until(|| queued(&slot) == 1);
            assert_eq!(ran.load(Ordering::SeqCst), 0, "it took a held lane");
            drop(held);
        });
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_queued_fire_whose_stop_flips_never_runs_the_body() {
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(Arc::clone(&inner) as Arc<_>, Arc::clone(&slot));
        let held = slot.acquire_blocking();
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
        // `run_once` is unreachable in the wired stack (the reporter above funnels every
        // fire through `run_once_facts`), so this is the only thing exercising it.
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(Arc::clone(&inner) as Arc<_>, Arc::clone(&slot));
        let held = slot.acquire_blocking();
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
    fn an_empty_body_never_touches_the_lane() {
        // ADR-0012: an empty `init`/`cleanup` is an immediate success that gates
        // nothing. The lane is held for the whole call, so a body that queued would
        // never return.
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(Arc::clone(&inner) as Arc<_>, Arc::clone(&slot));
        let _held = slot.acquire_blocking();
        let started = Instant::now();
        assert!(matches!(runner.run_body(&base(), &[]), Signal::Proceed));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the empty body waited on the lane"
        );
    }

    #[test]
    fn a_non_empty_body_waits_for_the_holder() {
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let runner = QueuedRunner::new(inner as Arc<_>, Arc::clone(&slot));
        let held = slot.acquire_blocking();
        let ctx = base();
        let body = a_body();
        thread::scope(|scope| {
            let queued_body = scope.spawn(|| runner.run_body(&ctx, &body));
            wait_until(|| queued(&slot) == 1);
            assert!(
                lock(&runs).is_empty(),
                "the body ran while the lane was held"
            );
            drop(held);
            assert!(matches!(queued_body.join().unwrap(), Signal::Proceed));
        });
        assert_eq!(*lock(&runs), vec!["body".to_string()]);
    }

    #[test]
    fn every_entry_of_one_runner_serializes_against_the_others() {
        // The decorator's three entries share one lane: a facts fire, a lifecycle body
        // and a bare-signal fire driven concurrently never overlap (the recorder's live
        // counter panics if two are ever inside at once).
        let slot = QueueSlot::new("heavy");
        let inner = Arc::new(Recorder::new());
        let runs = Arc::clone(&inner.runs);
        let runner = QueuedRunner::new(inner as Arc<_>, slot);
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
    fn a_fire_announces_the_lane_but_a_lifecycle_body_is_silent() {
        let slot = QueueSlot::new("ops::heavy");
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = QueuedRunner::new(inner as Arc<_>, slot);
        let reporter = RecordingReporter::shared();
        let ctx = base().with_report(ReportHandle::new(
            Arc::clone(&reporter) as Arc<dyn Reporter>,
            "svc",
        ));
        runner.run_once_facts(&ctx);
        runner.run_body(&ctx, &a_body());
        assert_eq!(
            reporter.snapshot(),
            vec!["step:svc:queue ops::heavy".to_string()],
            "the lane breadcrumb is fire-only"
        );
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
