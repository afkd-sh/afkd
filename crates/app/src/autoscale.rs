//! The `instances auto` pool controller (ADR-0047's `auto` amendment): keep one copy
//! idle and warm, grow while every copy is busy, retire a spare that has cooled.
//!
//! One invariant drives everything here:
//!
//! > **one copy is always idle and ready.** The moment none is — *and none is waiting at
//! > a lane's door* — afkd mints another; a copy that has been idle for
//! > [`IDLE_COOL_DOWN`] while another idle copy exists is stopped, and dropped once it is
//! > stopped.
//!
//! The door clause is [`Member::Queued`]'s. A copy parked at a queue's door is proof the
//! **lane** is the bottleneck, not the pool: a minted copy would join the same line one
//! deeper and could not run any sooner, so the pool holds where it is until the lane
//! admits somebody. That makes a narrowed lane a real throttle — `afkd_queue <lane>
//! { parallelism 0 }` stops the pools on it, and widening it starts them again.
//!
//! The service the config expands is the pool's **base** — copy 0, named `<base>.0`
//! from the start (lang-v2 §12.5), never minted and never retired. Everything above it
//! is ephemeral: `<base>.1 … <base>.9`, named through the one [`instance_name`] rule a
//! fixed `instances N` expands with, so a grown pool and a declared one agree name for
//! name. The pool is keyed on copy 0's service name, so every sibling name is minted
//! from the family base that name carries, through [`sibling`] alone.
//!
//! The invariant is a **live** pool's. Stopping the base parks the pool: it mints nothing
//! more, and every ephemeral retires on its own cool-down, the last one included — there
//! is nothing left to keep a spare warm for, and stopping the service has to stop the
//! work.
//!
//! [`Autoscale`] is a [`Reporter`] **decorator**: it wraps the broadcasting observer, so
//! it sees every engine event, forwards each untouched, and folds the ones it cares about
//! into a per-pool table. Growing and retiring then ride the seams that already exist —
//! [`ServiceControl`] into the supervisor, `seed_status`/`drop_status` into the status
//! snapshot, a card frame onto the wire — so a minted copy is indistinguishable
//! downstream from a configured one. The recipe itself comes out of
//! [`crate::build_selected`] — the very body boot and reload build every service
//! through, over the very config they hand it — so it cannot drift from a configured
//! service either.
//!
//! **Where the policy lives**: one pure function, [`decide`], over a snapshot of one
//! pool. Everything above it is plumbing (fold, mint, retire, narrate); everything the
//! card argues about is in there, and that is where the tests point.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use afkd_config::{
    instance_base, instance_name, instance_split, Config, PoolSpec, Service, ENV_INSTANCE,
    MAX_INSTANCES,
};
use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::control::{ControlSender, ServiceControl};
use afkd_engine::queue::QueueRegistry;
use afkd_engine::report::Reporter;
use afkd_engine::sync::StopToken;
use afkd_system::ChildProcessGroups;

use crate::factories::ProviderRegistry;
use crate::headless::{service_state, HeadlessReporter};
use crate::host::SocketHost;
use crate::reconcile::Reconcile;
use crate::{sandbox_registry, DaemonLog, LogFormat};

/// How long a **spare** copy must sit idle before it is retired. Not authorable in v1
/// (`instances auto 10m` is not a spelling): the controller takes its cool-down as a
/// constructor argument so tests drive a short one, and the daemon always passes this.
pub(crate) const IDLE_COOL_DOWN: Duration = Duration::from_secs(600);

/// How often the controller re-decides. Only the cool-down needs a clock at all, so the
/// tick is coarse: a second's latency on a mint is invisible beside a run.
const TICK: Duration = Duration::from_secs(1);

/// How many consecutive mints may crash on `init` before the pool stops minting. The
/// card's edge — "if mints keep crashing, the pool stops trying, loudly" — needs a
/// number; three is enough to ride out a transient and few enough to stop fast. Any mint
/// that reaches `armed` clears the count.
const MINT_CRASH_LIMIT: u32 = 3;

/// How long a committed retire may go unsettled before the pool takes its slot back.
///
/// A `Stop` is cooperative and open-ended: the copy finishes the run it is in, runs its
/// `cleanup`, and only then parks — for an agent service, tens of minutes. So the bound is
/// generous rather than tight. It exists for one failure only: a stop that *never* settles
/// — a wedged `cleanup`, a leaked thread — must not disable this pool's retiring for the
/// rest of the daemon's life. Not authorable, for the same reason [`IDLE_COOL_DOWN`] is
/// not.
const RETIRE_SETTLE_LIMIT: Duration = Duration::from_secs(3600);

/// One pool member's live state, folded from the engine events.
///
/// `Idle` is the only state that counts as **capacity**, and the only one that carries a
/// clock. A poll is deliberately *not* occupation: a claim-bearing poller oscillates
/// idle → checking → idle on every beat, and reading a check as busy would mint a copy
/// on every beat of an idle pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Member {
    /// Armed and unoccupied since this instant — the pool's spare capacity.
    Idle {
        /// When this idle spell began. Refreshed by a real state change (an arm, a
        /// finished run), **never** by a poll: a beat that restarted the clock would
        /// keep a spare poller from ever cooling down.
        since: Instant,
    },
    /// Occupied: a run is running.
    Busy,
    /// Parked at a queue's door, waiting for the lane to admit its run. Neither capacity
    /// nor something to mint against — another copy joins the same line one deeper — and
    /// deliberately clockless: a wait starts no idle spell, and a waiter is never retired
    /// for age. Named for the word the rest of the system already uses on this edge
    /// ([`Reporter::queue_waiting`], the `Queued` badge, `status.queued`).
    Queued,
    /// A `Stop` is in flight — the retire's first half. Not capacity, not retirable
    /// again.
    Retiring,
    /// Its `init` faulted. Never capacity; dropped like a retired copy.
    Crashed,
}

/// The one action a tick may take on one pool. Both are **indices**, resolved to names
/// through [`sibling`] at the seam, so no name is ever spelled twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Mint the copy at this index (always `>= 1`: the base is never minted).
    Spawn(usize),
    /// Stop the copy at this index, to be dropped on its `Stopped` edge (always `>= 1`:
    /// the base is never retired).
    Retire(usize),
}

/// One elastic pool: a base service and the copies grown above it.
#[derive(Debug, Clone)]
struct Pool {
    /// Copy 0's service name (`bosse.0`), and the pool's identity. Not the family base
    /// the copies are named from: that is [`instance_base`] of this, which [`sibling`]
    /// reads.
    base: String,
    /// The live members by index (`0` is the base). A member appears when it **arms**,
    /// so an `autostart false` or operator-parked base parks the pool with no special
    /// case — it mints nothing, and sheds what it has — and disappears when it drops.
    /// A member arms whoever started it, so a copy the reload adopted from an
    /// `instances N → auto` change, or one an operator restarted by hand, is an
    /// ordinary member and drains with the rest when the base parks.
    members: BTreeMap<usize, Member>,
    /// Every index the pool must not mint onto: its members', plus any index whose name
    /// is live but **unowned** — a force-abandoned ex-member whose thread is leaked, or a
    /// copy left running by an `instances N → auto` reload. `Insert` is a documented
    /// no-op on an existing name, so minting onto one of those would silently wedge the
    /// pool.
    taken: BTreeSet<usize>,
    /// The index of the copy being **minted**, if any; cleared on its `armed` edge, or by
    /// a build fault or an `init` crash. Two mints must never overlap: a second one
    /// before the first arms would take a second index for capacity nobody asked for.
    minting: Option<usize>,
    /// The index of the copy being **retired** and the instant that was committed, if any;
    /// cleared when it drops, when an operator force-abandons it, or — the bound that keeps
    /// an unsettled stop from disabling this pool's shrinking forever — when it has been
    /// held past [`RETIRE_SETTLE_LIMIT`]. Kept apart from `minting` deliberately: a drain
    /// is graceful and open-ended, so serialising a mint behind one would pause the pool's
    /// invariant for as long as that copy's run plus `cleanup` takes — see [`decide`].
    retiring: Option<(usize, Instant)>,
    /// Set by a reload whose base changed or left the config: retire every ephemeral,
    /// one at a time, regardless of idleness and cool-down. New mints (once the flag
    /// clears with the last ephemeral) use the new recipe.
    retire_all: bool,
    /// Consecutive mints that crashed on `init`. At [`MINT_CRASH_LIMIT`] the pool stops
    /// minting; any mint that arms clears it.
    mint_crashes: u32,
}

impl Pool {
    /// A fresh pool for `base`, with no members (they appear as they arm).
    fn new(base: String) -> Self {
        Self {
            base,
            members: BTreeMap::new(),
            taken: BTreeSet::new(),
            minting: None,
            retiring: None,
            retire_all: false,
            mint_crashes: 0,
        }
    }

    /// The service name of this pool's copy `index` — the shared naming rule, never a
    /// second `format!`.
    fn name(&self, index: usize) -> String {
        sibling(&self.base, index)
    }

    /// The index of the copy being retired, without the instant it was committed — what
    /// every caller that compares an index against the slot wants.
    fn retiring_index(&self) -> Option<usize> {
        self.retiring.map(|(index, _)| index)
    }

    /// This pool's **ephemerals** (every member above the base), ascending by index.
    fn ephemerals(&self) -> impl Iterator<Item = (usize, &Member)> {
        self.members
            .iter()
            .filter(|(k, _)| **k > 0)
            .map(|(k, m)| (*k, m))
    }
}

/// The service name of copy `index` in the pool whose copy 0 is `copy0` — the **only**
/// place this module mints a name. A pool is keyed on copy 0's name (`bosse.0`), so
/// [`instance_name`] over the key itself would answer `bosse.0.1`; the sibling is named
/// from the family base instead.
///
/// Validate only ever stamps [`PoolSpec::Auto`] on a copy it named `<family>.0`, so the
/// fallback to `copy0` itself is never taken; it keeps the fn total rather than
/// panicking.
fn sibling(copy0: &str, index: usize) -> String {
    instance_name(instance_base(copy0).unwrap_or(copy0), index)
}

/// The index of `name` within the pool whose copy 0 is `base` — `Some(k)` for
/// `<family>.<k>`, copy 0 included, and `None` when the name belongs to another service
/// entirely.
///
/// The inverse of [`sibling`], read through the one [`instance_split`] parser, and the
/// reason a pool never has to be told its members' names: the reservation check
/// (`validate`) guarantees no *other* definition can take a `<family>.<index>` name, so
/// this mapping is unambiguous.
fn instance_index(base: &str, name: &str) -> Option<usize> {
    let family = instance_base(base)?;
    instance_split(name)
        .filter(|(copy_of, _)| *copy_of == family)
        .map(|(_, index)| index)
}

/// **The policy**, whole and pure: what one pool should do this tick, given the moment
/// and the cool-down. Every rule the card argues about is a numbered arm here, in order.
///
/// 1. **One mint and one retire at a time — tracked apart** (`minting`, `retiring`).
///    Not an arm of its own: each gate sits on the arm it guards, so a mint in flight
///    blocks rule 5 and a retire in flight blocks rules 2 and 6. A retire does **not**
///    block a mint. The retiring copy keeps its index in `taken` until it drops, so a
///    concurrent mint takes a different, free index and cannot `Insert` onto a name the
///    supervisor still holds — the hazard `taken` exists for. Serialising the mint behind
///    the drain instead would pause the invariant for as long as that copy's run plus
///    `cleanup` takes, and forever if the stop wedges. Overshoot is accepted and
///    self-correcting: if the drain lands just after the mint the pool briefly holds two
///    spares and the cool-down sheds one, which is the ordinary shrink path. A copy with
///    its stop on the wire is never counted as idle, whatever its last folded edge said —
///    a late `run_ok` must not let a doomed copy pose as the pool's warm spare. The
///    retire slot is **bounded**: a stop unsettled for [`RETIRE_SETTLE_LIMIT`] releases it
///    ([`Autoscale::expire_retire`]), so a copy that never parks cannot disable this
///    pool's shrinking for the rest of the run.
/// 2. A reload-forced drain (`retire_all`) ⇒ retire the next ephemeral, idleness and
///    cool-down ignored — the recipe those copies run no longer exists. Gated on
///    `retiring`. A copy parked at a lane's door counts as stoppable here, or a drain
///    declared while the lane is shut would find nothing to stop, never clear the flag,
///    and answer `None` for the rest of the run. The `Stop` cuts the wait cleanly — the
///    waiter is dropped and the run simply never starts — which is what a forced drain
///    wants.
/// 3. A base that is absent (never armed, or parked/stopped by the operator), retiring or
///    crashed ⇒ **no mint**. The pool is parked: it is out of service, so it grows for
///    nobody. A base at a lane's door is *in service*, not parked — it is waiting to work
///    — so it keeps the pool live, and its warm spare with it. A parked pool still sheds,
///    though — see rule 6. The controller never arms, stops or retires the base itself: an
///    `autostart false` pool stays parked until the operator's `s`, and stopping the base
///    parks the pool rather than dropping it.
/// 4. Too many mints have crashed ⇒ no mint, and terminally so for this pool: at the
///    limit no further mint is issued, so no mint can arm to clear the run. Only a reload
///    that drops and re-creates the pool starts it over. The base keeps running. A *live*
///    pool freezes whole here — capacity it can never mint back must not be shed — but a
///    **parked** one has no capacity to keep, so it drains through rule 6 like any other.
/// 5. **No member idle**, **none at a lane's door**, and room under the ceiling ⇒ mint at
///    the lowest free index. This is the invariant: the pool grows the instant its last
///    spare is taken — unless a copy is already queued, in which case the *lane* is the
///    bottleneck and a minted copy would only join the same line one deeper. Gated on
///    `minting`; a `Retiring` member still counts against the ceiling, so a pool that
///    grows mid-drain stays conservative at [`MAX_INSTANCES`]. Hence the door-shaped
///    bound: on a lane of `N` a pool settles at N running copies plus one waiting — that
///    copy is its next-in-line spare, and no `N+2` is minted behind it — and on a paused
///    lane it never grows at all.
/// 6. **More than one member idle** and the longest-idle *ephemeral* has cooled past
///    `cool_down` ⇒ retire it. "More than one" is what keeps the last spare warm
///    forever, and "ephemeral" is what keeps the base out of it. Gated on `retiring`.
///    A **parked** pool drops the "more than one": the warm spare is kept for a live
///    base to hand work to, and a parked pool has nothing to be warm for, so it sheds
///    every cooled copy down to and including the last — stopping the base stops the
///    work. Still one at a time, still on the clocks: a copy that is `Busy` or `Queued`
///    when its base parks finishes its run — or waits the lane out — and goes when it
///    next reads idle. A `Queued` copy is never *chosen* here: it is not idle, so it holds
///    no clock this rule could read, and nothing retires it for age.
/// 7. Otherwise nothing.
fn decide(pool: &Pool, now: Instant, cool_down: Duration) -> Option<Action> {
    if pool.retire_all {
        if pool.retiring.is_some() {
            return None;
        }
        // The lowest ephemeral that is still stoppable — a copy at a lane's door included,
        // or a drain declared while that lane is shut would never clear its flag; a
        // `Retiring` one is already going and a `Crashed` one drops on its own edge.
        return pool
            .ephemerals()
            .find(|(_, m)| matches!(m, Member::Idle { .. } | Member::Busy | Member::Queued))
            .map(|(k, _)| Action::Retire(k));
    }
    // The base is what puts the pool **in service**: absent, retiring or crashed, the
    // pool is parked, and both gates below are gates on the *mint* alone. A base at a
    // lane's door is in service — waiting to work, not parked — so it keeps the warm spare
    // rule 6 would otherwise shed.
    let base_live = matches!(
        pool.members.get(&0),
        Some(Member::Idle { .. } | Member::Busy | Member::Queued)
    );
    if base_live && pool.mint_crashes >= MINT_CRASH_LIMIT {
        return None;
    }
    let idle: Vec<(usize, Instant)> = pool
        .members
        .iter()
        // The copy whose `Stop` is on the wire is not capacity, whatever its last folded
        // edge said: a trigger that wins a run before the drive loop observes the token
        // folds it back to `Idle`, and counting that as the pool's spare would decline
        // the mint — for as long as the drain takes, and forever if the stop wedges.
        .filter(|(k, _)| Some(**k) != pool.retiring_index())
        .filter_map(|(k, m)| match m {
            Member::Idle { since } => Some((*k, *since)),
            _ => None,
        })
        .collect();
    // A copy at a lane's door proves the *lane* is the bottleneck, not the pool: a minted
    // copy would join the same line behind it, one deeper, and could not run any sooner.
    // So the pool holds where it is until the lane admits somebody. No `retiring_index`
    // filter, unlike `idle` above: the states are exclusive, so a member whose `Stop` is on
    // the wire reads `Retiring` and can never also read `Queued`.
    let queued = pool.members.values().any(|m| matches!(m, Member::Queued));
    if idle.is_empty() {
        if !base_live || queued {
            return None;
        }
        if pool.minting.is_some() {
            return None;
        }
        if pool.members.len() >= MAX_INSTANCES {
            return None;
        }
        // The lowest index not already spoken for — which is not simply
        // `members.len()`: a retired copy frees its index, and an abandoned one does not.
        return (1..MAX_INSTANCES)
            .find(|k| !pool.taken.contains(k))
            .map(Action::Spawn);
    }
    // The warm spare, kept for a live base only: a parked pool sheds its last copy too.
    if base_live && idle.len() <= 1 {
        return None;
    }
    if pool.retiring.is_some() {
        return None;
    }
    idle.into_iter()
        .filter(|(k, _)| *k > 0)
        .min_by_key(|(_, since)| *since)
        .filter(|(_, since)| now.duration_since(*since) >= cool_down)
        .map(|(k, _)| Action::Retire(k))
}

/// Every service name in dashboard order: config order, with each live ephemeral spliced
/// in directly after its base, ascending by index.
///
/// One helper, three callers — the mint's card frame, the retire's, and the reload
/// broadcast — because an ephemeral appears in no config, so any order built from
/// `config.services` alone ranks it last and sweeps the whole pool to the bottom of the
/// dashboard.
fn pool_order(config: &Config, ephemerals: &BTreeMap<String, BTreeSet<usize>>) -> Vec<String> {
    let mut order = Vec::with_capacity(config.services.len());
    for svc in &config.services {
        order.push(svc.name.clone());
        if let Some(indices) = ephemerals.get(&svc.name) {
            order.extend(indices.iter().map(|k| sibling(&svc.name, *k)));
        }
    }
    order
}

/// The build handles retained for the whole run, which a mint builds its copy against:
/// the same chokepoint, active-run registry and queue lanes every configured service
/// holds, so a minted copy shares the daemon's one process group table and its lanes.
///
/// The provider registry rides along for the same reason (ADR-0082): a mint rebuilds one
/// service on a **live** path, so it reuses the registry the boot build already discovered
/// rather than walking `<config dir>/plugins` again inside a scale-up.
struct Retained {
    providers: Arc<ProviderRegistry>,
    process_groups: Arc<ChildProcessGroups>,
    active_runs: Arc<ActiveRuns>,
    queues: Arc<QueueRegistry>,
    format: LogFormat,
}

/// The pool controller: a [`Reporter`] decorator that folds the events it sees into a
/// per-pool table and drives that table on a tick.
pub(crate) struct Autoscale {
    /// A handle to itself, so a minted copy's recipe reports **through the fold** rather
    /// than straight to the broadcast reporter. Built with [`Arc::new_cyclic`]; the
    /// upgrade can fail only during teardown, where abandoning the mint is correct.
    me: Weak<Autoscale>,
    /// The wrapped observer. Every [`Reporter`] method forwards here first, untouched.
    inner: Arc<dyn Reporter>,
    /// The status snapshot half (`afkd status`): a mint seeds an entry, a retire removes
    /// one.
    status: Arc<HeadlessReporter>,
    /// The write side of the supervisor seam.
    control: ControlSender,
    /// The daemon transcript: every spawn, retire and drop is narrated with its reason.
    daemon: Arc<DaemonLog>,
    /// The client host, when a control socket bound: a mint pushes a full card, a retire
    /// pulls it.
    host: Option<Arc<SocketHost>>,
    /// The clock the cool-down is measured on and the tick waits on.
    clock: Arc<dyn Clock + Send + Sync>,
    /// How long a spare idles before it is retired ([`IDLE_COOL_DOWN`] in the daemon).
    cool_down: Duration,
    /// The retained build handles, attached once `build_first` has run.
    build: OnceLock<Retained>,
    /// The config-of-record a mint copies its base out of; swapped on each applied reload.
    config: Mutex<Arc<Config>>,
    /// Every pool, keyed by base name.
    pools: Mutex<BTreeMap<String, Pool>>,
    /// Whether the daemon is draining. Suppresses **both** halves: no decision is taken,
    /// and the drop fold returns early — so `q`/SIGTERM leaves every ephemeral's card in
    /// place and sends no `Remove` into a supervisor that is already joining threads.
    draining: AtomicBool,
}

impl Autoscale {
    /// Wrap `inner` in a controller seeded from `config`'s `instances auto` services.
    ///
    /// Installed unconditionally, pools or not: a reload may *add* an `auto` service, and
    /// a controller that only exists when boot saw one could never grow it. With no pool
    /// the fold is one forwarding call and the tick is one map read.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install(
        inner: Arc<dyn Reporter>,
        status: Arc<HeadlessReporter>,
        control: ControlSender,
        daemon: Arc<DaemonLog>,
        host: Option<Arc<SocketHost>>,
        clock: Arc<dyn Clock + Send + Sync>,
        cool_down: Duration,
        config: Arc<Config>,
    ) -> Arc<Self> {
        let pools = pools_of(&config, &BTreeMap::new());
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            inner,
            status,
            control,
            daemon,
            host,
            clock,
            cool_down,
            build: OnceLock::new(),
            config: Mutex::new(config),
            pools: Mutex::new(pools),
            draining: AtomicBool::new(false),
        })
    }

    /// Hand the controller the run's retained build handles, once `build_first` has minted
    /// them. Idempotent; a mint before this lands is refused (there is nothing to build
    /// against), which cannot happen — the tick thread starts after it.
    pub(crate) fn attach_build(
        &self,
        providers: Arc<ProviderRegistry>,
        process_groups: Arc<ChildProcessGroups>,
        active_runs: Arc<ActiveRuns>,
        queues: Arc<QueueRegistry>,
        format: LogFormat,
    ) {
        let _ = self.build.set(Retained {
            providers,
            process_groups,
            active_runs,
            queues,
            format,
        });
    }

    /// Run the decision loop until `stop` is flipped: one [`decide`] per pool per
    /// [`TICK`], each acted on outside the pool lock.
    pub(crate) fn run_ticks(&self, stop: &StopToken) {
        while self.clock.wait(TICK, stop) == WaitOutcome::Elapsed {
            self.tick();
        }
    }

    /// One pass: decide for each pool and act. The lock is taken only to snapshot a pool
    /// and to record the action — never across a build, a control send, a card frame or a
    /// daemon-log write.
    fn tick(&self) {
        if self.draining.load(Ordering::SeqCst) {
            return;
        }
        let now = self.clock.now();
        let config = self.config();
        let bases: Vec<String> = self.pools().keys().cloned().collect();
        for base in bases {
            // Before the snapshot, so a slot released here is already free when `decide`
            // reads the pool and this very tick can choose a fresh retire.
            self.expire_retire(&base, now);
            let Some(pool) = self.snapshot(&base, &config) else {
                continue;
            };
            match decide(&pool, now, self.cool_down) {
                Some(Action::Spawn(index)) => {
                    {
                        let mut pools = self.pools();
                        let Some(pool) = pools.get_mut(&base) else {
                            continue;
                        };
                        pool.minting = Some(index);
                        pool.taken.insert(index);
                    }
                    self.mint(&base, index);
                }
                Some(Action::Retire(index)) => {
                    let Some((name, reason)) = self.commit_retire(&base, index) else {
                        continue;
                    };
                    self.daemon.service(&name, "retiring", Some(reason));
                    self.control.send(ServiceControl::Stop(name));
                }
                None => {}
            }
        }
    }

    /// Commit a chosen retire **under the pool lock**, re-confirming it first: the fold
    /// may have turned the member `Busy` between this tick's snapshot and this instant,
    /// and a copy that has just taken work must not be stopped for being idle. Answers
    /// the copy's name and the reason to narrate, or `None` when the retire is abandoned
    /// — no slot taken, no `Stop` sent, and the next tick decides afresh.
    ///
    /// A reload-forced drain retires whatever the member is doing, by design (rule 2), so
    /// it is not re-confirmed. The reason is read from the **live** pool rather than the
    /// snapshot, for the same reason the confirm exists: a reload may have landed in
    /// between.
    fn commit_retire(&self, base: &str, index: usize) -> Option<(String, &'static str)> {
        // Read the clock before the lock — nothing under it may touch anything but the
        // pool table — and stamp the slot with it, so [`RETIRE_SETTLE_LIMIT`] is measured
        // from the moment the `Stop` was committed and from nothing else.
        let now = self.clock.now();
        let mut pools = self.pools();
        let pool = pools.get_mut(base)?;
        if !pool.retire_all && !matches!(pool.members.get(&index), Some(Member::Idle { .. })) {
            return None;
        }
        pool.retiring = Some((index, now));
        pool.members.insert(index, Member::Retiring);
        let reason = if pool.retire_all {
            "pool base changed"
        } else {
            "idle past the cool-down"
        };
        Some((pool.name(index), reason))
    }

    /// Take back a retire slot whose `Stop` has not settled within [`RETIRE_SETTLE_LIMIT`],
    /// and say so once — a pool that has quietly stopped shrinking must name the copy it is
    /// waiting on, the treatment [`Self::narrate_give_up`] gives the mint side.
    ///
    /// The wedged copy is left exactly as it is: still `Member::Retiring`, so it is never
    /// counted as capacity and never re-chosen while it drains, and still in `taken`, so no
    /// mint can `Insert` onto a name the supervisor still holds. It drops on its own
    /// `service_paused(true)`/`service_abandoned` edge whenever that arrives, as today —
    /// the pool is simply no longer waiting for it before shedding another spare.
    fn expire_retire(&self, base: &str, now: Instant) {
        let expired = match self.pools().get_mut(base) {
            Some(pool) => take_expired_retire(pool, now),
            None => None,
        };
        if let Some(index) = expired {
            self.daemon.service(
                &sibling(base, index),
                "stop did not settle",
                Some("the pool may retire another copy"),
            );
        }
    }

    /// Snapshot `base`'s pool for this tick's decision, settling the one piece of
    /// bookkeeping a tick owns: a reload-forced drain is **over** once the last ephemeral
    /// is gone, so the flag clears and the pool grows again — this time on the reloaded
    /// recipe. Only while the base is still an `auto` service, though: a pool whose base
    /// left the config has nothing to mint from, so it keeps the flag and stays inert
    /// (`retire_all` with no ephemeral left ⇒ [`decide`] answers `None` forever) rather
    /// than minting against a recipe that no longer exists.
    fn snapshot(&self, base: &str, config: &Config) -> Option<Pool> {
        let survives = config
            .services
            .iter()
            .any(|s| s.name == base && s.pool == Some(PoolSpec::Auto));
        let mut pools = self.pools();
        let pool = pools.get_mut(base)?;
        if pool.retire_all && survives && pool.ephemerals().next().is_none() {
            pool.retire_all = false;
        }
        Some(pool.clone())
    }

    /// Mint copy `index` of `base`: build it through the **one** build path, park it, arm
    /// it, and give it a status entry and a card.
    ///
    /// The recipe is built through [`crate::build_selected`] over the **whole**
    /// config-of-record with this copy spliced into it ([`mint_config`]), selecting the
    /// copy alone: only this copy's own trigger factory runs, so a mint does not
    /// re-register every *other* service's `webhook` id against the shared bind registry
    /// or re-open an `fswatch`'s watches — while every config-wide fact the build reads
    /// still sees the whole daemon. That second half is load-bearing: a copy built
    /// against a config holding only itself cannot tell a **sibling's** parked item
    /// from an abandoned one (the park-owner gate tests the marker against the
    /// service roster), and pads its `[name]` label to its own name rather than the
    /// daemon-wide column.
    fn mint(&self, base: &str, index: usize) {
        let config = self.config();
        let Some(source) = config.services.iter().find(|s| s.name == base) else {
            return self.mint_failed(base, index, "the base left the config");
        };
        let copy = instance_copy(source, index);
        let cfg = mint_config(&config, &copy);
        let Some(build) = self.build.get() else {
            return self.mint_failed(base, index, "the build handles are not attached");
        };
        // The controller hands **itself** as the reporter, so the copy's own events reach
        // the fold — without it a minted copy would never be seen to arm, run or park.
        let Some(me) = self.me.upgrade() else {
            return; // Teardown: abandoning the mint is correct.
        };
        let built = crate::build_selected(
            &build.providers,
            &cfg,
            Some(&copy.name),
            &build.process_groups,
            &build.active_runs,
            &build.queues,
            None,
            Some(me as Arc<dyn Reporter>),
            build.format,
        );
        let recipe = match built.map(|mut v| v.pop()) {
            Ok(Some(recipe)) => recipe,
            Ok(None) => return self.mint_failed(base, index, "the build yielded no service"),
            Err(err) => return self.mint_failed(base, index, &err.to_string()),
        };
        let name = copy.name.clone();
        self.daemon
            .service(&name, "spawned", Some("no idle copy left in the pool"));
        // Exactly what a reload-added service takes: parked with its recipe, then armed —
        // which is what runs its `init`.
        self.control.send(ServiceControl::Insert(Box::new(recipe)));
        self.control.send(ServiceControl::Start {
            name: name.clone(),
            recipe: None,
        });
        self.status.seed_status(&name);
        if let Some(host) = &self.host {
            let registry = sandbox_registry(&cfg.sandboxes);
            host.broadcast_spawned(
                service_state(&cfg, &copy, &registry, &build.providers),
                self.minting_order(&config, base, index),
            );
        }
    }

    /// A mint that never reached a recipe: narrate it, count it, and free the index. The
    /// same accounting a crashed mint takes, so a build fault and an `init` fault both
    /// stop a hopeless pool after [`MINT_CRASH_LIMIT`] tries.
    fn mint_failed(&self, base: &str, index: usize, why: &str) {
        self.daemon
            .service(&sibling(base, index), "spawn failed", Some(why));
        let gave_up = {
            let mut pools = self.pools();
            match pools.get_mut(base) {
                Some(pool) => {
                    pool.minting = None;
                    pool.taken.remove(&index);
                    count_mint_crash(pool)
                }
                None => false,
            }
        };
        self.narrate_give_up(base, gave_up);
    }

    /// Narrate the moment a pool gives up on minting — once, on the edge, so a wedged pool
    /// says so and then goes quiet. Split from [`count_mint_crash`] because the counting
    /// happens under the pool lock and no daemon-log write may.
    fn narrate_give_up(&self, base: &str, gave_up: bool) {
        if gave_up {
            self.daemon
                .service(base, "pool stopped growing", Some("too many mints crashed"));
        }
    }

    /// Drop a retired (or crashed) ephemeral: remove its entry from the supervisor's
    /// table, its row from `afkd status`, and its card from the dashboard. Called on the
    /// `Stopped` edge — the one state `Remove` acts from — with the pool lock **released**.
    fn drop_member(&self, name: &str, reason: &str) {
        self.control.send(ServiceControl::Remove(name.to_string()));
        self.status.drop_status(name);
        match &self.host {
            Some(host) => host.drop_service(name, reason),
            // Without a socket there is no card to pull, but the transcript still records
            // the drop — `drop_card` is what narrates it on the other branch.
            None => self.daemon.service(name, "dropped", Some(reason)),
        }
    }

    /// Apply an **applied** reload's verdict (ADR-0028): swap the config-of-record, then
    /// per pool —
    ///
    /// - the base is no longer an `auto` service (it left the config, or its `instances`
    ///   changed) ⇒ **forget the pool** and send nothing. Whatever is running is now
    ///   ordinary reconcile's business, and the operator's.
    /// - the base survived but its definition **changed** ⇒ `retire_all`: an ephemeral
    ///   copies a recipe that no longer exists, and a fresh mint beats staging one. The
    ///   base itself stays stale until the operator restarts it (ADR-0028), so the pool
    ///   briefly runs a mixed generation exactly as a manual `instances N` pool does.
    /// - otherwise ⇒ leave it alone. An unrelated reload must not touch a live pool.
    ///
    /// A newly-`auto` service gets a fresh pool whose `taken` is pre-loaded with any
    /// live `<family>.<k>` the previous config declared, so the first mint cannot collide
    /// with a service the reload left running.
    pub(crate) fn on_reload(&self, new: &Config, result: &Reconcile, running: &HashSet<String>) {
        *self.config.lock().unwrap_or_else(|p| p.into_inner()) = Arc::new(new.clone());
        let mut pools = self.pools();
        pools.retain(
            |base, pool| match new.services.iter().find(|s| s.name == *base) {
                // Still a pool: retire everything only if the recipe the copies clone drifted.
                Some(svc) if svc.pool == Some(PoolSpec::Auto) => {
                    pool.retire_all |= result.changed.contains(base);
                    true
                }
                // The service stopped being `auto`: forget the pool and touch nothing. Its
                // copies become ordinary services — reconcile's business, and the operator's.
                Some(_) => false,
                // The base left the config entirely: the copies clone a recipe that is gone,
                // so drain them. The base itself is reconcile's orphan, not the pool's.
                None => {
                    pool.retire_all = true;
                    true
                }
            },
        );
        // A newly-`auto` service gets a pool whose `taken` is pre-loaded with the copy
        // indices something already answers to — the `instances N → auto` case, where the
        // previous config's copies are still running under the names this pool would mint.
        for (base, seeded) in pools_of(new, &live_by_base(new, running)) {
            pools.entry(base).or_insert(seeded);
        }
    }

    /// The dashboard order this daemon's cards belong in: `config` order with every live
    /// ephemeral spliced in after its base. Read by the reload broadcast.
    pub(crate) fn live_order(&self, config: &Config) -> Vec<String> {
        pool_order(config, &self.live_indices())
    }

    /// [`Self::live_order`] with `base`'s copy `index` counted as live — the order a
    /// **mint** ships, since the minted member does not join the table until it arms and
    /// an order that omitted it would rank the brand-new card last, which is the very
    /// sweep the splice exists to prevent.
    fn minting_order(&self, config: &Config, base: &str, index: usize) -> Vec<String> {
        let mut live = self.live_indices();
        live.entry(base.to_string()).or_default().insert(index);
        pool_order(config, &live)
    }

    /// The live ephemeral **indices** by base, ascending. Indices rather than names so a
    /// caller can add one (the mint's own) without spelling a name a second time.
    fn live_indices(&self) -> BTreeMap<String, BTreeSet<usize>> {
        self.pools()
            .values()
            .map(|pool| {
                (
                    pool.base.clone(),
                    pool.ephemerals().map(|(k, _)| k).collect(),
                )
            })
            .collect()
    }

    /// The pool table, with a poisoned lock recovered rather than propagated (a fold must
    /// never panic on the engine's hot path).
    fn pools(&self) -> MutexGuard<'_, BTreeMap<String, Pool>> {
        self.pools.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The current config-of-record.
    fn config(&self) -> Arc<Config> {
        Arc::clone(&self.config.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Locate `service` in the pool table: its base and its index.
    fn locate(&self, service: &str) -> Option<(String, usize)> {
        self.pools()
            .values()
            .find_map(|pool| instance_index(&pool.base, service).map(|k| (pool.base.clone(), k)))
    }

    /// Fold a member's new state in, clearing a matching in-flight mint. Returns nothing:
    /// every side effect a fold triggers happens in the caller, outside the lock.
    fn set_member(&self, service: &str, state: Member) {
        let Some((base, index)) = self.locate(service) else {
            return;
        };
        let mut pools = self.pools();
        let Some(pool) = pools.get_mut(&base) else {
            return;
        };
        // A poll must not restart an idle spell's clock, or a spare poller would never
        // cool down: an already-idle member keeps the instant it has.
        if let (Member::Idle { .. }, Some(Member::Idle { .. })) = (state, pool.members.get(&index))
        {
            return;
        }
        pool.members.insert(index, state);
        // `taken` is a superset of the member indices by contract: a member that arrived
        // without a mint of ours behind it — an `instances N → auto` copy the reload
        // adopted, or a copy an operator restarted — must still be off the spawn search.
        pool.taken.insert(index);
        if matches!(state, Member::Idle { .. }) && pool.minting == Some(index) {
            // The mint arrived: the pool is free to mint again, and the crash run is over.
            pool.minting = None;
            pool.mint_crashes = 0;
        }
    }

    /// A fresh `Idle` at the controller's clock.
    fn idle_now(&self) -> Member {
        Member::Idle {
            since: self.clock.now(),
        }
    }
}

/// Spend one of a pool's mint attempts, answering whether that was the last: at
/// [`MINT_CRASH_LIMIT`] the pool stops minting until a reload or a manual start clears it.
/// A free function so it can run under the pool lock while the narration it earns happens
/// outside ([`Autoscale::narrate_give_up`]).
fn count_mint_crash(pool: &mut Pool) -> bool {
    pool.mint_crashes += 1;
    pool.mint_crashes == MINT_CRASH_LIMIT
}

/// Release a retire slot held past [`RETIRE_SETTLE_LIMIT`], answering the index released.
/// The boundary is inclusive, like rule 6's cool-down. A free function so it runs under the
/// pool lock while the narration it earns happens outside ([`Autoscale::expire_retire`]) —
/// and because the slot is cleared in the same critical section that answers the index, no
/// later tick can narrate the same release a second time.
fn take_expired_retire(pool: &mut Pool, now: Instant) -> Option<usize> {
    let (index, since) = pool.retiring?;
    if now.duration_since(since) < RETIRE_SETTLE_LIMIT {
        return None;
    }
    pool.retiring = None;
    Some(index)
}

/// Seed a pool per `instances auto` service in `config`, pre-loading each pool's `taken`
/// with the indices `live` already spells for that base.
fn pools_of(config: &Config, live: &BTreeMap<String, Vec<usize>>) -> BTreeMap<String, Pool> {
    config
        .services
        .iter()
        .filter(|s| s.pool == Some(PoolSpec::Auto))
        .map(|s| {
            let mut pool = Pool::new(s.name.clone());
            if let Some(indices) = live.get(&s.name) {
                pool.taken.extend(indices.iter().copied());
            }
            (s.name.clone(), pool)
        })
        .collect()
}

/// Which copy indices of each `instances auto` base are already spoken for by a **live or
/// configured** service of that name — the `instances N → auto` case, where the previous
/// config's copies are still running under the names the new pool would mint.
fn live_by_base(config: &Config, running: &HashSet<String>) -> BTreeMap<String, Vec<usize>> {
    config
        .services
        .iter()
        .filter(|s| s.pool == Some(PoolSpec::Auto))
        .map(|base| {
            let indices = running
                .iter()
                .map(String::as_str)
                .chain(config.services.iter().map(|s| s.name.as_str()))
                .filter_map(|name| instance_index(&base.name, name))
                .filter(|k| *k > 0)
                .collect();
            (base.name.clone(), indices)
        })
        .collect()
}

/// The copy of `source` (the pool's copy 0) a mint arms: renamed through [`sibling`], its
/// `AFKD_INSTANCE` rewritten to its own index, and its `pool` cleared — a copy is not a
/// base, and must never be pooled itself.
fn instance_copy(source: &Service, index: usize) -> Service {
    let mut copy = source.clone();
    copy.name = sibling(&source.name, index);
    copy.pool = None;
    for binding in &mut copy.env {
        if binding.name == ENV_INSTANCE {
            binding.value = index.to_string();
        }
    }
    copy
}

/// The config a mint builds against: the config of record with this copy in it, so every
/// config-wide fact the build reads — the service roster a claim-bearing trigger's
/// park-owner gate tests a marker against, the `[name]` console column — still sees the whole daemon. Only the
/// copy is built out of it ([`crate::build_selected`]), so no other service's trigger
/// factory re-runs.
///
/// A service already carrying the copy's name is **replaced** in place rather than
/// duplicated — an `instances N → auto` expansion can have authored the `.N` name the
/// pool is minting, and a roster (or a build) must not see it twice.
fn mint_config(config: &Config, copy: &Service) -> Config {
    let mut cfg = config.clone();
    match cfg.services.iter_mut().find(|s| s.name == copy.name) {
        Some(slot) => *slot = copy.clone(),
        None => cfg.services.push(copy.clone()),
    }
    cfg
}

/// Every method forwards to `inner` **first and untouched** — the decorator is
/// transparent to the dashboard, the status file and the daemon log — and only then folds
/// what the pool cares about. Forwarding first also keeps the fold off the host's registry
/// lock while the broadcast holds it.
impl Reporter for Autoscale {
    fn service_armed(&self, service: &str) {
        self.inner.service_armed(service);
        self.set_member(service, self.idle_now());
    }

    fn service_paused(&self, service: &str, paused: bool) {
        self.inner.service_paused(service, paused);
        if !paused {
            self.set_member(service, self.idle_now());
            return;
        }
        // The terminal stop edge — a retire's second half, and the same edge an operator's
        // own stop of an ephemeral produces, which is why an operator stop drops the copy
        // too. Suppressed while draining: a shutdown parks every service in turn, and
        // dropping the pool's cards there would erase them from a dashboard watching the
        // daemon wind down.
        if self.draining.load(Ordering::SeqCst) {
            return;
        }
        let Some((base, index)) = self.locate(service) else {
            return;
        };
        // The base parks the pool rather than leaving it: no new mints (rule 3), and the
        // ephemerals retire on their own clocks. It is never removed or un-carded.
        if index == 0 {
            let mut pools = self.pools();
            if let Some(pool) = pools.get_mut(&base) {
                pool.members.remove(&0);
            }
            return;
        }
        {
            let mut pools = self.pools();
            let Some(pool) = pools.get_mut(&base) else {
                return;
            };
            pool.members.remove(&index);
            pool.taken.remove(&index);
            if pool.retiring_index() == Some(index) {
                pool.retiring = None;
            }
        }
        self.drop_member(service, "pool retired");
    }

    fn service_stopping(&self, service: &str) {
        self.inner.service_stopping(service);
        // Every drain lands here, including the one an operator `r` on a pool copy now
        // announces (ADR-0026's 2026-09-06 amendment) — the same shape an operator `x` on
        // one has always had. Transient by construction on that path: `pool.retiring` is
        // untouched (only `commit_retire` sets it, so the one-retire-at-a-time gate does not
        // engage), and the re-arm's `service_paused(false)` puts the member straight back to
        // idle. What it buys for the window is what it buys for a stop: a draining copy is
        // not counted as capacity.
        self.set_member(service, Member::Retiring);
    }

    fn run_started(&self, service: &str) {
        self.inner.run_started(service);
        self.set_member(service, Member::Busy);
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.inner.step_entered(service, breadcrumb);
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        self.inner.run_ok(service, elapsed);
        self.set_member(service, self.idle_now());
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.inner.run_failed(service, reason, elapsed);
        self.set_member(service, self.idle_now());
    }

    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.inner.agent_finished(service, turns, tokens, cost);
    }

    fn service_error(&self, service: &str, reason: &str) {
        self.inner.service_error(service, reason);
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        self.inner.service_crashed(service, reason);
        let Some((base, index)) = self.locate(service) else {
            return;
        };
        // A crashed copy is never capacity, and it is dropped exactly like a retired one
        // — but **not on the first announcement**. An init fault is announced twice: once
        // by the crashing thread itself, while the supervisor entry is still `Running`
        // and its `cleanup` has not run, and again at the settle, once `finish_stop` has
        // parked the entry `Stopped`. Only the second edge may drop: `Remove` acts from
        // `Stopped` alone, so dropping on the first would no-op the removal and leave the
        // entry behind forever (and pull the card mid-`cleanup`).
        //
        // The two are told apart by the member's own state, a compare-and-set on
        // "already crashed" — the same shape every doubled edge in this fold takes.
        let mut gave_up = false;
        let settled = {
            let mut pools = self.pools();
            let Some(pool) = pools.get_mut(&base) else {
                return;
            };
            let settled = pool.members.get(&index) == Some(&Member::Crashed);
            if settled {
                pool.members.remove(&index);
                pool.taken.remove(&index);
            } else {
                // The crash edge: a mint that never armed is not in the table at all, so
                // this inserts as well as sets. The pool is released and its patience
                // spent — a mint that keeps crashing must stop the pool, not spin it.
                pool.members.insert(index, Member::Crashed);
                pool.taken.insert(index);
                if pool.minting == Some(index) {
                    pool.minting = None;
                    gave_up = count_mint_crash(pool);
                }
            }
            settled
        };
        self.narrate_give_up(&base, gave_up);
        // The base is left alone on both edges — the operator's `s` recovers it, and the
        // pool is parked until then: no mint (rule 3), and its ephemerals retire on their
        // own clocks (rule 6). Draining likewise: a shutdown's cards stay.
        if settled && index > 0 && !self.draining.load(Ordering::SeqCst) {
            self.drop_member(service, "pool copy crashed");
        }
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        self.inner.service_abandoned(service, reason);
        let Some((base, index)) = self.locate(service) else {
            return;
        };
        if index == 0 {
            return;
        }
        // The thread is leaked but alive, so this copy is neither capacity nor removable:
        // forget the member (it will never report again) but **keep its index taken**, or
        // the next mint would `Insert` onto a name the supervisor still holds — a
        // documented no-op that would silently wedge the pool. The index comes back only
        // if the leaked thread's late `service_paused(true)` reclaim ever arrives.
        let mut pools = self.pools();
        if let Some(pool) = pools.get_mut(&base) {
            pool.members.remove(&index);
            if pool.retiring_index() == Some(index) {
                pool.retiring = None;
            }
        }
    }

    fn quit_requested(&self, service: &str) {
        self.inner.quit_requested(service);
    }

    fn reload_requested(&self, service: &str) -> Result<(), String> {
        self.inner.reload_requested(service)
    }

    fn queue_parallelism_requested(&self, service: &str, queue: &str, parallelism: usize) {
        self.inner
            .queue_parallelism_requested(service, queue, parallelism);
    }

    fn draining(&self) {
        self.inner.draining();
        self.draining.store(true, Ordering::SeqCst);
    }

    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        self.inner.service_next_run(service, remaining);
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        self.inner.queue_waiting(service, queue);
        // **A wait at a door is not work.** Folding this `Busy` would make the pool grow
        // against a lane that admits nothing: each held run takes the last idle copy, the
        // tick mints another, and its first beat parks at the same door. Both closes
        // already exist and stay as written — `run_started` when the lane admits the run
        // (`QueuedRunner` sits outside `ReportingRunner`, so the order is strictly
        // `Idle → Queued → Busy`), and `check_started` when a claim-bearing beat wins the
        // lane. A wait a stop cuts short is closed by neither, by contract; the drain's own
        // `service_stopping` folds `Retiring` microseconds later.
        self.set_member(service, Member::Queued);
    }

    fn check_started(&self, service: &str) {
        self.inner.check_started(service);
        // **A poll is not occupation.** A claim-bearing poller oscillates
        // idle → checking → idle on every beat, so reading a check as busy would mint a
        // copy on every beat of a pool with nothing to do. It also closes a
        // `queue_waiting`: the lane is won, and the beat has claimed nothing yet.
        self.set_member(service, self.idle_now());
    }

    fn check_finished(&self, service: &str) {
        self.inner.check_finished(service);
        self.set_member(service, self.idle_now());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc::Receiver;

    use afkd_engine::control::{control_channel, ControlRequest, ControlScope};
    use afkd_engine::interrupt::Interrupt;
    use afkd_engine::report::NoopReporter;
    use afkd_system::SignalListener;

    use super::*;
    use crate::status::StatusHandle;
    use crate::testconfig::{load_src, load_tree, v1};

    /// A clock the test advances by hand: `now` moves only when [`Self::advance`] is
    /// called, so a ten-minute cool-down is exercised in microseconds and nothing here
    /// sleeps. Local rather than `engine::testutil`'s `FakeClock`, whose `now` is a
    /// constant — the cool-down comparison would then always read zero elapsed.
    struct ManualClock {
        start: Instant,
        offset_ms: AtomicU64,
    }

    impl ManualClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                start: Instant::now(),
                offset_ms: AtomicU64::new(0),
            })
        }

        /// Move the clock forward.
        fn advance(&self, by: Duration) {
            self.offset_ms
                .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Instant {
            self.start + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
        }

        /// The tests drive [`Autoscale::tick`] directly, so nothing ever waits on this
        /// clock; answering `Interrupted` means a stray [`Autoscale::run_ticks`] returns
        /// at once rather than spinning behind the test.
        fn wait(&self, _dur: Duration, _stop: &StopToken) -> WaitOutcome {
            WaitOutcome::Interrupted
        }
    }

    /// A cool-down short enough to spell in a test and long enough that a stray
    /// millisecond cannot cross it.
    const TEST_COOL_DOWN: Duration = Duration::from_secs(600);

    /// A controller over `src`, its control sends captured rather than dispatched.
    struct Harness {
        autoscale: Arc<Autoscale>,
        controls: Receiver<ControlRequest>,
        clock: Arc<ManualClock>,
    }

    impl Harness {
        fn new(src: &str) -> Self {
            Self::over(src, Arc::new(DaemonLog::disabled()), true)
        }

        /// A harness whose transcript is written to `home`, for the tests that read a
        /// narration line back with [`daemon_log`]. The file sink flushes per line on the
        /// calling thread, so a line a `tick` emits is on disk when `tick` returns.
        fn logging(src: &str, home: &std::path::Path) -> Self {
            Self::over(src, Self::transcript(home), true)
        }

        /// [`Self::logging`] with the build handles never attached, so every mint takes
        /// the `the build handles are not attached` refusal — the one `spawn failed` path
        /// a test can reach without breaking a real build.
        fn logging_unattached(src: &str, home: &std::path::Path) -> Self {
            Self::over(src, Self::transcript(home), false)
        }

        /// A daemon log writing its transcript to `home`.
        fn transcript(home: &std::path::Path) -> Arc<DaemonLog> {
            Arc::new(DaemonLog::start(
                home,
                LogFormat::Console,
                Arc::new(afkd_system::SystemLogClock::new()),
            ))
        }

        fn over(src: &str, daemon: Arc<DaemonLog>, attach: bool) -> Self {
            let clock = ManualClock::new();
            let status = Arc::new(HeadlessReporter::new(
                Arc::new(crate::headless::InterruptInbox::new()),
                Arc::new(SignalListener::install().expect("install")),
                Arc::clone(&daemon),
            ));
            let (control, controls) = control_channel();
            let autoscale = Autoscale::install(
                Arc::new(NoopReporter) as Arc<dyn Reporter>,
                status,
                control,
                daemon,
                None,
                Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
                TEST_COOL_DOWN,
                Arc::new(load_src(src)),
            );
            // The real retained handles, so a mint genuinely goes through
            // `build_selected` rather than degrading to the "no handles" refusal — the
            // `Insert`/`Start` pair these tests read back is the production one.
            if attach {
                autoscale.attach_build(
                    Arc::new(ProviderRegistry::builtin()),
                    ChildProcessGroups::new(),
                    ActiveRuns::new(),
                    QueueRegistry::new(),
                    LogFormat::Console,
                );
            }
            Self {
                autoscale,
                controls,
                clock,
            }
        }

        /// Every control sent since the last drain, rendered `Verb:service`, paired with
        /// how it was **addressed** — the pool never speaks to a family (ADR-0047 #8).
        fn drain_scoped(&self) -> Vec<(String, ControlScope)> {
            self.controls
                .try_iter()
                .map(|req| {
                    let scope = req.scope;
                    let label = match req.command {
                        ServiceControl::Insert(svc) => format!("Insert:{}", svc.name),
                        ServiceControl::Start { name, .. } => format!("Start:{name}"),
                        ServiceControl::Stop(name) => format!("Stop:{name}"),
                        ServiceControl::Remove(name) => format!("Remove:{name}"),
                        other => format!("{other:?}"),
                    };
                    (label, scope)
                })
                .collect()
        }

        /// Every control sent since the last drain, rendered `Verb:service`.
        fn drain(&self) -> Vec<String> {
            self.drain_scoped()
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        }

        /// The pool table's shape: each base's member indices with their states.
        fn members(&self, base: &str) -> Vec<(usize, Member)> {
            self.autoscale
                .pools()
                .get(base)
                .map(|p| p.members.iter().map(|(k, m)| (*k, *m)).collect())
                .unwrap_or_default()
        }
    }

    /// The daemon transcript a [`Harness::logging`] (or a [`PoolRun`]) wrote to `home`.
    fn daemon_log(home: &std::path::Path) -> String {
        std::fs::read_to_string(home.join(crate::paths::DAEMON_LOG_FILENAME))
            .expect("the daemon log exists")
    }

    /// A single-service `instances auto` config whose trigger claims work.
    const POOLED: &str = r#"import "core"; import "core:interval"

        bosse :: service(interval) {
          every     50ms
          instances auto
          on_run(run: core.Run) {
            $ true
          }
        }
        "#;

    /// The config at fault: the same `instances auto` pool, on a **paused** lane. The
    /// lane admits nothing, so every run parks at its door.
    const HELD: &str = r#"import "core"; import "core:interval"

        hold :: queue { capacity 0 }

        bosse :: service(interval) {
          every     1h
          instances auto
          queue     hold
          on_run(run: core.Run) {
            $ true
          }
        }
        "#;

    /// A pool with `members`, no in-flight action, `taken` derived from the members.
    fn pool_with(members: &[(usize, Member)]) -> Pool {
        let mut pool = Pool::new("bosse.0".to_string());
        for (index, member) in members {
            pool.members.insert(*index, *member);
            pool.taken.insert(*index);
        }
        pool
    }

    /// An idle member that has been idle for `ago` at `now`.
    fn idle_for(now: Instant, ago: Duration) -> Member {
        Member::Idle { since: now - ago }
    }

    /// Every shape a **parked** base takes: gone from the table (never armed, or stopped
    /// by the operator), on its way out, and crashed on `init`. `None` is the absent one.
    const PARKED_BASES: [Option<Member>; 3] = [None, Some(Member::Retiring), Some(Member::Crashed)];

    /// A pool whose base is `base` (absent when `None`), plus `ephemerals`.
    fn parked_pool(base: Option<Member>, ephemerals: &[(usize, Member)]) -> Pool {
        let mut members: Vec<(usize, Member)> = base.map(|m| (0, m)).into_iter().collect();
        members.extend_from_slice(ephemerals);
        pool_with(&members)
    }

    // --- The decision function, one test per rule -------------------------

    #[test]
    fn no_idle_copy_spawns_exactly_one_at_the_lowest_free_index() {
        // The invariant itself: the moment the pool's last spare is taken it grows —
        // once, at the lowest free index, not once per busy member.
        let now = Instant::now();
        let pool = pool_with(&[(0, Member::Busy), (1, Member::Busy), (3, Member::Busy)]);
        assert_eq!(
            decide(&pool, now, TEST_COOL_DOWN),
            Some(Action::Spawn(2)),
            "index 2 is free between two taken ones",
        );
    }

    #[test]
    fn a_second_idle_copy_is_retired_only_after_the_cool_down() {
        // A spare is not retired the moment it appears: it must have been idle for the
        // whole cool-down. The boundary is inclusive.
        let now = Instant::now();
        let just_under = TEST_COOL_DOWN - Duration::from_millis(1);
        let pool = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN * 2)),
            (1, idle_for(now, just_under)),
        ]);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);

        let cooled = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN * 2)),
            (1, idle_for(now, TEST_COOL_DOWN)),
        ]);
        assert_eq!(
            decide(&cooled, now, TEST_COOL_DOWN),
            Some(Action::Retire(1)),
        );
    }

    #[test]
    fn the_longest_idle_ephemeral_is_the_one_retired() {
        // Among cooled spares the pool sheds the *coldest* one, so a copy that has been
        // idle longest never sits behind a fresher one forever.
        let now = Instant::now();
        let pool = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN)),
            (1, idle_for(now, TEST_COOL_DOWN * 2)),
            (2, idle_for(now, TEST_COOL_DOWN * 3)),
        ]);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Retire(2)));
    }

    #[test]
    fn the_last_idle_copy_is_never_retired_however_long_it_idles() {
        // "Keep one warm" is the whole point: a lone spare beside a busy copy stays,
        // for any age at all.
        let now = Instant::now();
        for age in [
            TEST_COOL_DOWN,
            TEST_COOL_DOWN * 100,
            TEST_COOL_DOWN * 10_000,
        ] {
            let pool = pool_with(&[(0, Member::Busy), (1, idle_for(now, age))]);
            assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None, "for age {age:?}");
        }
    }

    #[test]
    fn the_base_is_never_retired_even_when_it_is_the_coldest() {
        // The base is the always-warm copy: with the base idle longest and one cooled
        // ephemeral beside it, the ephemeral goes and the base is untouched.
        let now = Instant::now();
        let pool = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN * 10)),
            (1, idle_for(now, TEST_COOL_DOWN)),
        ]);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Retire(1)));

        // And with the base as the only cooled idle member, nothing happens at all.
        let alone = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN * 10)),
            (1, idle_for(now, Duration::ZERO)),
        ]);
        assert_eq!(decide(&alone, now, TEST_COOL_DOWN), None);
    }

    #[test]
    fn a_pool_at_the_ceiling_spawns_nothing() {
        // `MAX_INSTANCES` copies **including** the base is the ceiling; every one busy
        // is exactly the shape that would otherwise grow.
        let now = Instant::now();
        let members: Vec<(usize, Member)> = (0..MAX_INSTANCES).map(|k| (k, Member::Busy)).collect();
        let pool = pool_with(&members);
        assert_eq!(pool.members.len(), MAX_INSTANCES);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);

        // A mint may now pass a retire — but not past the ceiling. A draining member
        // keeps both its slot in `members` and its index in `taken` until it drops, so a
        // pool that is full *because* one copy is on its way out stays conservative at
        // `MAX_INSTANCES` rather than overshooting the cap by the copy it is shedding.
        let mut draining = pool_with(&members);
        draining.members.insert(MAX_INSTANCES - 1, Member::Retiring);
        draining.retiring = Some((MAX_INSTANCES - 1, now));
        assert_eq!(draining.members.len(), MAX_INSTANCES);
        assert_eq!(decide(&draining, now, TEST_COOL_DOWN), None);
    }

    #[test]
    fn a_mint_in_flight_blocks_a_second_mint_but_not_a_retire() {
        // Two mints must never overlap: a second one before the first arms would take a
        // second index for capacity nobody asked for.
        let now = Instant::now();
        let mut minting = pool_with(&[(0, Member::Busy)]);
        minting.minting = Some(1);
        assert_eq!(decide(&minting, now, TEST_COOL_DOWN), None);

        // A *retire* during a mint stays allowed, and is the sanctioned asymmetry: the
        // retire arm demands two real spares, so shedding the coldest while a mint lands
        // is the ordinary shrink, not churn.
        let mut shrinking = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN * 2)),
            (1, idle_for(now, TEST_COOL_DOWN * 2)),
        ]);
        shrinking.minting = Some(2);
        assert_eq!(
            decide(&shrinking, now, TEST_COOL_DOWN),
            Some(Action::Retire(1)),
        );
    }

    #[test]
    fn a_retire_in_flight_blocks_a_second_retire() {
        // Two retires must never overlap either. Three cooled members, deliberately: the
        // retiring one is filtered out of `idle`, so with only two the arm's "more than
        // one idle" test would decline on its own and the assertion would pass even with
        // the gate deleted.
        let now = Instant::now();
        let mut pool = pool_with(&[
            (0, idle_for(now, TEST_COOL_DOWN * 2)),
            (1, idle_for(now, TEST_COOL_DOWN * 2)),
            (2, idle_for(now, TEST_COOL_DOWN * 2)),
        ]);
        pool.retiring = Some((1, now));
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);

        // The same pool with a *reload-forced* drain: still one at a time.
        pool.retire_all = true;
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);
    }

    #[test]
    fn a_retire_in_flight_no_longer_blocks_a_mint() {
        // The regression this change exists for. A cooled spare is only ever retired while
        // a second member is idle — but nothing stops that one taking work a moment
        // later. Then every live member is busy, no copy is idle, and the pool must grow
        // even though a copy is still draining: a graceful stop runs its in-flight run
        // and its `cleanup` to completion, so the window is however long that takes.
        let now = Instant::now();
        let mut pool = pool_with(&[(0, Member::Busy), (1, Member::Retiring), (2, Member::Busy)]);
        pool.retiring = Some((1, now));
        assert_eq!(
            decide(&pool, now, TEST_COOL_DOWN),
            Some(Action::Spawn(3)),
            "the mint takes a free index, never the retiring one",
        );
    }

    #[test]
    fn a_copy_with_its_stop_on_the_wire_is_never_the_spare() {
        // A copy whose `Stop` is on the wire can report itself idle again: if its trigger
        // wins a run before the drive loop observes the token, `run_started`/`run_ok`
        // fold it straight back to `Busy`/`Idle`. Counting that as the pool's warm spare
        // would decline the mint for the whole drain — and forever if the stop wedges.
        let now = Instant::now();
        let mut pool = pool_with(&[
            (0, Member::Busy),
            (1, idle_for(now, Duration::ZERO)),
            (2, Member::Busy),
        ]);
        pool.retiring = Some((1, now));
        assert_eq!(
            decide(&pool, now, TEST_COOL_DOWN),
            Some(Action::Spawn(3)),
            "a doomed copy is not capacity, whatever its last folded edge said",
        );
    }

    #[test]
    fn the_cooled_spare_goes_while_a_higher_indexed_copy_works() {
        // Shrinking while another copy works: the coldest ephemeral is retired and the
        // busy, higher-indexed copy keeps its name and its index — the pool does not
        // renumber itself to close the gap.
        let now = Instant::now();
        let pool = pool_with(&[
            (0, idle_for(now, Duration::ZERO)),
            (1, idle_for(now, TEST_COOL_DOWN)),
            (2, Member::Busy),
        ]);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Retire(1)));
    }

    #[test]
    fn a_parked_base_mints_nothing() {
        // Rule 3 is a **mint** gate. A base that never armed (`autostart false`), one the
        // operator stopped (the member is gone), and one stuck retiring or crashed all
        // refuse to grow — whatever the clock says, whether the pool is working flat out
        // or sitting on spares it is about to shed. The controller never arms the base.
        let now = Instant::now();
        for offset in [Duration::ZERO, TEST_COOL_DOWN, TEST_COOL_DOWN * 100] {
            let at = now + offset;
            assert_eq!(
                decide(&Pool::new("bosse.0".into()), at, TEST_COOL_DOWN),
                None,
                "a pool that never armed at all, at {offset:?}",
            );
            for base in PARKED_BASES {
                // Every copy busy — the one shape that grows a live pool.
                let busy = parked_pool(base, &[(1, Member::Busy), (2, Member::Busy)]);
                assert_eq!(
                    decide(&busy, at, TEST_COOL_DOWN),
                    None,
                    "a {base:?} base mints nothing at {offset:?}",
                );
                // And with cooled spares, where the pool now *does* decide something, it
                // is never a mint.
                let cooled = parked_pool(
                    base,
                    &[
                        (1, idle_for(now, TEST_COOL_DOWN)),
                        (2, idle_for(now, TEST_COOL_DOWN * 2)),
                    ],
                );
                assert!(
                    !matches!(decide(&cooled, at, TEST_COOL_DOWN), Some(Action::Spawn(_))),
                    "a {base:?} base mints nothing while shedding, at {offset:?}",
                );
            }
        }
    }

    #[test]
    fn a_parked_base_retires_its_ephemerals_including_the_last_one() {
        // The card: a parked pool is out of service, so it sheds every copy rather than
        // leaving them polling their board forever. On their cool-downs, one at a time,
        // and down to the last one — the warm spare exists for a *live* pool.
        let now = Instant::now();
        let just_under = TEST_COOL_DOWN - Duration::from_millis(1);
        for base in PARKED_BASES {
            // The cool-down still rules: a parked pool sheds on the clocks, not at once.
            let warm = parked_pool(
                base,
                &[
                    (1, idle_for(now, just_under)),
                    (2, idle_for(now, Duration::ZERO)),
                ],
            );
            assert_eq!(
                decide(&warm, now, TEST_COOL_DOWN),
                None,
                "a {base:?} base still waits out the cool-down",
            );

            // The coldest goes first, and here that is the *higher* index — so the
            // ordering is proved rather than inherited from the map's key order.
            let cooled = parked_pool(
                base,
                &[
                    (1, idle_for(now, TEST_COOL_DOWN)),
                    (2, idle_for(now, TEST_COOL_DOWN * 2)),
                ],
            );
            assert_eq!(
                decide(&cooled, now, TEST_COOL_DOWN),
                Some(Action::Retire(2)),
                "a {base:?} base sheds its coldest copy",
            );

            // The clause the live pool would refuse: with one copy left it still goes.
            let last = parked_pool(base, &[(1, idle_for(now, TEST_COOL_DOWN))]);
            assert_eq!(
                decide(&last, now, TEST_COOL_DOWN),
                Some(Action::Retire(1)),
                "a {base:?} base has nothing to keep a spare warm for",
            );

            // One at a time survives: a retire already on the wire blocks the next.
            let mut draining = parked_pool(
                base,
                &[(1, idle_for(now, TEST_COOL_DOWN)), (2, Member::Retiring)],
            );
            draining.retiring = Some((2, now));
            assert_eq!(
                decide(&draining, now, TEST_COOL_DOWN),
                None,
                "a {base:?} base drains one copy at a time",
            );

            // Rule 4 guards the mint too: a pool that has spent its mint patience and is
            // then parked has no capacity left to protect, so it must still drain — or
            // the bug survives in exactly that corner.
            let mut crash_limited = parked_pool(base, &[(1, idle_for(now, TEST_COOL_DOWN))]);
            crash_limited.mint_crashes = MINT_CRASH_LIMIT;
            assert_eq!(
                decide(&crash_limited, now, TEST_COOL_DOWN),
                Some(Action::Retire(1)),
                "a crash-limited {base:?} pool drains rather than freezing",
            );
        }
    }

    #[test]
    fn a_pool_whose_mints_keep_crashing_stops_trying() {
        // The card's edge: a pool that cannot mint gives up rather than spinning.
        let now = Instant::now();
        let mut pool = pool_with(&[(0, Member::Busy)]);
        pool.mint_crashes = MINT_CRASH_LIMIT - 1;
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Spawn(1)));
        pool.mint_crashes = MINT_CRASH_LIMIT;
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);
    }

    #[test]
    fn a_taken_but_memberless_index_is_skipped_by_the_spawn_search() {
        // A force-abandoned copy's index stays `taken` while its leaked thread lives, so
        // the next mint must step over it — `Insert` is a no-op on an existing name, and
        // minting onto one would silently wedge the pool.
        let now = Instant::now();
        let mut pool = pool_with(&[(0, Member::Busy)]);
        pool.taken.insert(1);
        pool.taken.insert(2);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Spawn(3)));

        // And with every index spoken for, the pool declines rather than colliding.
        pool.taken.extend(1..MAX_INSTANCES);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);
    }

    #[test]
    fn retire_all_drains_the_pool_one_at_a_time_ignoring_idleness() {
        // A reload whose base changed drains the copies whatever they are doing: the
        // recipe they clone no longer exists. Still one at a time, and still never the
        // base.
        let now = Instant::now();
        let mut pool = pool_with(&[
            (0, idle_for(now, Duration::ZERO)),
            (1, Member::Busy),
            (2, idle_for(now, Duration::ZERO)),
        ]);
        pool.retire_all = true;
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Retire(1)));

        pool.members.remove(&1);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Retire(2)));
        pool.members.remove(&2);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None, "the base stays");
    }

    #[test]
    fn instance_index_inverts_the_naming_rule_and_rejects_everything_else() {
        // The fold's whole addressing scheme, keyed on copy 0's name as the pool is.
        // Round-trip every in-range index through `sibling` — over a namespaced base and
        // bases carrying an underscore and a digit — then the shapes that are *not* this
        // pool's copies: another service, the bare family name, a non-digit tail, an
        // empty tail, a non-canonical `.01`, a deeper suffix that belongs to another base,
        // an index past the cap, and v1's retired `+1` spelling.
        for base in [
            "bosse.0",
            "ops::bosse.0",
            "shard_worker.0",
            "shard_worker2.0",
        ] {
            for k in 0..MAX_INSTANCES {
                let name = sibling(base, k);
                assert_eq!(instance_index(base, &name), Some(k), "{name}");
                assert!(
                    !name.contains(".0."),
                    "a sibling is named from the family, never the key: {name}"
                );
            }
        }
        for other in [
            "other",
            "bosse",
            "bosse.x",
            "bosse.",
            "bosse.01",
            "bosse.1.2",
            "bosse.10",
            "bosse+1",
        ] {
            assert_eq!(instance_index("bosse.0", other), None, "{other}");
        }
    }

    // --- a copy at a lane's door is neither capacity nor a mint's cue -----------

    /// A harness whose `bosse` is armed and parked at the `hold` lane's door — the fold
    /// every close below starts from.
    fn waiting_at_the_door() -> Harness {
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.queue_waiting("bosse.0", "hold");
        h
    }

    #[test]
    fn a_lane_wait_folds_queued_not_busy() {
        // The fold itself, over the real `Reporter` surface. Folding this `Busy` is the
        // fault: `Busy` is what rule 5 mints *against*, so a lane that admits nothing
        // would grow the pool instead of slowing it.
        let h = waiting_at_the_door();
        assert_eq!(h.members("bosse.0"), vec![(0, Member::Queued)]);
        assert_ne!(
            h.members("bosse.0")[0].1,
            Member::Busy,
            "a wait at a door is not work",
        );

        // A second beat parking on the same lane writes the same state — the fold carries
        // no clock and no depth, so a repeat is inert.
        h.autoscale.queue_waiting("bosse.0", "hold");
        assert_eq!(h.members("bosse.0"), vec![(0, Member::Queued)]);

        // And the tick that reads it holds: no `Insert`/`Start` at all.
        let _ = h.drain();
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "the pool holds where it is until the lane admits somebody",
        );
    }

    #[test]
    fn every_close_of_a_lane_wait_lands_where_the_policy_needs_it() {
        // The ordinary runner path: `QueuedRunner` sits outside `ReportingRunner`, so the
        // lane's grant is strictly followed by the run's own start — `Idle → Queued →
        // Busy`, one direction.
        let h = waiting_at_the_door();
        h.autoscale.run_started("bosse.0");
        assert_eq!(h.members("bosse.0"), vec![(0, Member::Busy)]);

        // The claim-bearing path: the beat raises `check_started` the instant it wins the
        // lane, having claimed nothing yet. The idle spell starts at the **door-exit**, so
        // the cool-down runs from here rather than from the arm before the wait.
        let h = waiting_at_the_door();
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.check_started("bosse.0");
        assert_eq!(
            h.members("bosse.0"),
            vec![(
                0,
                Member::Idle {
                    since: h.clock.now()
                }
            )],
            "winning the lane stamps a fresh idle spell",
        );

        // A wait a stop cuts short is closed by neither, by contract — the drain's own
        // edge lands microseconds later and folds `Retiring`, so a doomed waiter is never
        // counted as capacity.
        let h = waiting_at_the_door();
        h.autoscale.service_stopping("bosse.0");
        assert_eq!(h.members("bosse.0"), vec![(0, Member::Retiring)]);
    }

    #[test]
    fn a_queued_member_blocks_every_mint() {
        // The whole shape of the fault: a lane that admits nothing must not grow a pool.
        // Whatever the rest of the table says, one copy at the door holds the mint —
        // another copy would only join the same line one deeper.
        let now = Instant::now();
        assert_eq!(
            decide(&pool_with(&[(0, Member::Queued)]), now, TEST_COOL_DOWN),
            None,
            "a pool whose only member is a queued base grows for nobody",
        );

        // A lane of one, settled: the base holds it and the pool's one spare waits behind
        // it. This is the shape the fix bounds at — no `N+2` is minted behind the waiter.
        assert_eq!(
            decide(
                &pool_with(&[(0, Member::Busy), (1, Member::Queued)]),
                now,
                TEST_COOL_DOWN,
            ),
            None,
            "a lane of one settles at the base plus one at the door",
        );

        // The `.1 … .9` walk a pool takes: every copy busy but one at the door.
        let mut members: Vec<(usize, Member)> = (0..4).map(|k| (k, Member::Busy)).collect();
        members[2].1 = Member::Queued;
        assert_eq!(
            decide(&pool_with(&members), now, TEST_COOL_DOWN),
            None,
            "one queued copy among busy ones is still the lane's bottleneck",
        );

        // And rule 5 is otherwise untouched: with nothing queued the same pool grows.
        members[2].1 = Member::Busy;
        assert_eq!(
            decide(&pool_with(&members), now, TEST_COOL_DOWN),
            Some(Action::Spawn(4)),
            "an all-busy pool still mints at the lowest free index",
        );
    }

    #[test]
    fn a_queued_member_is_neither_capacity_nor_a_retire_target() {
        // A wait is not work, but it is not a spare either. With one genuine idle copy
        // beside it the pool sits still: no mint (a spare exists) and no retire (the last
        // warm spare is kept), and the queued copy holds no clock rule 6 could read.
        let now = Instant::now();
        let pool = pool_with(&[(0, Member::Queued), (1, idle_for(now, TEST_COOL_DOWN * 2))]);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None);
    }

    #[test]
    fn a_pool_whose_base_is_queued_is_live() {
        // A base at the door is **in service** — waiting to work, not parked — so the pool
        // keeps rule 6's "more than one idle" clause: it sheds the cooled surplus and
        // stops at the last warm spare. Read the base as parked and it sheds that one too.
        let now = Instant::now();
        let surplus = pool_with(&[
            (0, Member::Queued),
            (1, idle_for(now, TEST_COOL_DOWN)),
            (2, idle_for(now, TEST_COOL_DOWN * 2)),
        ]);
        assert_eq!(
            decide(&surplus, now, TEST_COOL_DOWN),
            Some(Action::Retire(2)),
            "the longest-idle ephemeral goes",
        );

        let last_spare = pool_with(&[(0, Member::Queued), (1, idle_for(now, TEST_COOL_DOWN * 2))]);
        assert_eq!(
            decide(&last_spare, now, TEST_COOL_DOWN),
            None,
            "a live base keeps its last warm spare, however long it has cooled",
        );
    }

    #[test]
    fn retire_all_drains_a_queued_ephemeral() {
        // A reload-forced drain must be able to stop a copy parked at a shut door, or the
        // flag never clears and this pool answers `None` for the rest of the run. The
        // `Stop` drops the waiter, so the run simply never starts — what a drain wants.
        let now = Instant::now();
        let mut pool = pool_with(&[(0, idle_for(now, Duration::ZERO)), (1, Member::Queued)]);
        pool.retire_all = true;
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), Some(Action::Retire(1)));

        pool.members.remove(&1);
        assert_eq!(decide(&pool, now, TEST_COOL_DOWN), None, "the base stays");
    }

    // --- A poll is never occupation ---------------------------------------

    #[test]
    fn a_checking_beat_never_grows_the_pool() {
        // A claim-bearing poller oscillates idle → checking → idle on every beat. Drive
        // the real `Reporter` surface through many such beats, ticking between each, and
        // assert the controller sent nothing at all and the pool is still one copy.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        let _ = h.drain();
        for _ in 0..50 {
            h.autoscale.check_started("bosse.0");
            h.autoscale.tick();
            h.autoscale.check_finished("bosse.0");
            h.autoscale.tick();
        }
        assert_eq!(h.drain(), Vec::<String>::new(), "a poll is not occupation");
        assert_eq!(h.members("bosse.0").len(), 1);
    }

    #[test]
    fn a_poll_never_restarts_the_idle_clock() {
        // The load-bearing half of the rule above: if a beat refreshed the idle stamp, a
        // spare poller would poll itself immortal and no pool would ever shrink. Idle a
        // spare, poll it across the whole cool-down, and assert it still retires.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        for _ in 0..10 {
            h.clock.advance(TEST_COOL_DOWN / 5);
            h.autoscale.check_started("bosse.1");
            h.autoscale.check_finished("bosse.1");
            h.autoscale.check_started("bosse.0");
            h.autoscale.check_finished("bosse.0");
        }
        let _ = h.drain();
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Stop:bosse.1".to_string()],
            "the spare cooled down under its own beats",
        );
    }

    #[test]
    fn a_retire_whose_target_went_busy_is_never_sent() {
        // The tick decides on a snapshot and commits under the lock an instant later, and
        // the fold runs in between: a copy that took work in that window must not be
        // stopped for being idle. The commit re-reads the member and abandons the retire
        // — no slot taken, no `Stop` sent, the member left exactly as the fold wrote it.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.clock.advance(TEST_COOL_DOWN);
        let _ = h.drain();

        h.autoscale.run_started("bosse.1");
        assert_eq!(
            h.autoscale.commit_retire("bosse.0", 1),
            None,
            "it is busy now"
        );
        assert_eq!(h.drain(), Vec::<String>::new(), "and nothing was sent");
        assert_eq!(
            h.members("bosse.0")[1],
            (1, Member::Busy),
            "not overwritten"
        );
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), None);

        // The run ends and the copy is idle again: now the very same commit goes
        // through, taking the slot and marking the member.
        h.autoscale.run_ok("bosse.1", Duration::ZERO);
        assert_eq!(
            h.autoscale.commit_retire("bosse.0", 1),
            Some(("bosse.1".to_string(), "idle past the cool-down")),
        );
        assert_eq!(h.members("bosse.0")[1], (1, Member::Retiring));
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(1));
    }

    #[test]
    fn a_reload_forced_drain_retires_a_busy_copy_without_confirming_it() {
        // The confirm is the cool-down arm's business only: a copy whose recipe left the
        // config is retired whatever it is doing (rule 2), so the forced drain skips the
        // re-read — and narrates its own reason, read from the live pool.
        let h = grown();
        reload_onto(
            &h,
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {
              every     5m
              instances auto
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        );
        h.autoscale.run_started("bosse.1");
        assert_eq!(
            h.autoscale.commit_retire("bosse.0", 1),
            Some(("bosse.1".to_string(), "pool base changed")),
            "a forced drain retires a busy copy too",
        );
        assert_eq!(h.members("bosse.0")[1], (1, Member::Retiring));
    }

    // --- the fold: the drain gate, the abandon release, the drop edge -----------

    #[test]
    fn a_drain_leaves_every_ephemeral_card_in_place() {
        // `q`/SIGTERM parks every service in turn, and those are the same
        // `service_paused(true)` edges a retire drops on. Suppressed while draining: the
        // pool drains as ordinary services, no `Remove` goes into a supervisor that is
        // already joining threads, and a watching dashboard keeps its cards.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let _ = h.drain();

        h.autoscale.draining();
        h.autoscale.service_paused("bosse.1", true);
        h.autoscale.service_paused("bosse.0", true);
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "a draining daemon sends no pool control",
        );
        // And no decision is taken either, however cold the pool looks.
        h.clock.advance(TEST_COOL_DOWN * 10);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new());
    }

    #[test]
    fn a_retiring_copy_that_is_force_abandoned_releases_the_pool() {
        // A `Force` on a retiring copy announces `service_abandoned` synchronously, and
        // that is the honest edge to release on: the thread is leaked, so the copy is
        // neither capacity nor removable. The pool forgets the member, keeps its index
        // taken, and sends **no** `Remove` — but is free to act again.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);

        h.autoscale.service_abandoned("bosse.1", "wedged");
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "a leaked thread's entry is never removed",
        );
        let pools = h.autoscale.pools();
        let pool = pools.get("bosse.0").expect("pool");
        assert_eq!(pool.retiring_index(), None, "the pool is released");
        assert_eq!(pool.minting, None, "and nothing was minting to begin with");
        assert!(!pool.members.contains_key(&1), "the member is forgotten");
        assert!(pool.taken.contains(&1), "its index stays reserved");
        drop(pools);

        // B3's second half: a wedged retire must not disable minting for the rest of the
        // run. Occupy the base and the pool grows again — around the poisoned index.
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.2".to_string(), "Start:bosse.2".to_string()]
        );
    }

    // --- the retire slot's bound: a stop that never settles ---------------------

    /// A base and two cooled spares, `bosse.2` given a strictly later idle stamp than
    /// `bosse.1` so the shed order is *proved* rather than resting on a `min_by_key` tie.
    /// The whole pool is cooled: at the tick after this, rule 6 wants `bosse.1`.
    fn two_cooled_spares(h: &Harness) {
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.autoscale.service_armed("bosse.2");
        // A bare `run_ok` on an already-idle member is swallowed by the poll guard, so
        // the later stamp is earned through a real run — a minute after the arms.
        h.clock.advance(Duration::from_secs(60));
        h.autoscale.run_started("bosse.2");
        h.autoscale.run_ok("bosse.2", Duration::ZERO);
        h.clock.advance(TEST_COOL_DOWN);
        let _ = h.drain();
    }

    #[test]
    fn a_retire_that_never_settles_expires_and_frees_the_pool() {
        // The freeze this change is about: a `Stop` is cooperative and open-ended, so a copy
        // whose run or `cleanup` never returns holds the retire slot — and on master
        // holds it for the rest of the daemon's life, with every later cool-down ignored.
        // The slot expires instead, and the pool sheds a *different* cooled spare while
        // the wedged one drains. Up to the boundary the one-at-a-time guarantee is
        // unchanged, and that leg is not vacuous: two members are idle and cooled, so
        // rule 6 would fire but for the gate.
        let h = Harness::new(POOLED);
        two_cooled_spares(&h);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(1));

        h.clock
            .advance(RETIRE_SETTLE_LIMIT - Duration::from_millis(1));
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "one retire at a time");
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(1));

        h.clock.advance(Duration::from_millis(1));
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.2".to_string()]);
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(2));
    }

    #[test]
    fn a_settled_retire_never_trips_the_expiry() {
        // The ordinary shrink is untouched by the bound: a retire that settles clears its
        // slot on its own drop edge, so a later tick has nothing to release however long
        // the daemon runs on.
        let home = tempfile::TempDir::new().unwrap();
        let h = Harness::logging(POOLED, home.path());
        two_cooled_spares(&h);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);

        h.autoscale.service_paused("bosse.1", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_string()]);
        {
            let pools = h.autoscale.pools();
            let pool = &pools["bosse.0"];
            assert_eq!(pool.retiring_index(), None, "the drop released the slot");
            assert!(!pool.taken.contains(&1), "and freed its index");
        }

        // Well past the point a *held* slot would have expired, the pool sheds its next
        // spare exactly as always — the positive control that this transcript is live and
        // current past the line a bogus expiry would sit on.
        h.clock.advance(RETIRE_SETTLE_LIMIT * 2);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.2".to_string()]);
        let log = daemon_log(home.path());
        assert!(
            log.contains("service bosse.2: retiring (idle past the cool-down)"),
            "the ordinary retire is narrated: {log}",
        );
        assert!(
            !log.contains("stop did not settle"),
            "and nothing expired: {log}",
        );
    }

    #[test]
    fn an_expired_retire_keeps_its_index_reserved() {
        // Releasing the slot must not release the *name*. The wedged copy is still live,
        // and `Insert` is a documented no-op on an existing name, so a mint onto its index
        // would silently wedge the pool — it keeps its index in `taken` and its
        // `Retiring` state, and the mint steps over it.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);

        // The base takes work while the copy hangs in its drain: no member is idle, which
        // is the exact load rule 5 exists for.
        h.autoscale.run_started("bosse.0");
        h.clock.advance(RETIRE_SETTLE_LIMIT);
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.2".to_string(), "Start:bosse.2".to_string()],
            "the mint takes a free index, and no control is re-sent to the wedged copy",
        );
        let pools = h.autoscale.pools();
        let pool = &pools["bosse.0"];
        assert!(pool.taken.contains(&1), "the wedged index stays reserved");
        assert_eq!(
            pool.members[&1],
            Member::Retiring,
            "and the wedged copy is never capacity again",
        );
    }

    #[test]
    fn an_expired_retire_is_narrated_once() {
        // A wedged pool says so — once per copy, on the edge, the treatment
        // `narrate_give_up` gives the mint side. A line per tick would bury the daemon
        // log at one a second for the rest of the run.
        let home = tempfile::TempDir::new().unwrap();
        let h = Harness::logging(POOLED, home.path());
        let said = |copy: &str| {
            daemon_log(home.path())
                .matches(&format!(
                    "service {copy}: stop did not settle (the pool may retire another copy)"
                ))
                .count()
        };
        two_cooled_spares(&h);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);

        // Neither copy ever parks. The first slot expires, and the pool sheds the second
        // spare on the very same tick.
        h.clock.advance(RETIRE_SETTLE_LIMIT);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.2".to_string()]);
        assert_eq!(said("bosse.1"), 1, "the release is narrated");

        // Five sixths of the second slot's bound, spent ticking: no repeat of the first
        // line, and nothing new to say yet.
        for _ in 0..5 {
            h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
            h.autoscale.tick();
        }
        assert_eq!(h.drain(), Vec::<String>::new());
        assert_eq!((said("bosse.1"), said("bosse.2")), (1, 0));

        // The second slot expires too — the positive control that ticks *after* the first
        // expiry still reach this transcript. Only the base is idle now, so the pool has
        // nothing left to shed, and it keeps quiet about both.
        h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
        h.autoscale.tick();
        for _ in 0..5 {
            h.clock.advance(TEST_COOL_DOWN);
            h.autoscale.tick();
        }
        assert_eq!(h.drain(), Vec::<String>::new(), "no spare left to retire");
        assert_eq!((said("bosse.1"), said("bosse.2")), (1, 1));
        // Named from the family, never from the pool's key: a sibling of `bosse.0` is
        // `bosse.1`, not `bosse.0.1`.
        let log = daemon_log(home.path());
        assert!(!log.contains("bosse.0.1"), "{log}");
    }

    #[test]
    fn a_failed_mint_is_narrated_under_the_copys_name() {
        // The `spawn failed` narration names the copy the mint was for — through the same
        // `sibling` rule a successful mint names it — and frees its index for the next
        // try. Driven through the one refusal a test reaches without breaking a build:
        // handles that were never attached.
        let home = tempfile::TempDir::new().unwrap();
        let h = Harness::logging_unattached(POOLED, home.path());
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();

        let log = daemon_log(home.path());
        assert!(
            log.contains("service bosse.1: spawn failed (the build handles are not attached)"),
            "{log}",
        );
        assert!(!log.contains("bosse.0.1"), "{log}");
        assert_eq!(h.drain(), Vec::<String>::new(), "nothing was sent");
        assert!(
            !h.autoscale.pools()["bosse.0"].taken.contains(&1),
            "the failed mint's index is free again",
        );
    }

    #[test]
    fn the_expiry_boundary_is_measured_from_the_commit() {
        // The stamp is `commit_retire`'s own clock read and nothing else. A slot whose
        // instant a passing tick refreshed would re-introduce the freeze in slow motion —
        // the boundary receding by a tick on every tick.
        let h = Harness::new(POOLED);
        two_cooled_spares(&h);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);

        // Five sixths of the bound, spent ticking and folding unrelated edges: the base
        // runs and falls idle again between every tick.
        for _ in 0..5 {
            h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
            h.autoscale.run_started("bosse.0");
            h.autoscale.run_ok("bosse.0", Duration::ZERO);
            h.autoscale.tick();
            assert_eq!(
                h.drain(),
                Vec::<String>::new(),
                "the slot is held right up to the boundary",
            );
        }

        // And the last sixth lands exactly on the boundary the commit set.
        h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.2".to_string()]);
    }

    #[test]
    fn stopping_the_base_parks_the_pool_without_dropping_it() {
        // An operator stopping the base parks the pool: no new mints, no `Remove` and no
        // card pull for the base itself, and the ephemerals retire on their own clocks.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let _ = h.drain();
        h.autoscale.service_paused("bosse.0", true);
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "the base is never removed or un-carded",
        );
        h.autoscale.run_started("bosse.1");
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "a parked pool never grows");

        // A copy that is working when its base parks is never killed mid-unit, however
        // long the clock has run past the cool-down: busy is busy.
        h.clock.advance(TEST_COOL_DOWN * 2);
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "a busy copy finishes its run"
        );

        // Its run ends and its idle spell starts here, so the next tick is still early.
        h.autoscale.run_ok("bosse.1", Duration::ZERO);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "the idle clock restarted");

        // And once it has read idle for the whole cool-down, it retires on its own clock
        // — the sentence this test's own comment has always made.
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);
    }

    #[test]
    fn stopping_the_base_drains_its_pool_one_copy_per_tick() {
        // The operator's end state: one stopped base and nothing left polling. Two copies
        // armed a minute apart, the base stopped, then the clock run past the cool-down —
        // the pool sheds the colder copy first, one per tick, down to the last one, and
        // the base is never stopped, removed or un-carded on the way.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.clock.advance(Duration::from_secs(60));
        h.autoscale.service_armed("bosse.2");
        let _ = h.drain();

        h.autoscale.service_paused("bosse.0", true);
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "the base is never stopped, removed or un-carded",
        );

        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Stop:bosse.1".to_string()],
            "the copy that has idled longest goes first",
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "one copy at a time");

        // Its terminal edge drops it and frees its index, exactly as an ordinary retire's
        // second half does.
        h.autoscale.service_paused("bosse.1", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_string()]);

        // A minute more, so the last copy is strictly past its cool-down rather than
        // sitting on the inclusive boundary — that boundary is `a_second_idle_copy_is_
        // retired_only_after_the_cool_down`'s business.
        h.clock.advance(Duration::from_secs(60));
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Stop:bosse.2".to_string()],
            "including the last copy: a parked pool keeps no spare warm",
        );
        h.autoscale.service_paused("bosse.2", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.2".to_string()]);

        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "and then it is done");
        assert!(
            h.members("bosse.0").is_empty(),
            "nothing is left polling: {:?}",
            h.members("bosse.0"),
        );
        assert!(
            h.autoscale.pools().contains_key("bosse.0"),
            "the pool itself stays, ready for the operator's `s`",
        );
    }

    #[test]
    fn an_operator_stopping_an_ephemeral_drops_it_on_the_same_edge() {
        // The retire's drop edge is not special-cased to the controller's own `Stop`:
        // whoever stopped the copy, a stopped ephemeral is dropped and its index freed.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let _ = h.drain();
        h.autoscale.service_paused("bosse.1", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_string()]);
        assert_eq!(h.members("bosse.0"), vec![(0, h.members("bosse.0")[0].1)]);

        // The index came back: the next mint reuses it rather than skipping to 2.
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_string(), "Start:bosse.1".to_string()],
        );
    }

    #[test]
    fn a_crashed_mint_is_dropped_only_on_the_settle_edge() {
        // An init fault announces `service_crashed` **twice** — once from the crashing
        // thread, while the supervisor entry is still `Running` and its `cleanup` has not
        // run, and again once `finish_stop` has parked the entry `Stopped`. `Remove` acts
        // from `Stopped` alone, so dropping on the first edge would silently no-op the
        // removal (leaving the entry behind forever) and pull the card mid-`cleanup`.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_string(), "Start:bosse.1".to_string()],
        );

        // Edge one: the crash itself. Nothing is removed; the member is `Crashed`, which
        // is not capacity, and the pool is released for its next decision.
        h.autoscale.service_crashed("bosse.1", "init failed");
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "a `Remove` here would land on a `Running` entry and no-op",
        );
        assert_eq!(h.members("bosse.0")[1], (1, Member::Crashed));

        // Edge two: the settle, once the entry is parked `Stopped`. Now it drops.
        h.autoscale.service_crashed("bosse.1", "init failed");
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_string()]);
        assert_eq!(h.members("bosse.0").len(), 1, "the crashed copy is gone");
    }

    #[test]
    fn three_crashed_mints_stop_the_pool_from_trying() {
        // The card's edge — "if mints keep crashing, the pool stops trying, loudly" —
        // driven through the real fold: each crashed mint spends one of the pool's three
        // tries, and the fourth tick decides nothing at all.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        for attempt in 1..=MINT_CRASH_LIMIT {
            h.autoscale.tick();
            assert_eq!(
                h.drain(),
                vec!["Insert:bosse.1".to_string(), "Start:bosse.1".to_string()],
                "attempt {attempt} must still mint",
            );
            // Both edges, so the crashed copy is fully dropped and its index freed.
            h.autoscale.service_crashed("bosse.1", "init failed");
            h.autoscale.service_crashed("bosse.1", "init failed");
            let _ = h.drain();
        }
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "a pool that cannot mint stops trying",
        );
    }

    // --- the order splice -------------------------------------------------------

    #[test]
    fn the_pool_order_splices_each_ephemeral_in_after_its_base() {
        // Read by the mint's card frame and by every reload broadcast. An ephemeral
        // appears in no config, so an order built from `config.services` alone ranks it
        // last — one unrelated reload would then sweep the whole pool to the bottom of
        // the dashboard.
        let config = load_src(
            r#"import "core"; import "core:interval"

            alpha :: service(interval) {
              every 1h
              on_run(run: core.Run) {
                $ x
              }
            }

            bosse :: service(interval) {
              every 1h; instances auto
              on_run(run: core.Run) {
                $ x
              }
            }

            zulu :: service(interval) {
              every 1h
              on_run(run: core.Run) {
                $ x
              }
            }
            "#,
        );
        let mut live = BTreeMap::new();
        live.insert("bosse.0".to_string(), BTreeSet::from([1, 2]));
        assert_eq!(
            pool_order(&config, &live),
            ["alpha", "bosse.0", "bosse.1", "bosse.2", "zulu"],
        );
        // With no live copy the order is exactly config order — the pre-pool behaviour.
        assert_eq!(
            pool_order(&config, &BTreeMap::new()),
            ["alpha", "bosse.0", "zulu"],
        );
    }

    #[test]
    fn the_live_order_reads_the_pool_table_and_the_mint_counts_itself() {
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let config = h.autoscale.config();
        assert_eq!(h.autoscale.live_order(&config), ["bosse.0", "bosse.1"]);
        // A minted copy joins the table only when it **arms**, so the order its own
        // `Meta::Spawned` ships has to count it explicitly — otherwise the brand-new card
        // is the one name the order omits, and `config_order_rank` sweeps it to the
        // bottom of the dashboard: exactly what the splice exists to prevent.
        assert_eq!(
            h.autoscale.minting_order(&config, "bosse.0", 2),
            ["bosse.0", "bosse.1", "bosse.2"],
        );
    }

    // --- the mint's copy --------------------------------------------------------

    #[test]
    fn a_minted_copy_is_the_base_renamed_and_re_indexed() {
        // The copy differs from its base in exactly three ways: its name (through the
        // shared rule), its `AFKD_INSTANCE`, and its cleared `pool` — a copy is not a
        // base and must never be pooled itself. Everything else is the base's, verbatim.
        let config = load_src(POOLED);
        let base = &config.services[0];
        let copy = instance_copy(base, 3);
        assert_eq!(copy.name, "bosse.3");
        assert_eq!(copy.pool, None);
        assert_eq!(base.pool, Some(PoolSpec::Auto));
        let env = |svc: &Service, key: &str| {
            svc.env
                .iter()
                .find(|b| b.name == key)
                .map(|b| b.value.clone())
        };
        assert_eq!(env(&copy, ENV_INSTANCE).as_deref(), Some("3"));
        assert_eq!(env(base, ENV_INSTANCE).as_deref(), Some("0"));
        assert_eq!(env(&copy, "AFKD_INSTANCE_COUNT"), None);
        assert_eq!(copy.trigger, base.trigger);
        assert_eq!(copy.on_trigger, base.on_trigger);
        assert_eq!(copy.init, base.init);
        assert_eq!(copy.cleanup, base.cleanup);
        assert_eq!(copy.line, base.line);
        assert_eq!(copy.root, base.root);
        assert_eq!(copy.env.len(), base.env.len());
    }

    /// The shape at fault: a pooled groomer beside a plain
    /// builder and a longer-named third service — mixed trigger kinds, package-qualified
    /// names, and a pooled base whose name is **shorter** than the daemon's longest,
    /// which is the column a copy has to pad up to. Every trigger builds hermetically
    /// (ADR-0010). The packages sort, import and declare in one order, so config order is
    /// `selfdev.discuss.0`, `selfdev.implement`, `ship.nightly_release` however the loader
    /// walks them.
    const BOARD: [(&str, &str); 3] = [
        ("daemon.afkd", "\n\nimport \"selfdev\"\nimport \"ship\"\n"),
        (
            "selfdev/board.afkd",
            r#"import "core"; import "core:interval"; import "core:manual"

            discuss :: service(manual) {
              instances auto
              on_run(run: core.Run) {
                $ true
              }
            }

            implement :: service(interval) {
              every 1h
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        ),
        (
            "ship/board.afkd",
            r#"import "core"; import "core:interval"

            nightly_release :: service(interval) {
              every 1h
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        ),
    ];

    /// The copy the pool would mint next off [`BOARD`]'s pooled base.
    fn board_copy(config: &Config, index: usize) -> Service {
        let base = config
            .services
            .iter()
            .find(|s| s.name == "selfdev.discuss.0")
            .expect("the pooled base");
        instance_copy(base, index)
    }

    #[test]
    fn a_mints_config_keeps_every_sibling_on_the_roster() {
        // The regression this exists for. The roster is the whole of what a claim-bearing
        // trigger's park-owner gate tests an `[afkd-park] service=<name>` marker against: a name
        // **on** it is a sibling's, left alone; a name **off** it is orphaned — renamed
        // or deleted — so the card is narrated as abandoned and taken, badge and all.
        // Built against a config holding only itself, a copy's roster is one name and
        // every sibling's parked card reads as free.
        let config = load_tree(&BOARD);
        let copy = board_copy(&config, 1);
        let roster = crate::service_roster(&mint_config(&config, &copy));
        assert_eq!(
            roster,
            [
                "selfdev.discuss",
                "selfdev.implement",
                "ship.nightly_release"
            ],
            "the copy's build sees the whole daemon, in config order, and its own pool \
             only as its base — never the `.1` spelling, which no marker carries",
        );
        // And the orphan branch keeps its case: a marker naming a service this config
        // genuinely no longer runs is still off the roster, so the widening cannot have
        // passed by making the roster match everything.
        assert!(
            !roster.iter().any(|n| n == "selfdev.retired"),
            "a service the config does not run stays off the roster: {roster:?}",
        );
    }

    #[test]
    fn mint_config_replaces_a_service_already_under_the_copys_name() {
        // The `instances N → auto` collision: an expansion can already occupy the `.N`
        // name the pool is about to mint. Splicing must **replace** that entry in place,
        // not append a second one — a duplicate name would build twice and show up on
        // the roster twice.
        let config = load_tree(&BOARD);
        let copy = board_copy(&config, 1);
        let occupied = {
            let mut cfg = config.clone();
            let mut squatter = cfg.services[1].clone(); // the interval-triggered builder
            squatter.name = copy.name.clone();
            cfg.services.insert(1, squatter);
            cfg
        };
        let spliced = mint_config(&occupied, &copy);
        assert_eq!(
            spliced.services.len(),
            occupied.services.len(),
            "replaced, not appended",
        );
        let names: Vec<&str> = spliced.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "selfdev.discuss.0",
                "selfdev.discuss.1",
                "selfdev.implement",
                "ship.nightly_release"
            ],
            "the occupied slot keeps its position",
        );
        assert_eq!(
            spliced.services[1], copy,
            "and holds the minted copy — the pooled base's trigger and env — rather \
             than the service that was sitting under the name",
        );
        // The append case, for contrast: with the name free the copy lands last.
        let appended = mint_config(&config, &copy);
        assert_eq!(appended.services.len(), config.services.len() + 1);
        assert_eq!(appended.services.last(), Some(&copy));
    }

    #[test]
    fn build_selected_builds_exactly_the_named_service() {
        // The half of the split that *does* narrow: a mint constructs one recipe, so no
        // other service's trigger factory re-runs (a `webhook` re-registering its id
        // against the process-global bind registry, an `fswatch` re-opening its
        // watches). The wrapper cannot drift from it — the same config through
        // `build_services` still builds every service, in config order.
        let config = load_tree(&BOARD);
        let providers = ProviderRegistry::builtin();
        let build = |only: Option<&str>, config: &Config| {
            crate::build_selected(
                &providers,
                config,
                only,
                &ChildProcessGroups::new(),
                &ActiveRuns::new(),
                &QueueRegistry::new(),
                None,
                None,
                LogFormat::Console,
            )
            .expect("the build is clean")
            .iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
        };
        assert_eq!(
            build(Some("selfdev.implement"), &config),
            ["selfdev.implement"]
        );
        assert_eq!(
            build(None, &config),
            [
                "selfdev.discuss.0",
                "selfdev.implement",
                "ship.nightly_release"
            ],
            "no selector still builds the whole config",
        );
        let copy = board_copy(&config, 1);
        let cfg = mint_config(&config, &copy);
        assert_eq!(
            build(Some(&copy.name), &cfg),
            ["selfdev.discuss.1"],
            "the mint's own call: the whole config in, one copy out",
        );
        assert!(
            build(Some("selfdev.retired"), &cfg).is_empty(),
            "a selector matching nothing builds nothing — the input to the mint's \
             `the build yielded no service` refusal",
        );
    }

    #[test]
    fn a_minted_copy_pads_its_name_column_to_its_longest_sibling() {
        // The second fact a narrowed config got wrong: the `[name]` console column is
        // the longest name across the **whole** config, so a copy built against a
        // one-service config padded to its own name (`"selfdev.discuss.1".len()`, three
        // short of this fixture's column) and its message text started left of every
        // sibling's.
        let config = load_tree(&BOARD);
        let copy = board_copy(&config, 1);
        let width = crate::name_width(&mint_config(&config, &copy));
        assert_eq!(
            width,
            crate::name_width(&config),
            "the copy is shorter than `ship.nightly_release`, so it changes no column",
        );
        let label = |name: &str, width: usize| {
            String::from_utf8(
                crate::service_prefix(false, name, width)
                    .as_bytes()
                    .to_vec(),
            )
            .expect("ascii")
        };
        assert_eq!(
            label(&copy.name, width).len(),
            label("ship.nightly_release", crate::name_width(&config)).len(),
            "the copy's closing bracket lands in its longest sibling's column: {:?}",
            label(&copy.name, width),
        );
    }

    #[test]
    fn run_ticks_returns_when_its_token_is_flipped() {
        // The tick thread is joined right after the supervisor drains, so it must return
        // on the stop and not outlive the run.
        let h = Harness::new(POOLED);
        let stop = StopToken::new();
        stop.stop();
        h.autoscale.run_ticks(&stop);
    }

    // --- The reload hand-off ----------------------------------------------

    /// Reconcile `old` onto `new` with `running` marked running, through the **real**
    /// `reconcile` — so the verdict the hand-off reads is the one the daemon computes,
    /// not a hand-built struct.
    fn reconcile_of(old: &Config, new: &Config, running: &HashSet<String>) -> Reconcile {
        let cor = crate::reconcile::ConfigOfRecord {
            config: old.clone(),
            ..Default::default()
        };
        crate::reconcile::reconcile(&cor, new, running, &crate::factories::BuiltinSchema)
    }

    /// Hand `h`'s controller a reload of `POOLED` onto `new_src`, with `bosse` and
    /// `bosse.1` running.
    fn reload_onto(h: &Harness, new_src: &str) -> Config {
        let new = load_src(new_src);
        let running: HashSet<String> = ["bosse.0", "bosse.1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let result = reconcile_of(&h.autoscale.config(), &new, &running);
        h.autoscale.on_reload(&new, &result, &running);
        new
    }

    /// A pool with its base and one grown copy both armed and idle.
    fn grown() -> Harness {
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let _ = h.drain();
        h
    }

    #[test]
    fn the_pools_own_controls_never_fan_out_over_the_family() {
        // Why ADR-0047 #8's fan-out is opt-in on the **envelope** and never inferred from
        // the variant: the controller's own verbs are the same `Stop`/`Start` an operator
        // sends. A blind fan-out on `Stop` would tear the whole pool down on one retire and
        // desynchronize the slot bookkeeping; a fanned `Start` would arm every copy off one
        // copy's recipe. So every request the pool makes — the `Insert`/`Start` of a mint,
        // the `Stop` of a retire, the `Remove` of its drop — is addressed at exactly one
        // copy, and never at the base.
        let h = grown();
        let labels = |sent: &[(String, ControlScope)]| {
            sent.iter().map(|(l, _)| l.clone()).collect::<Vec<_>>()
        };

        // A mint: both live members are occupied, so the pool grows a copy of its own name.
        h.autoscale.run_started("bosse.0");
        h.autoscale.run_started("bosse.1");
        h.autoscale.tick();
        let mut sent = h.drain_scoped();
        assert_eq!(labels(&sent), ["Insert:bosse.2", "Start:bosse.2"]);
        h.autoscale.service_armed("bosse.2");

        // Then `retire_all` — the one policy whose `Stop` could plausibly name the base,
        // since it drains the pool whatever the copies are doing.
        reload_onto(
            &h,
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {
              every     5m
              instances auto
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        );
        for _ in 0..2 {
            h.autoscale.tick();
            for (label, scope) in h.drain_scoped() {
                // Settle each stop on the spot, so the next retire is free to start.
                if let Some(name) = label.strip_prefix("Stop:") {
                    h.autoscale.service_paused(name, true);
                }
                sent.push((label, scope));
            }
            sent.extend(h.drain_scoped());
        }
        assert_eq!(
            labels(&sent)[2..],
            [
                "Stop:bosse.1",
                "Remove:bosse.1",
                "Stop:bosse.2",
                "Remove:bosse.2"
            ],
            "the pool sheds one chosen copy at a time",
        );
        for (label, scope) in &sent {
            assert_eq!(
                *scope,
                ControlScope::One,
                "{label} must address one service"
            );
            assert!(
                !label.ends_with(":bosse.0"),
                "the pool's own verb never names the base: {label}",
            );
        }
    }

    #[test]
    fn a_reload_that_edits_the_base_drains_the_pool() {
        // An ephemeral clones a recipe that no longer exists, and a fresh mint beats
        // staging one — so a base whose definition drifted retires its copies, whatever
        // they are doing and whatever their clocks say. (The base itself stays stale until
        // the operator restarts it: ADR-0028, unchanged here.)
        let h = grown();
        reload_onto(
            &h,
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {
              every     5m
              instances auto
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);
    }

    #[test]
    fn an_unrelated_reload_leaves_a_live_pool_alone() {
        // The common case: a reload that touches another service must not disturb a pool
        // in flight — no stop, no mint, and no drop of a card the config never mentions.
        let h = grown();
        reload_onto(
            &h,
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {
              every     50ms
              instances auto
              on_run(run: core.Run) {
                $ true
              }
            }

            other :: service(interval) {
              every 9m
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        );
        h.clock.advance(TEST_COOL_DOWN / 2);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new());
        assert_eq!(h.members("bosse.0").len(), 2, "both copies still stand");
    }

    #[test]
    fn a_reload_that_drops_auto_forgets_the_pool_and_touches_nothing_running() {
        // The service stopped being a pool: whatever runs under a copy name is now
        // ordinary reconcile's business (it is in the new config, so it is `adopted` +
        // `stale`, restaged and marked 🕸️ — not the controller's to stop). The controller
        // forgets the pool and sends nothing, ever again.
        let h = grown();
        let new = reload_onto(
            &h,
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {
              every     50ms
              instances 2
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        );
        assert!(h.autoscale.pools().is_empty(), "the pool is forgotten");
        h.clock.advance(TEST_COOL_DOWN * 10);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new());
        // …and `bosse.1` is a configured service now, so its card is no longer spliced —
        // named once, by the config that declares it. This is why `headless_reload` reads
        // `live_order` *after* the hand-off: read before it, the forgotten pool would still
        // splice the copy and the broadcast order would carry the name twice.
        assert_eq!(h.autoscale.live_order(&new), ["bosse.0", "bosse.1"]);
    }

    #[test]
    fn a_drained_pool_grows_again_on_the_reloaded_recipe() {
        // The other half of `retire_all`: the forced drain is a one-off, not a permanent
        // freeze. Once the last ephemeral is gone the flag clears and the pool grows
        // again — this time minting from the config the reload installed.
        let h = grown();
        reload_onto(
            &h,
            r#"import "core"; import "core:interval"

            bosse :: service(interval) {
              every     5m
              instances auto
              on_run(run: core.Run) {
                $ true
              }
            }
            "#,
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);
        h.autoscale.service_paused("bosse.1", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_string()]);

        // The base goes busy again: a new copy is minted, and it carries the **new**
        // recipe (the reloaded 5m cadence), because the mint reads the config-of-record
        // the hand-off swapped in.
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_string(), "Start:bosse.1".to_string()],
            "a drained pool must grow again",
        );
        // …and it mints from the config the hand-off swapped in, not the boot one: the
        // base the copy is cloned off now carries the reloaded 5m cadence.
        let config = h.autoscale.config();
        let base = config
            .services
            .iter()
            .find(|s| s.name == "bosse.0")
            .expect("the base");
        assert!(
            format!("{:?}", base.trigger.settings).contains("5m"),
            "the config-of-record is the reloaded one: {:?}",
            base.trigger.settings,
        );
    }

    #[test]
    fn a_base_that_left_the_config_drains_its_pool() {
        // The copies clone a recipe that is gone entirely, so they are drained — while the
        // base itself is reconcile's orphan (it keeps running and will not re-arm), not
        // the pool's to stop.
        let h = grown();
        reload_onto(
            &h,
            "import \"core\"; import \"core:interval\"\n\nother :: service(interval) {\n  every 9m\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_string()]);
        // The base is never a retire target, however the reload went — and unlike a
        // base-*edit* drain, this pool stays inert once emptied: there is no base left to
        // mint from, so it never grows again.
        h.autoscale.service_paused("bosse.1", true);
        let _ = h.drain();
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new());
    }

    #[test]
    fn a_newly_auto_service_gets_a_pool_that_cannot_collide_with_its_live_copies() {
        // The `instances N → auto` edit: the previous config's copies are still running
        // under the very names the fresh pool would mint, and `Insert` is a documented
        // no-op on an existing name — so a mint onto one would silently wedge the pool.
        // The fresh pool's `taken` is pre-loaded from the running set and the new config.
        let h = Harness::new(
            "import \"core\"; import \"core:interval\"\n\nbosse :: service(interval) {\n  every 50ms\n  instances 2\n  \
             on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        );
        assert!(h.autoscale.pools().is_empty(), "a fixed count is no pool");
        let new = load_src(POOLED);
        let running: HashSet<String> = ["bosse.0", "bosse.1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let result = reconcile_of(&h.autoscale.config(), &new, &running);
        h.autoscale.on_reload(&new, &result, &running);

        // `bosse.1` is live but is not the pool's member — the pool steps over it.
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.2".to_string(), "Start:bosse.2".to_string()],
            "the mint skips the live `bosse.1`",
        );
    }

    // --- End to end over a real supervisor ---------------------------------

    /// Create a FIFO at `path` — the blocking rendezvous these tests sequence on instead
    /// of sleeping (an `open` for read parks until a writer arrives, and vice versa).
    fn mkfifo(path: &std::path::Path) {
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("no NUL");
        // SAFETY: `c_path` is a live NUL-terminated path under the test's own `TempDir`;
        // `mkfifo` only reads it and returns an error code we check.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo {}", path.display());
    }

    /// The member is folded `Idle` — the pool's capacity, and the only state carrying the
    /// clock rule 6 reads. For [`PoolRun::wait_member`].
    fn folded_idle(member: Option<Member>) -> bool {
        matches!(member, Some(Member::Idle { .. }))
    }

    /// The member is folded `Busy` — what rule 5 needs of *every* live member before it
    /// will mint. For [`PoolRun::wait_member`].
    fn folded_busy(member: Option<Member>) -> bool {
        member == Some(Member::Busy)
    }

    /// The member is folded `Queued` — parked at a lane's door, which is neither capacity
    /// nor something rule 5 may mint against. For [`PoolRun::wait_member`].
    fn folded_queued(member: Option<Member>) -> bool {
        member == Some(Member::Queued)
    }

    /// The member left the pool table: the terminal stop edge's fold, which for index 0 is
    /// the parked base rule 3 reads. For [`PoolRun::wait_member`].
    fn dropped(member: Option<Member>) -> bool {
        member.is_none()
    }

    /// A real supervisor over an `instances auto` config, with the pool controller wired
    /// in exactly as `run_headless` wires it: the controller decorates the observer, is
    /// the reporter every built service reports through, and holds the run's retained
    /// build handles. What the test drives is production wiring, not a stand-in.
    ///
    /// The runs that assert on, or park in, a stopped copy's `cleanup` load v1: a v2
    /// `on_stop` runs under the stop token that ended its service, and the evaluator checks
    /// that token before every statement, so a stopped copy's `on_stop` faults `stopped` at
    /// its first line and never runs.
    struct PoolRun {
        autoscale: Arc<Autoscale>,
        control: ControlSender,
        events: Arc<afkd_engine::testutil::RecordingReporter>,
        clock: Arc<ManualClock>,
        inbox: Arc<crate::headless::InterruptInbox>,
        handle: std::thread::JoinHandle<afkd_engine::supervisor::Shutdown>,
        home: tempfile::TempDir,
    }

    impl PoolRun {
        fn start(config: Config, home: tempfile::TempDir) -> Self {
            let clock = ManualClock::new();
            let daemon = Arc::new(DaemonLog::start(
                home.path(),
                LogFormat::Console,
                Arc::new(afkd_system::SystemLogClock::new()),
            ));
            let status = Arc::new(HeadlessReporter::new(
                Arc::new(crate::headless::InterruptInbox::new()),
                Arc::new(SignalListener::install().expect("install")),
                Arc::clone(&daemon),
            ));
            let names: Vec<String> = config.services.iter().map(|s| s.name.clone()).collect();
            status.set_status(Arc::new(StatusHandle::new(
                home.path().join("status.json"),
                &home.path().join("afkd.conf"),
                &names,
            )));
            let events =
                Arc::new(afkd_engine::testutil::RecordingReporter::new().recording_stopping());
            let (control, control_rx) = control_channel();
            let autoscale = Autoscale::install(
                Arc::clone(&events) as Arc<dyn Reporter>,
                Arc::clone(&status),
                control.clone(),
                daemon,
                None,
                Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
                TEST_COOL_DOWN,
                Arc::new(config.clone()),
            );
            let observer = Arc::clone(&autoscale) as Arc<dyn Reporter>;
            let (process_groups, active_runs, queues, services) = match crate::build_first(
                &ProviderRegistry::builtin(),
                &config,
                None,
                Some(Arc::clone(&observer)),
                LogFormat::Console,
            )
            .expect("builds")
            {
                crate::FirstBuild::Ready {
                    process_groups,
                    active_runs,
                    queues,
                    services,
                } => (process_groups, active_runs, queues, services),
                crate::FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
            };
            autoscale.attach_build(
                Arc::new(ProviderRegistry::builtin()),
                Arc::clone(&process_groups),
                Arc::clone(&active_runs),
                Arc::clone(&queues),
                LogFormat::Console,
            );
            let inbox = Arc::new(crate::headless::InterruptInbox::new());
            let supervisor = afkd_engine::supervisor::Supervisor::new(services)
                .with_reporter(observer)
                .with_control(Some(control_rx))
                .with_active_runs(Arc::clone(&active_runs));
            let signals: Arc<dyn afkd_engine::interrupt::SignalSource + Send + Sync> =
                Arc::clone(&inbox) as Arc<dyn afkd_engine::interrupt::SignalSource + Send + Sync>;
            let groups = Arc::clone(&process_groups);
            let handle =
                std::thread::spawn(move || supervisor.run(signals, groups.as_ref(), &|_| {}));
            Self {
                autoscale,
                control,
                events,
                clock,
                inbox,
                handle,
                home,
            }
        }

        fn wait_for(&self, needle: &str) {
            assert!(
                self.events.wait_for(needle, Duration::from_secs(15)),
                "timed out waiting for {needle:?}; saw {:?}",
                self.events.snapshot(),
            );
        }

        fn status_names(&self) -> Vec<String> {
            let raw = std::fs::read_to_string(self.home.path().join("status.json")).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            parsed["services"]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|e| e["name"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        }

        /// Spin until `cond` holds, bounded so a regression fails rather than wedging.
        /// The fold does its drop **after** the wrapped reporter has recorded the event a
        /// `wait_for` returns on, so the two are not the same instant.
        fn wait_until(&self, what: &str, cond: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !cond(self) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Wait until the pool table itself — the state [`decide`] reads — shows
        /// copy `index` folded to a member `want` accepts.
        ///
        /// This is what every `clock.advance` and every `tick()` below is sequenced on.
        /// A bare [`Self::wait_for`] returns on the *recorded* event, which is strictly
        /// earlier: the decorator forwards to `inner` before it folds, in every method
        /// these fixtures wait on (`service_armed`, `service_stopping`, `run_started`,
        /// `run_ok`), so an `advance` or a `tick` sequenced on the record alone can land
        /// in the gap — stamping an idle spell with the *advanced* now (the cool-down then
        /// never trips), or letting a member still folded `Idle`/`Busy` answer the rule.
        /// Built on [`Self::wait_until`], so the 15 s bound and the failure message stay
        /// one implementation; `what` must name the member *and* the state, since that is
        /// all the panic prints.
        fn wait_member(
            &self,
            what: &str,
            base: &str,
            index: usize,
            want: impl Fn(Option<Member>) -> bool,
        ) {
            self.wait_until(what, |run| {
                want(
                    run.autoscale
                        .pools()
                        .get(base)
                        .and_then(|pool| pool.members.get(&index))
                        .copied(),
                )
            });
        }

        fn daemon_log(&self) -> String {
            std::fs::read_to_string(self.home.path().join(crate::paths::DAEMON_LOG_FILENAME))
                .expect("the daemon log exists")
        }
    }

    /// The whole life of one grown copy, over a real supervisor: a base held busy grows
    /// `bosse.1`, which **arms and runs its `init`**; it is listed in `afkd status`; both
    /// fall idle, the cool-down passes, and it is stopped — running its `cleanup` — and
    /// then dropped from the status snapshot and from the supervisor's table. Every spawn
    /// and retire is narrated with its reason.
    ///
    /// The base is wedged on a FIFO rather than a sleep, so "no copy is idle" is a fact at
    /// the moment the tick decides, not a timing hope.
    ///
    /// Deterministic on the same terms as its siblings below: `every "1h"` plus
    /// [`ServiceControl::Run`] instead of a beat — [`afkd_engine::trigger::IntervalTrigger`]
    /// anchors its deadline *before* the first wait and a forced run re-anchors it a fresh hour
    /// out — strictly *further* from running, never nearer — and the [`ManualClock`] is handed to
    /// [`Autoscale::install`] alone while `crate::build_first` builds the services on the system
    /// clock, so `clock.advance` provokes no beat. Nothing therefore runs on its own, and no stray `run_ok` can
    /// re-stamp an idle spell between an `advance` and a `tick`. The guards are
    /// per-instance (`hold-$AFKD_INSTANCE`), so only the copy the test has made a FIFO for
    /// ever blocks.
    #[test]
    fn a_busy_base_grows_a_copy_that_inits_serves_and_retires() {
        let home = tempfile::TempDir::new().unwrap();
        let work = home.path().to_path_buf();
        let (ready, hold) = (work.join("ready-0"), work.join("hold-0"));
        mkfifo(&ready);
        mkfifo(&hold);
        let run = PoolRun::start(
            v1::load_src(&format!(
                r#"
                runs_dir "{work}/runs"
                service bosse {{
                  instances auto
                  work_dir "{work}"
                  trigger interval {{ every "1h" }}
                  init {{ run_cmd "touch init-$AFKD_INSTANCE.marker" }}
                  run {{
                    if run_cmd "test -p hold-$AFKD_INSTANCE" {{
                      run_cmd "exec 3>ready-$AFKD_INSTANCE && read _ < hold-$AFKD_INSTANCE"
                    }}
                  }}
                  cleanup {{ run_cmd "touch cleanup-$AFKD_INSTANCE.marker" }}
                }}
                "#,
                work = work.display(),
            )),
            home,
        );
        run.wait_for("armed:bosse.0");
        assert!(
            run.home.path().join("init-0.marker").exists(),
            "the base ran its own init with AFKD_INSTANCE=0",
        );

        // Wedge the base's run: opening the read end returns exactly when the child is
        // live, so the pool provably has no idle copy when the tick below decides. The
        // *fold* is later than the child, though, so the mint waits on the table too —
        // a base still folded `Idle` is a spare, and rule 5 would decline.
        run.control.send(ServiceControl::Run {
            name: "bosse.0".into(),
        });
        let ready_end = std::fs::File::open(&ready).expect("open the ready FIFO");
        run.wait_member("`bosse.0` to fold busy", "bosse.0", 0, folded_busy);
        run.autoscale.tick();

        // The mint armed and ran **its own** `init`, under its own instance index.
        run.wait_for("armed:bosse.1");
        assert!(
            run.home.path().join("init-1.marker").exists(),
            "the minted copy ran its init with AFKD_INSTANCE=1",
        );
        assert!(
            run.status_names().contains(&"bosse.1".to_string()),
            "`afkd status` lists the grown copy: {:?}",
            run.status_names(),
        );

        // Release the wedged run; both copies fall idle, and the clock crosses the
        // cool-down. Waiting for the *folds* before the advance is what makes the
        // cool-down real: the idle spells are then stamped with the pre-advance now, so
        // the tick sees the full `TEST_COOL_DOWN` elapsed rather than zero.
        release(&hold);
        run.wait_for("run_ok:bosse.0");
        // The wedged child's write end closes with it, so this returns once it is gone.
        drain_to_eof(ready_end);
        run.wait_member("`bosse.0` to fold idle", "bosse.0", 0, folded_idle);
        run.wait_member("`bosse.1` to fold idle", "bosse.0", 1, folded_idle);
        run.clock.advance(TEST_COOL_DOWN);
        run.autoscale.tick();

        // Stopped cooperatively — so its `cleanup` ran — then dropped: out of the status
        // snapshot, and out of the supervisor's table.
        run.wait_for("paused:bosse.1:true");
        assert!(
            run.home.path().join("cleanup-1.marker").exists(),
            "the retiring copy ran its cleanup before it parked",
        );
        run.wait_until("the retired copy to leave `afkd status`", |run| {
            !run.status_names().contains(&"bosse.1".to_string())
        });

        // The `Remove` really emptied the table: a `Start` on the name arms nothing. The
        // base's own stop is the FIFO barrier that proves the `Start` was dispatched
        // first — one supervisor loop dispatches the control stream in order.
        run.control.send(ServiceControl::Start {
            name: "bosse.1".into(),
            recipe: None,
        });
        run.control.send(ServiceControl::Stop("bosse.0".into()));
        run.wait_for("paused:bosse.0:true");
        assert_eq!(
            run.events
                .snapshot()
                .iter()
                .filter(|e| *e == "armed:bosse.1")
                .count(),
            1,
            "the removed copy never armed again",
        );

        // Both halves are narrated with their reasons (ADR-0065).
        run.wait_until("the drop to be narrated", |run| {
            run.daemon_log().contains("service bosse.1: dropped")
        });
        let log = run.daemon_log();
        assert!(
            log.contains("service bosse.1: spawned (no idle copy left in the pool)"),
            "the spawn is narrated with its reason: {log}",
        );
        assert!(
            log.contains("service bosse.1: retiring (idle past the cool-down)"),
            "the retire is narrated with its reason: {log}",
        );
        assert!(
            log.contains("service bosse.1: dropped (pool retired)"),
            "the drop is narrated: {log}",
        );

        run.inbox.raise(Interrupt::Signal);
        let _ = run.handle.join();
    }

    /// Open `path` for writing and push one line through it, releasing whatever child is
    /// parked on the read end. Blocks until that reader arrives, so it is a rendezvous
    /// too — the write half of the FIFO handshake [`mkfifo`] sets up.
    fn release(path: &std::path::Path) {
        use std::io::Write;
        let mut w = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let _ = w.write_all(b"go\n");
    }

    /// Read `handle` to EOF — which arrives exactly when the child holding the write end
    /// exits — and drop it, so the FIFO is free for the next rendezvous.
    fn drain_to_eof(mut handle: std::fs::File) {
        use std::io::Read;
        let mut drained = String::new();
        let _ = handle.read_to_string(&mut drained);
    }

    /// The frozen-pool failure, on the real supervisor: a copy wedged mid-`cleanup` holds
    /// its retire open indefinitely, and the pool must still grow while it drains.
    ///
    /// Master answers `None` for the whole drain — `in_flight` was one slot, so a retire
    /// held the mint too — which for a stop that never settles is forever: the pool keeps
    /// serving with the members it has and silently never grows again.
    ///
    /// Deterministic throughout. `every "1h"` plus [`ServiceControl::Run`] instead of a
    /// beat: [`afkd_engine::trigger::IntervalTrigger`] anchors its deadline *before* the
    /// first wait, so nothing runs on its own, and a forced run inserts exactly one run and
    /// pushes its next run a fresh hour past that run — further out, never nearer. No
    /// spontaneous run can flicker a member `Busy` at a tick, and no `run_ok` can reset an
    /// idle clock between an `advance` and a `tick`. Every wait
    /// is a FIFO rendezvous or a bounded `wait_for`, so a regression fails rather than
    /// wedging. The guards are per-instance (`hold-$AFKD_INSTANCE`), so only the copy the
    /// test has made a FIFO for ever blocks.
    #[test]
    fn a_pool_grows_while_a_copy_is_wedged_in_its_cleanup() {
        let home = tempfile::TempDir::new().unwrap();
        let work = home.path().to_path_buf();
        // The base's run guard, and the copy's `cleanup` guard, each created only when
        // the test wants that instance to park.
        let (ready, hold) = (work.join("ready-0"), work.join("hold-0"));
        let (cready, chold) = (work.join("cready-1"), work.join("chold-1"));
        mkfifo(&ready);
        mkfifo(&hold);
        let run = PoolRun::start(
            v1::load_src(&format!(
                r#"
                runs_dir "{work}/runs"
                service bosse {{
                  instances auto
                  work_dir "{work}"
                  trigger interval {{ every "1h" }}
                  init {{ run_cmd "touch init-$AFKD_INSTANCE.marker" }}
                  run {{
                    if run_cmd "test -p hold-$AFKD_INSTANCE" {{
                      run_cmd "exec 3>ready-$AFKD_INSTANCE && read _ < hold-$AFKD_INSTANCE"
                    }}
                  }}
                  cleanup {{
                    if run_cmd "test -p chold-$AFKD_INSTANCE" {{
                      run_cmd "exec 3>cready-$AFKD_INSTANCE && read _ < chold-$AFKD_INSTANCE"
                    }}
                  }}
                }}
                "#,
                work = work.display(),
            )),
            home,
        );
        run.wait_for("armed:bosse.0");

        // Round one: the base takes work, so the pool has no spare and grows.
        run.control.send(ServiceControl::Run {
            name: "bosse.0".into(),
        });
        let ready_end = std::fs::File::open(&ready).expect("open the ready FIFO");
        run.wait_member("`bosse.0` to fold busy", "bosse.0", 0, folded_busy);
        run.autoscale.tick();
        run.wait_for("armed:bosse.1");
        assert!(
            run.home.path().join("init-1.marker").exists(),
            "the minted copy ran its init",
        );

        // Arm the wedge: `bosse.1`'s `cleanup` will now park on a FIFO, so the `Stop`
        // below never settles until this test says so.
        mkfifo(&cready);
        mkfifo(&chold);

        // Both copies fall idle and the spare cools, so the next tick retires it. The
        // advance waits on the folds, not on the records: an idle spell stamped after it
        // carries the advanced now, and could never cool.
        release(&hold);
        run.wait_for("run_ok:bosse.0");
        drain_to_eof(ready_end);
        run.wait_member("`bosse.0` to fold idle", "bosse.0", 0, folded_idle);
        run.wait_member("`bosse.1` to fold idle", "bosse.0", 1, folded_idle);
        run.clock.advance(TEST_COOL_DOWN);
        run.autoscale.tick();
        run.wait_for("stopping:bosse.1");
        // Returns exactly when the `cleanup` child is live: the copy is provably wedged
        // mid-drain, its stop unsettled and its slot held, when the tick below decides.
        let cready_end = std::fs::File::open(&cready).expect("open the cleanup FIFO");

        // Round two: the base takes work again. Every live member is now busy or
        // draining, and no copy is idle — the exact load the invariant exists for.
        run.control.send(ServiceControl::Run {
            name: "bosse.0".into(),
        });
        let ready_end = std::fs::File::open(&ready).expect("re-open the ready FIFO");

        // The assertion: the pool mints **through** the unsettled retire.
        run.wait_member("`bosse.0` to fold busy again", "bosse.0", 0, folded_busy);
        run.autoscale.tick();
        run.wait_for("armed:bosse.2");
        // The mint's slot is cleared by `bosse.2`'s own idle fold, which is later than the
        // `armed` record above — and the closing `pools()` block reads it.
        run.wait_member("`bosse.2` to fold idle", "bosse.0", 2, folded_idle);
        assert!(
            run.home.path().join("init-2.marker").exists(),
            "the copy minted mid-drain ran its own init",
        );
        assert!(
            run.status_names().contains(&"bosse.2".to_string()),
            "`afkd status` lists the copy grown mid-drain: {:?}",
            run.status_names(),
        );
        let armed_once = |name: &str| {
            run.events
                .snapshot()
                .iter()
                .filter(|e| *e == &format!("armed:{name}"))
                .count()
        };
        assert_eq!(
            armed_once("bosse.1"),
            1,
            "the mint took a free index, never the retiring one",
        );

        // And the draining copy still drops cleanly on its own edge, whenever it lands:
        // its card pulled, its status row gone, its index freed.
        release(&chold);
        run.wait_for("paused:bosse.1:true");
        drain_to_eof(cready_end);
        run.wait_until("the drained copy to leave `afkd status`", |run| {
            !run.status_names().contains(&"bosse.1".to_string())
        });
        run.wait_until("the drop to be narrated", |run| {
            run.daemon_log().contains("service bosse.1: dropped")
        });
        let log = run.daemon_log();
        assert!(
            log.contains("service bosse.1: dropped (pool retired)"),
            "the drop is narrated: {log}",
        );
        assert!(
            log.contains("service bosse.2: spawned (no idle copy left in the pool)"),
            "the mid-drain mint is narrated with its reason: {log}",
        );
        {
            let pools = run.autoscale.pools();
            let pool = pools.get("bosse.0").expect("the pool");
            assert_eq!(
                pool.retiring_index(),
                None,
                "the drain settled and released the slot"
            );
            assert!(!pool.taken.contains(&1), "its index came back");
            assert_eq!(pool.minting, None, "and the mid-drain mint armed");
        }

        release(&hold);
        drain_to_eof(ready_end);
        run.inbox.raise(Interrupt::Signal);
        let _ = run.handle.join();
    }

    /// The freeze itself, on the real supervisor: a copy wedged mid-`cleanup` never settles
    /// its `Stop`, and the pool must go on shrinking anyway once the slot's bound elapses.
    ///
    /// Master holds that slot for the rest of the daemon's life — every later cool-down
    /// ignored, the pool ratcheting up to `MAX_INSTANCES` with spare claim-bearing pollers
    /// hitting the board forever — and says nothing about it. Here the slot expires, the
    /// transcript names the copy whose stop hung, a *second* cooled spare is retired while
    /// the first still drains, and the wedged copy still drops normally when it lands.
    ///
    /// Deterministic on the same terms as the test above: `every "1h"` plus
    /// [`ServiceControl::Run`], every wait a FIFO rendezvous or a bounded `wait_for`, and
    /// the two copies given strictly different idle stamps so the shed order is proved.
    #[test]
    fn a_wedged_drain_stops_freezing_the_pool_over_a_real_supervisor() {
        let home = tempfile::TempDir::new().unwrap();
        let work = home.path().to_path_buf();
        let (ready, hold) = (work.join("ready-0"), work.join("hold-0"));
        let (ready1, hold1) = (work.join("ready-1"), work.join("hold-1"));
        // `bosse.1`'s `cleanup` guard: created only once the copy is armed, so its own
        // `init` does not park on it.
        let (cready, chold) = (work.join("cready-1"), work.join("chold-1"));
        mkfifo(&ready);
        mkfifo(&hold);
        let run = PoolRun::start(
            v1::load_src(&format!(
                r#"
                runs_dir "{work}/runs"
                service bosse {{
                  instances auto
                  work_dir "{work}"
                  trigger interval {{ every "1h" }}
                  init {{ run_cmd "touch init-$AFKD_INSTANCE.marker" }}
                  run {{
                    if run_cmd "test -p hold-$AFKD_INSTANCE" {{
                      run_cmd "exec 3>ready-$AFKD_INSTANCE && read _ < hold-$AFKD_INSTANCE"
                    }}
                  }}
                  cleanup {{
                    if run_cmd "test -p chold-$AFKD_INSTANCE" {{
                      run_cmd "exec 3>cready-$AFKD_INSTANCE && read _ < chold-$AFKD_INSTANCE"
                    }}
                  }}
                }}
                "#,
                work = work.display(),
            )),
            home,
        );
        run.wait_for("armed:bosse.0");

        // Grow the pool to base + two copies, each mint decided while every live member is
        // provably busy on a FIFO.
        run.control.send(ServiceControl::Run {
            name: "bosse.0".into(),
        });
        let ready_end = std::fs::File::open(&ready).expect("open the base's ready FIFO");
        run.wait_member("`bosse.0` to fold busy", "bosse.0", 0, folded_busy);
        run.autoscale.tick();
        run.wait_for("armed:bosse.1");
        mkfifo(&ready1);
        mkfifo(&hold1);
        run.control.send(ServiceControl::Run {
            name: "bosse.1".into(),
        });
        let ready1_end = std::fs::File::open(&ready1).expect("open the copy's ready FIFO");
        run.wait_member("`bosse.1` to fold busy", "bosse.0", 1, folded_busy);
        run.autoscale.tick();
        run.wait_for("armed:bosse.2");

        // Arm the wedge, then let everyone fall idle — `bosse.1` a minute before
        // `bosse.2`, so it is the spare rule 6 reaches for first. The stagger is only real
        // if the fold lands *before* the advance; on the record alone both stamps could
        // carry the same advanced now.
        mkfifo(&cready);
        mkfifo(&chold);
        release(&hold1);
        run.wait_for("run_ok:bosse.1");
        drain_to_eof(ready1_end);
        run.wait_member("`bosse.1` to fold idle", "bosse.0", 1, folded_idle);
        run.clock.advance(Duration::from_secs(60));
        run.control.send(ServiceControl::Run {
            name: "bosse.2".into(),
        });
        run.wait_for("run_ok:bosse.2");
        release(&hold);
        run.wait_for("run_ok:bosse.0");
        drain_to_eof(ready_end);

        // The cool-down retires the colder spare — and its `cleanup` parks on the FIFO, so
        // the `Stop` never settles. Opening the read end returns exactly when that child is
        // live: the slot is provably held when the ticks below decide.
        run.wait_member("`bosse.0` to fold idle", "bosse.0", 0, folded_idle);
        run.wait_member(
            "`bosse.1` to still be folded idle",
            "bosse.0",
            1,
            folded_idle,
        );
        run.wait_member("`bosse.2` to fold idle", "bosse.0", 2, folded_idle);
        run.clock.advance(TEST_COOL_DOWN);
        run.autoscale.tick();
        run.wait_for("stopping:bosse.1");
        let cready_end = std::fs::File::open(&cready).expect("open the cleanup FIFO");
        // The tick must still see two idle members, so that the held slot is provably the
        // *reason* it declines rather than a shortage of candidates.
        run.wait_member(
            "`bosse.2` to be idle for the declined tick",
            "bosse.0",
            2,
            folded_idle,
        );
        run.autoscale.tick();
        assert_eq!(
            run.autoscale.pools()["bosse.0"].retiring_index(),
            Some(1),
            "the wedged copy still holds the slot before the bound elapses",
        );

        // The assertion: past the bound the pool sheds the *other* cooled spare, while the
        // wedged one is still draining.
        run.wait_member(
            "`bosse.2` to be idle at the slot's expiry",
            "bosse.0",
            2,
            folded_idle,
        );
        run.clock.advance(RETIRE_SETTLE_LIMIT);
        run.autoscale.tick();
        run.wait_for("paused:bosse.2:true");
        run.wait_until("the second spare to leave `afkd status`", |run| {
            !run.status_names().contains(&"bosse.2".to_string())
        });
        run.wait_until("the drop to be narrated", |run| {
            run.daemon_log().contains("service bosse.2: dropped")
        });
        let log = run.daemon_log();
        assert!(
            log.contains("service bosse.1: stop did not settle (the pool may retire another copy)"),
            "the wedged pool says so, once: {log}",
        );
        assert_eq!(
            log.matches("stop did not settle").count(),
            1,
            "and not once per tick: {log}",
        );
        assert!(
            !log.contains("bosse.0.1"),
            "a copy is named from its family: {log}"
        );
        assert!(
            log.contains("service bosse.2: retiring (idle past the cool-down)"),
            "the second spare is retired on its own cool-down: {log}",
        );
        {
            let pools = run.autoscale.pools();
            let pool = pools.get("bosse.0").expect("the pool");
            assert!(
                pool.taken.contains(&1),
                "the wedged copy's index is still reserved",
            );
            assert_eq!(
                pool.members[&1],
                Member::Retiring,
                "and it is still draining, not capacity",
            );
        }

        // And the wedged copy still drops normally whenever its stop finally lands.
        release(&chold);
        run.wait_for("paused:bosse.1:true");
        drain_to_eof(cready_end);
        run.wait_until("the drained copy to leave `afkd status`", |run| {
            !run.status_names().contains(&"bosse.1".to_string())
        });
        run.wait_until("the wedged copy's index to come back", |run| {
            !run.autoscale.pools()["bosse.0"].taken.contains(&1)
        });
        // Waited for, not asserted outright: the index comes back inside the pool lock,
        // and `drop_member` narrates only once that lock is released, so the table is free
        // strictly *before* the line is on disk — the same record-before-fold shape
        // [`PoolRun::wait_member`] exists for, one step further down the edge.
        run.wait_until("the late drop to be narrated", |run| {
            run.daemon_log()
                .contains("service bosse.1: dropped (pool retired)")
        });

        run.inbox.raise(Interrupt::Signal);
        let _ = run.handle.join();
    }

    /// On the real supervisor: an operator stops a pool that has
    /// grown two copies, and the copies must **stop too**. Master parks the pool whole —
    /// every copy stays armed, polling its board and claiming units for the rest of the
    /// daemon's life — so stopping the service does not stop the work.
    ///
    /// Deterministic on the same terms as the test above: `every "1h"` plus
    /// [`ServiceControl::Run`], so nothing runs on its own and no stray `run_ok` resets
    /// an idle clock between an `advance` and a `tick`. The two copies are given strictly
    /// different idle stamps (`bosse.2` is run a minute later), so the shed order is
    /// proved rather than resting on a tie-break.
    #[test]
    fn stopping_the_base_drains_its_pool_over_a_real_supervisor() {
        let home = tempfile::TempDir::new().unwrap();
        let work = home.path().to_path_buf();
        // One wedge per copy the test wants to hold busy; instance 2 gets none, so its
        // runs return at once.
        let (ready, hold) = (work.join("ready-0"), work.join("hold-0"));
        let (ready1, hold1) = (work.join("ready-1"), work.join("hold-1"));
        mkfifo(&ready);
        mkfifo(&hold);
        let run = PoolRun::start(
            v1::load_src(&format!(
                r#"
                runs_dir "{work}/runs"
                service bosse {{
                  instances auto
                  work_dir "{work}"
                  trigger interval {{ every "1h" }}
                  init {{ run_cmd "touch init-$AFKD_INSTANCE.marker" }}
                  run {{
                    if run_cmd "test -p hold-$AFKD_INSTANCE" {{
                      run_cmd "exec 3>ready-$AFKD_INSTANCE && read _ < hold-$AFKD_INSTANCE"
                    }}
                  }}
                  cleanup {{ run_cmd "touch cleanup-$AFKD_INSTANCE.marker" }}
                }}
                "#,
                work = work.display(),
            )),
            home,
        );
        run.wait_for("armed:bosse.0");

        // Grow the pool to base + two copies, each mint decided while every live member
        // is provably busy on a FIFO.
        run.control.send(ServiceControl::Run {
            name: "bosse.0".into(),
        });
        let ready_end = std::fs::File::open(&ready).expect("open the base's ready FIFO");
        run.wait_member("`bosse.0` to fold busy", "bosse.0", 0, folded_busy);
        run.autoscale.tick();
        run.wait_for("armed:bosse.1");
        mkfifo(&ready1);
        mkfifo(&hold1);
        run.control.send(ServiceControl::Run {
            name: "bosse.1".into(),
        });
        let ready1_end = std::fs::File::open(&ready1).expect("open the copy's ready FIFO");
        run.wait_member("`bosse.1` to fold busy", "bosse.0", 1, folded_busy);
        run.autoscale.tick();
        run.wait_for("armed:bosse.2");

        // Everyone falls idle, `bosse.1` a minute before `bosse.2` — a stagger the fold
        // wait is what makes real, since a stamp taken after the advance carries the
        // advanced now and the two would tie.
        release(&hold1);
        run.wait_for("run_ok:bosse.1");
        drain_to_eof(ready1_end);
        run.wait_member("`bosse.1` to fold idle", "bosse.0", 1, folded_idle);
        run.clock.advance(Duration::from_secs(60));
        run.control.send(ServiceControl::Run {
            name: "bosse.2".into(),
        });
        run.wait_for("run_ok:bosse.2");
        release(&hold);
        run.wait_for("run_ok:bosse.0");
        drain_to_eof(ready_end);

        // The operator stops the service. The base parks — and that is all master does.
        // Its row leaving the pool table *is* `base_live == false`, the precondition of
        // the parked branch of rule 6; the `paused:` record is strictly earlier.
        run.control.send(ServiceControl::Stop("bosse.0".into()));
        run.wait_for("paused:bosse.0:true");
        run.wait_member("`bosse.0` to leave the pool table", "bosse.0", 0, dropped);
        run.wait_member(
            "`bosse.1` to still be folded idle",
            "bosse.0",
            1,
            folded_idle,
        );
        run.wait_member("`bosse.2` to fold idle", "bosse.0", 2, folded_idle);
        run.clock.advance(TEST_COOL_DOWN);

        // The colder copy goes first, cooperatively: its `cleanup` ran, and it is out of
        // `afkd status` and out of the supervisor's table.
        run.autoscale.tick();
        run.wait_for("paused:bosse.1:true");
        assert!(
            run.home.path().join("cleanup-1.marker").exists(),
            "the retiring copy ran its cleanup before it parked",
        );
        run.wait_until("the colder copy to leave `afkd status`", |run| {
            !run.status_names().contains(&"bosse.1".to_string())
        });

        // And then the last one — the copy a live pool would have kept warm forever. Rule
        // 6 is gated on `retiring`, and the same fold that drops member 1 releases that
        // slot, so "member 1 is gone" *is* "the first retire settled".
        run.wait_member("`bosse.1` to leave the pool table", "bosse.0", 1, dropped);
        run.wait_member("`bosse.2` to still be idle", "bosse.0", 2, folded_idle);
        run.autoscale.tick();
        run.wait_for("paused:bosse.2:true");
        assert!(
            run.home.path().join("cleanup-2.marker").exists(),
            "the last copy ran its cleanup too",
        );
        run.wait_until("the last copy to leave `afkd status`", |run| {
            !run.status_names().contains(&"bosse.2".to_string())
        });
        assert!(
            run.autoscale.pools()["bosse.0"].members.is_empty(),
            "nothing is left polling: {:?}",
            run.autoscale.pools()["bosse.0"].members,
        );

        // The base itself was never stopped by the controller, never removed and never
        // un-carded: it is still in `afkd status`, and an operator's `s` re-arms it — a
        // removed entry could not.
        assert!(
            run.status_names().contains(&"bosse.0".to_string()),
            "the base keeps its status row: {:?}",
            run.status_names(),
        );
        run.control.send(ServiceControl::Start {
            name: "bosse.0".into(),
            recipe: None,
        });
        run.wait_until("the base to re-arm", |run| {
            run.events
                .snapshot()
                .iter()
                .filter(|e| *e == "armed:bosse.0")
                .count()
                == 2
        });

        let log = run.daemon_log();
        for copy in ["bosse.1", "bosse.2"] {
            assert!(
                log.contains(&format!(
                    "service {copy}: retiring (idle past the cool-down)"
                )),
                "the retire is narrated with its reason: {log}",
            );
            assert!(
                log.contains(&format!("service {copy}: dropped (pool retired)")),
                "the drop is narrated: {log}",
            );
        }

        run.inbox.raise(Interrupt::Signal);
        let _ = run.handle.join();
    }

    /// On the real supervisor: a pool whose services wait on a lane declared `parallelism
    /// 0` stays one copy wide. Were a waiting copy folded `Busy`, the tick would mint
    /// another, whose first beat parks at the same door, until the pool stood at ten
    /// copies with nothing running.
    ///
    /// The lane here is genuinely shut: [`PoolRun`] builds through [`crate::build_first`],
    /// so the `hold` lane is a real [`QueueRegistry`] slot of capacity 0 and the run below
    /// really does park in `acquire_notifying`. Deterministic on the same terms as its
    /// siblings — `every "1h"` plus [`ServiceControl::Run`] instead of a beat, so nothing
    /// runs on its own — and the assertions are read **synchronously after `tick()`
    /// returns**, since the mint is committed under the pool lock inside `tick`.
    ///
    /// **Red on `master`**: the wait folds `Busy` there, and the first tick mints `bosse.1`.
    #[test]
    fn a_pool_on_a_shut_lane_never_grows() {
        let home = tempfile::TempDir::new().unwrap();
        let work = home.path().to_path_buf();
        let run = PoolRun::start(
            load_src(&format!(
                r#"import "core"; import "core:interval"

                daemon {{
                  runs_dir "{work}/runs"
                }}

                hold :: queue {{ capacity 0 }}

                bosse :: service(interval) {{
                  every     1h
                  instances auto
                  queue     hold
                  work_dir  "{work}"
                  on_run(run: core.Run) {{
                    $ true
                  }}
                }}
                "#,
                work = work.display(),
            )),
            home,
        );
        run.wait_for("armed:bosse.0");

        // One forced run, which the shut lane never admits: the base parks at the door.
        // Waiting on the *fold* as well as the record is what makes the ticks below decide
        // on the state this test is about.
        run.control.send(ServiceControl::Run {
            name: "bosse.0".into(),
        });
        run.wait_for("queued:bosse.0:hold");
        run.wait_member("`bosse.0` to fold queued", "bosse.0", 0, folded_queued);

        // The assertion: tick as often as a daemon does, and the pool holds.
        for _ in 0..3 {
            run.autoscale.tick();
        }
        {
            let pools = run.autoscale.pools();
            let pool = pools.get("bosse.0").expect("the pool is tracked");
            assert_eq!(
                pool.members
                    .iter()
                    .map(|(k, m)| (*k, *m))
                    .collect::<Vec<_>>(),
                vec![(0, Member::Queued)],
                "the pool is still the base alone, parked at the door",
            );
            assert_eq!(pool.minting, None, "no mint was ever committed");
            assert!(
                !pool.taken.contains(&1),
                "`bosse.1`'s index was never spoken for: {:?}",
                pool.taken,
            );
        }
        assert!(
            !run.events.snapshot().iter().any(|e| e == "armed:bosse.1"),
            "no copy armed: {:?}",
            run.events.snapshot(),
        );
        assert!(
            !run.status_names().contains(&"bosse.1".to_string()),
            "`afkd status` lists no grown copy: {:?}",
            run.status_names(),
        );
        let log = run.daemon_log();
        assert!(
            !log.contains("spawned"),
            "nothing was narrated as spawned: {log}",
        );

        // The drain cuts the lane wait rather than waiting on it: the waiter is dropped
        // within one `STOP_POLL` slice and the run simply never starts.
        run.inbox.raise(Interrupt::Signal);
        let _ = run.handle.join();
    }

    /// A status snapshot on a temp home, so the seed/drop halves are observable.
    fn with_status(h: &Harness, dir: &std::path::Path, names: &[String]) {
        h.autoscale.status.set_status(Arc::new(StatusHandle::new(
            dir.join("status.json"),
            &dir.join("afkd.conf"),
            names,
        )));
    }

    #[test]
    fn a_retire_takes_the_copy_out_of_afkd_status() {
        // The status snapshot is `afkd status`'s only source, so a retired copy has to
        // leave it — otherwise the dashboard drops the card and the CLI still lists it.
        let dir = tempfile::TempDir::new().unwrap();
        let h = Harness::new(POOLED);
        with_status(&h, dir.path(), &["bosse.0".to_string()]);
        h.autoscale.status.seed_status("bosse.1");
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let listed = || {
            let raw = std::fs::read_to_string(dir.path().join("status.json")).unwrap();
            raw.contains("bosse.1")
        };
        assert!(listed(), "the seeded copy is listed");
        h.autoscale.service_paused("bosse.1", true);
        assert!(!listed(), "the retired copy left the snapshot");
    }
}
