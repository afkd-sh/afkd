//! The `instances` pool controller: one copy is always idle and ready. The
//! moment none is, and none waits at a lane's door, afkd mints another, up to the pool's
//! ceiling, the N of its `n(N)`; a copy idle for
//! [`IDLE_COOL_DOWN`] while another spare exists is stopped and dropped. A copy waiting at a
//! door before its poll has claimed nothing, so it is a spare like an idle one. A copy queued
//! at a door proves the lane is the bottleneck, so a narrowed lane throttles the pool. The base
//! is copy 0, `<base>.0`, never minted or retired; copies above it are named through the one
//! [`instance_name`] rule. Stopping the base parks the pool: it mints nothing and every
//! ephemeral retires on its cool-down. [`Autoscale`] decorates the [`Reporter`], forwarding
//! every event and folding the ones it needs, and grows and retires through the existing
//! seams, building each copy through [`crate::build_selected`], so a minted copy is
//! indistinguishable from a configured one. A mint builds with the provider registry the
//! newest reload discovered ([`Autoscale::adopt_providers`]) and does no discovery of its own,
//! so a plugin installed after boot reaches the copies. The policy is the one pure [`decide`].
//!
//! An `instances n(N)` pool, one of the whole configuration, is grown the same way on a
//! daemon of its own files. On a daemon that runs a server's configurations
//! ([`Autoscale::serve`]) it is no pool here: the server grows and shrinks it over the
//! machines by asking each for a copy, so the controller forgets it, and mints and retires
//! nothing of it ([`grown_here`]). The pool an `on` pattern gives a machine is that
//! machine's own, grown here either way.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use afkd_engine::active_runs::ActiveRuns;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::control::{ControlSender, ServiceControl};
use afkd_engine::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::payload::Item;
use afkd_engine::queue::QueueRegistry;
use afkd_engine::report::Reporter;
use afkd_engine::sync::{lock, StopToken};
use afkd_lang::{
    instance_base, instance_name, instance_split, Config, PoolSpec, Service, ENV_INSTANCE,
};
use afkd_system::ChildProcessGroups;

use crate::factories::ProviderRegistry;
use crate::headless::{service_state, HeadlessReporter};
use crate::host::SocketHost;
use crate::reconcile::Reconcile;
use crate::{sandbox_registry, DaemonLog, LogFormat};
use afkd_plugin_host::plugincall::ProviderSettings;

/// How long a spare copy must sit idle before it is retired. Not authorable; a constructor
/// argument, so tests drive a short one.
pub(crate) const IDLE_COOL_DOWN: Duration = Duration::from_secs(600);

/// How often the controller re-decides: only the cool-down needs a clock.
const TICK: Duration = Duration::from_secs(1);

/// How many consecutive mints may crash on `init` before the pool stops minting, loudly.
/// A mint that arms clears the count.
const MINT_CRASH_LIMIT: u32 = 3;

/// How long a committed retire may go unsettled before the pool takes its slot back. A stop
/// finishes the run and its `cleanup`, tens of minutes for an agent, so the bound is generous;
/// it exists so a stop that never settles cannot disable retiring for the daemon's life.
const RETIRE_SETTLE_LIMIT: Duration = Duration::from_secs(3600);

/// One pool member's live state. `Idle` and `QueuedToPoll` are the spares and carry a clock.
/// A poll is not occupation: a poller cycles idle, checking, idle every beat, and reading
/// that as busy would mint on every beat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Member {
    /// Armed and unoccupied since this instant: the pool's spare capacity.
    Idle {
        /// When this idle spell began, refreshed by a real state change, never by a poll or
        /// a wait to poll, or a spare poller would never cool down.
        since: Instant,
    },
    /// Occupied: a run is running.
    Busy,
    /// Parked at a lane's door with a run already due: neither capacity nor reason to mint,
    /// and clockless, so it is never retired for age.
    Queued,
    /// Parked at a lane's door before its beat polls: it has claimed nothing, so it is a
    /// spare like `Idle` and carries the idle spell it entered the wait with. Still a cue not
    /// to mint: another copy would only join the same line.
    QueuedToPoll {
        /// When this idle spell began, kept across the wait and the poll that follows it.
        since: Instant,
    },
    /// A `Stop` is in flight: not capacity, not retirable again.
    Retiring,
    /// Its `init` or its trigger loop faulted. Never capacity; dropped like a retired copy.
    Crashed,
}

impl Member {
    /// When this spare's idle spell began, or `None` for a member that is no spare.
    fn spare_since(&self) -> Option<Instant> {
        match self {
            Self::Idle { since } | Self::QueuedToPoll { since } => Some(*since),
            _ => None,
        }
    }

    /// Whether it waits at a lane's door, whichever wait it is.
    fn at_the_door(&self) -> bool {
        matches!(self, Self::Queued | Self::QueuedToPoll { .. })
    }
}

/// The one action a tick may take on one pool, by index, resolved to a name only at the seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Mints the copy at this index, never 0.
    Spawn(usize),
    /// Stops the copy at this index, dropped on its `Stopped` edge; never 0.
    Retire(usize),
}

/// One elastic pool: a base service and the copies grown above it.
#[derive(Debug, Clone)]
struct Pool {
    /// Copy 0's service name (`bosse.0`), the pool's identity; [`sibling`] names the rest.
    base: String,
    /// The live members by index. A member appears when it arms, whoever started it, so a
    /// parked base parks the pool with no special case, and an adopted or hand-restarted copy
    /// drains with the rest.
    members: BTreeMap<usize, Member>,
    /// Every index not to mint onto: the members', plus a live name the pool does not own (a
    /// leaked force-abandoned ex-member, a copy a reload that made the base a pool left
    /// running).
    /// `Insert` is a no-op on a live name, so minting there would wedge the pool.
    taken: BTreeSet<usize>,
    /// The most copies the pool may hold, the base's [`PoolSpec::ceiling`], refreshed by a
    /// reload.
    ceiling: usize,
    /// The copy being minted, until it arms, faults or crashes: two overlapping mints would
    /// take capacity nobody asked for.
    minting: Option<usize>,
    /// The copy being retired and when, until it drops, is abandoned, or passes
    /// [`RETIRE_SETTLE_LIMIT`]. Apart from `minting`, so a long drain never pauses the mint
    /// side.
    retiring: Option<(usize, Instant)>,
    /// Set by a reload whose base changed or left: retire every ephemeral, one at a time,
    /// whatever their idleness.
    retire_all: bool,
    /// Consecutive mints that crashed on `init`.
    mint_crashes: u32,
}

impl Pool {
    /// A fresh pool for `base` of up to `ceiling` copies, empty until members arm.
    fn new(base: String, ceiling: usize) -> Self {
        Self {
            base,
            members: BTreeMap::new(),
            taken: BTreeSet::new(),
            ceiling,
            minting: None,
            retiring: None,
            retire_all: false,
            mint_crashes: 0,
        }
    }

    /// The service name of copy `index`.
    fn name(&self, index: usize) -> String {
        sibling(&self.base, index)
    }

    /// The index being retired.
    fn retiring_index(&self) -> Option<usize> {
        self.retiring.map(|(index, _)| index)
    }

    /// The ephemerals, every member above the base, by index.
    fn ephemerals(&self) -> impl Iterator<Item = (usize, &Member)> {
        self.members
            .iter()
            .filter(|(k, _)| **k > 0)
            .map(|(k, m)| (*k, m))
    }
}

/// The name of copy `index` in the pool whose copy 0 is `copy0`, from the family base: the
/// only place this module mints a name. The fallback keeps it total.
fn sibling(copy0: &str, index: usize) -> String {
    instance_name(instance_base(copy0).unwrap_or(copy0), index)
}

/// The index of `name` in the pool whose copy 0 is `base`, or `None` for another service:
/// [`sibling`]'s inverse, unambiguous since validation reserves every `<family>.<index>`.
fn instance_index(base: &str, name: &str) -> Option<usize> {
    let family = instance_base(base)?;
    instance_split(name)
        .filter(|(copy_of, _)| *copy_of == family)
        .map(|(_, index)| index)
}

/// The policy, whole and pure: what one pool does this tick.
///
/// A spare is a member idle or waiting at a door before its poll; a copy waiting with a run
/// already due is no spare.
///
/// 1. One mint and one retire at a time, tracked apart: a retire never blocks a mint, since
///    the retiring copy keeps its index in `taken`; a brief second spare is shed by the
///    cool-down. A copy whose stop is on the wire is never a spare, nor at a door, whatever
///    its last edge.
/// 2. A reload-forced drain retires the next ephemeral regardless, a queued one included, or
///    a drain declared while the lane is shut would never clear its flag.
/// 3. A base absent, retiring or crashed parks the pool: no mint. A base at a lane's door is
///    in service. The controller never arms, stops or retires the base itself.
/// 4. Too many crashed mints: no mint, for good until a reload re-creates the pool. A live
///    pool freezes whole; a parked one still drains through rule 6.
/// 5. No spare, none at a door, and room under the pool's ceiling: mint at the lowest free index.
///    So on a lane of N a pool settles at N running plus one waiting.
/// 6. More than one spare and the longest-idle ephemeral spare cooled past `cool_down`:
///    retire it, which keeps the last spare warm. A parked pool drops "more than one" and
///    sheds every cooled copy; a busy or queued one goes when it next reads as a spare.
/// 7. Otherwise nothing.
fn decide(pool: &Pool, now: Instant, cool_down: Duration) -> Option<Action> {
    if pool.retire_all {
        if pool.retiring.is_some() {
            return None;
        }
        // The lowest still-stoppable ephemeral, a queued one included.
        return pool
            .ephemerals()
            .find(|(_, m)| {
                matches!(
                    m,
                    Member::Idle { .. }
                        | Member::Busy
                        | Member::Queued
                        | Member::QueuedToPoll { .. }
                )
            })
            .map(|(k, _)| Action::Retire(k));
    }
    // The base puts the pool in service; both gates below gate the mint alone.
    let base_live = matches!(
        pool.members.get(&0),
        Some(Member::Idle { .. } | Member::Busy | Member::Queued | Member::QueuedToPoll { .. })
    );
    if base_live && pool.mint_crashes >= MINT_CRASH_LIMIT {
        return None;
    }
    let spares: Vec<(usize, Instant)> = pool
        .members
        .iter()
        // The copy whose stop is on the wire is not capacity, or a run it won before the
        // drive loop saw the token would decline the mint for the whole drain.
        .filter(|(k, _)| Some(**k) != pool.retiring_index())
        .filter_map(|(k, m)| m.spare_since().map(|since| (*k, since)))
        .collect();
    // A copy at a door proves the lane is the bottleneck. Not the one whose stop is on the
    // wire: its beat can still announce a wait before it sees the token, and it is leaving
    // the line.
    let queued = pool
        .members
        .iter()
        .filter(|(k, _)| Some(**k) != pool.retiring_index())
        .any(|(_, m)| m.at_the_door());
    if spares.is_empty() {
        if !base_live || queued {
            return None;
        }
        if pool.minting.is_some() {
            return None;
        }
        if pool.members.len() >= pool.ceiling {
            return None;
        }
        // Not `members.len()`: a retired copy frees its index, an abandoned one does not.
        return (1..pool.ceiling)
            .find(|k| !pool.taken.contains(k))
            .map(Action::Spawn);
    }
    // The warm spare is for a live base only.
    if base_live && spares.len() <= 1 {
        return None;
    }
    if pool.retiring.is_some() {
        return None;
    }
    spares
        .into_iter()
        .filter(|(k, _)| *k > 0)
        .min_by_key(|(_, since)| *since)
        .filter(|(_, since)| now.duration_since(*since) >= cool_down)
        .map(|(k, _)| Action::Retire(k))
}

/// Every service name in dashboard order, each live ephemeral after its base: an ephemeral
/// is in no config, so an order from `config.services` alone would sink the pool.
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

/// The build handles retained for the run, which a mint builds its copy against: the same
/// chokepoint, run registry, lanes, provider registry and settings table. The registry is the
/// one the newest successful reload discovered ([`Autoscale::adopt_providers`]), so a plugin
/// installed after boot is in it; a mint reads it and walks no plugin directory. The settings
/// table is the live one every applied reload writes into.
struct Retained {
    providers: Mutex<Arc<ProviderRegistry>>,
    process_groups: Arc<ChildProcessGroups>,
    active_runs: Arc<ActiveRuns>,
    queues: Arc<QueueRegistry>,
    provider_settings: Arc<ProviderSettings>,
    format: LogFormat,
}

/// The pool controller: a [`Reporter`] decorator folding events into a per-pool table and
/// acting on it each tick.
pub(crate) struct Autoscale {
    /// A handle to itself, so a minted copy reports through the fold. The upgrade fails only
    /// in teardown, where abandoning the mint is correct.
    me: Weak<Self>,
    /// The wrapped observer, forwarded every event first, untouched.
    inner: Arc<dyn Reporter>,
    /// The status snapshot: a mint seeds an entry, a retire removes one.
    status: Arc<HeadlessReporter>,
    /// The write side of the supervisor seam.
    control: ControlSender,
    /// The daemon transcript: every spawn, retire and drop with its reason.
    daemon: Arc<DaemonLog>,
    /// The client host, when a socket bound: a mint pushes a card, a retire pulls it.
    host: Option<Arc<SocketHost>>,
    /// The clock the cool-down is measured on and the tick waits on.
    clock: Arc<dyn Clock + Send + Sync>,
    /// How long a spare idles before it is retired.
    cool_down: Duration,
    /// The retained build handles, attached once `build_first` has run.
    build: OnceLock<Retained>,
    /// The config a mint copies its base out of; swapped on each applied reload.
    config: Mutex<Arc<Config>>,
    /// Every pool, keyed by base name.
    pools: Mutex<BTreeMap<String, Pool>>,
    /// Whether the daemon is draining: no decisions, and no drops, so a quit leaves every
    /// card and sends no `Remove` into a supervisor already joining threads.
    draining: AtomicBool,
    /// Whether the daemon runs a server's configurations: it grows no `n(N)` pool then, the
    /// server does.
    served: AtomicBool,
}

impl Autoscale {
    /// Wraps `inner` in a controller seeded from `config`'s pools, `served` saying whether the
    /// daemon runs a server's configurations. Installed with or without pools, since a reload
    /// may add a pool.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per collaborator the controller holds"
    )]
    pub(crate) fn install(
        inner: Arc<dyn Reporter>,
        status: Arc<HeadlessReporter>,
        control: ControlSender,
        daemon: Arc<DaemonLog>,
        host: Option<Arc<SocketHost>>,
        clock: Arc<dyn Clock + Send + Sync>,
        cool_down: Duration,
        config: Arc<Config>,
        served: bool,
    ) -> Arc<Self> {
        let pools = pools_of(&config, &BTreeMap::new(), served);
        Arc::new_cyclic(|me| Self {
            me: Weak::clone(me),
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
            served: AtomicBool::new(served),
        })
    }

    /// Records whether the daemon runs a server's configurations, which the next reload reads:
    /// an `n(N)` pool is grown here only while it does not.
    pub(crate) fn serve(&self, served: bool) {
        self.served.store(served, Ordering::SeqCst);
    }

    /// Hands the controller the run's build handles, once `build_first` minted them; the tick
    /// thread only starts after. `providers` is the boot registry, which each later reload's
    /// [`Self::adopt_providers`] replaces.
    pub(crate) fn attach_build(
        &self,
        providers: Arc<ProviderRegistry>,
        process_groups: Arc<ChildProcessGroups>,
        active_runs: Arc<ActiveRuns>,
        queues: Arc<QueueRegistry>,
        provider_settings: Arc<ProviderSettings>,
        format: LogFormat,
    ) {
        let _ = self.build.set(Retained {
            providers: Mutex::new(providers),
            process_groups,
            active_runs,
            queues,
            provider_settings,
            format,
        });
    }

    /// Swaps in the provider registry a reload just discovered, so the next mint builds with
    /// every trigger and agent kind a plugin installed since boot brings. Does nothing while
    /// the build handles are not attached.
    pub(crate) fn adopt_providers(&self, providers: Arc<ProviderRegistry>) {
        if let Some(build) = self.build.get() {
            *lock(&build.providers) = providers;
        }
    }

    /// The provider registry a mint builds with now: the newest reload's, or the boot build's
    /// before any reload handed one over. `None` while the build handles are not attached.
    fn current_providers(&self) -> Option<Arc<ProviderRegistry>> {
        let build = self.build.get()?;
        let providers = Arc::clone(&lock(&build.providers));
        Some(providers)
    }

    /// Runs the decision loop until `stop`: one [`decide`] per pool per [`TICK`].
    pub(crate) fn run_ticks(&self, stop: &StopToken) {
        while self.clock.wait(TICK, stop) == WaitOutcome::Elapsed {
            self.tick();
        }
    }

    /// One pass. The pool lock is held only to snapshot and to record, never across a build,
    /// a send, a frame or a log write.
    fn tick(&self) {
        if self.draining.load(Ordering::SeqCst) {
            return;
        }
        let now = self.clock.now();
        let config = self.config();
        let bases: Vec<String> = self.pools().keys().cloned().collect();
        for base in bases {
            // Before the snapshot, so a slot released here is free for this tick's decision.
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

    /// Commits a chosen retire under the pool lock, re-confirmed: a copy that took work since
    /// the snapshot must not be stopped for being a spare. `None` abandons it for the next
    /// tick.
    /// A reload-forced drain is not re-confirmed; its reason is read from the live pool.
    fn commit_retire(&self, base: &str, index: usize) -> Option<(String, &'static str)> {
        // Read before the lock, and stamped on the slot, so the settle limit measures from
        // the commit.
        let now = self.clock.now();
        let mut pools = self.pools();
        let pool = pools.get_mut(base)?;
        let spare = pool
            .members
            .get(&index)
            .is_some_and(|m| m.spare_since().is_some());
        if !pool.retire_all && !spare {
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

    /// Takes back a retire slot whose stop has not settled in [`RETIRE_SETTLE_LIMIT`], and say
    /// so once. The wedged copy stays `Retiring` and in `taken`, and drops on its own edge
    /// whenever that comes; the pool just stops waiting for it.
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

    /// Snapshots `base`'s pool for this tick. A reload-forced drain ends with the last
    /// ephemeral, so the flag clears, but only while the base is still a pool grown here: one
    /// whose base left keeps it and stays inert.
    fn snapshot(&self, base: &str, config: &Config) -> Option<Pool> {
        let served = self.served.load(Ordering::SeqCst);
        let survives = config
            .services
            .iter()
            .any(|s| s.name == base && grown_here(s, served));
        let mut pools = self.pools();
        let pool = pools.get_mut(base)?;
        if pool.retire_all && survives && pool.ephemerals().next().is_none() {
            pool.retire_all = false;
        }
        Some(pool.clone())
    }

    /// Mints copy `index` of `base` through the one build path, over the whole config with
    /// this copy spliced in and selected alone: only its own trigger factory runs, so no other
    /// service's webhook re-registers, while every config-wide fact, the service roster and the
    /// label width included, still sees the whole daemon.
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
        // Itself as the reporter, or a minted copy would never be seen to arm.
        let Some(me) = self.me.upgrade() else {
            return;
        };
        // The newest reload's registry, cloned out so no lock is held across the build.
        let Some(providers) = self.current_providers() else {
            return self.mint_failed(base, index, "the build handles are not attached");
        };
        let minted = crate::build_selected(
            &providers,
            &cfg,
            Some(&copy.name),
            &build.process_groups,
            &build.active_runs,
            &build.queues,
            &build.provider_settings,
            None,
            Some(me as Arc<dyn Reporter>),
            build.format,
        );
        let recipe = match minted.map(|mut v| v.pop()) {
            Ok(Some(recipe)) => recipe,
            Ok(None) => return self.mint_failed(base, index, "the build yielded no service"),
            Err(err) => return self.mint_failed(base, index, &err.to_string()),
        };
        let name = copy.name.clone();
        self.daemon
            .service(&name, "spawned", Some("no idle copy left in the pool"));
        // As a reload-added service: parked with its recipe, then armed.
        self.control.send(ServiceControl::Insert(Box::new(recipe)));
        self.control.send(ServiceControl::Start {
            name: name.clone(),
            recipe: None,
        });
        self.status.seed_status(&name);
        if let Some(host) = &self.host {
            let registry = sandbox_registry(&cfg.sandboxes);
            host.broadcast_spawned(
                service_state(&cfg, &copy, &registry, &providers),
                &self.minting_order(&config, base, index),
            );
        }
    }

    /// A mint that never reached a recipe, counted like a crashed mint, so build faults and
    /// `init` faults alike stop a hopeless pool.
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

    /// Narrates a pool giving up on minting, once, outside the pool lock.
    fn narrate_give_up(&self, base: &str, gave_up: bool) {
        if gave_up {
            self.daemon
                .service(base, "pool stopped growing", Some("too many mints crashed"));
        }
    }

    /// Drops a retired or crashed ephemeral from the supervisor, `afkd status` and the
    /// dashboard, on its `Stopped` edge, with the pool lock released.
    fn drop_member(&self, name: &str, reason: &str) {
        self.control.send(ServiceControl::Remove(name.to_owned()));
        self.status.drop_status(name);
        match &self.host {
            Some(host) => host.drop_service(name, reason),
            // No card to pull, but the transcript still records the drop.
            None => self.daemon.service(name, "dropped", Some(reason)),
        }
    }

    /// Applies an applied reload: swaps the config, then per pool forgets it if the base is no
    /// longer a pool grown here, retires every ephemeral if the base's definition changed, else
    /// leaves it alone. A new pool pre-loads `taken` with the live copies the old config
    /// declared.
    pub(crate) fn on_reload(&self, new: &Config, result: &Reconcile, running: &HashSet<String>) {
        *lock(&self.config) = Arc::new(new.clone());
        let served = self.served.load(Ordering::SeqCst);
        let mut pools = self.pools();
        pools.retain(
            |base, pool| match new.services.iter().find(|s| s.name == *base) {
                Some(svc) if grown_here(svc, served) => {
                    pool.retire_all |= result.changed.contains(base);
                    pool.ceiling = ceiling_of(svc);
                    true
                }
                // No longer a pool grown here: its copies become ordinary services.
                Some(_) => false,
                // The base left: its copies clone a recipe that is gone. The base itself is
                // reconcile's orphan.
                None => {
                    pool.retire_all = true;
                    true
                }
            },
        );
        for (base, seeded) in pools_of(new, &live_by_base(new, running, served), served) {
            pools.entry(base).or_insert(seeded);
        }
    }

    /// This daemon's dashboard order, every live ephemeral after its base.
    pub(crate) fn live_order(&self, config: &Config) -> Vec<String> {
        pool_order(config, &self.live_indices())
    }

    /// [`Self::live_order`] counting `base`'s copy `index` as live: a mint's order, since the
    /// member joins the table only when it arms.
    fn minting_order(&self, config: &Config, base: &str, index: usize) -> Vec<String> {
        let mut live = self.live_indices();
        live.entry(base.to_owned()).or_default().insert(index);
        pool_order(config, &live)
    }

    /// The live ephemeral indices by base, ascending.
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

    /// The pool table, a poisoned lock recovered: a fold must never panic on the hot path.
    fn pools(&self) -> MutexGuard<'_, BTreeMap<String, Pool>> {
        lock(&self.pools)
    }

    /// The current config-of-record.
    fn config(&self) -> Arc<Config> {
        Arc::clone(&lock(&self.config))
    }

    /// Locates `service` in the pool table: its base and its index.
    fn locate(&self, service: &str) -> Option<(String, usize)> {
        self.pools()
            .values()
            .find_map(|pool| instance_index(&pool.base, service).map(|k| (pool.base.clone(), k)))
    }

    /// Folds a member's new state in, clearing a matching in-flight mint; side effects happen
    /// in the caller, outside the lock.
    fn set_member(&self, service: &str, state: Member) {
        let Some((base, index)) = self.locate(service) else {
            return;
        };
        let mut pools = self.pools();
        let Some(pool) = pools.get_mut(&base) else {
            return;
        };
        // A spare staying a spare keeps its instant, or a poller that polls or waits to poll
        // would never cool down.
        let state = match (
            state,
            pool.members.get(&index).and_then(Member::spare_since),
        ) {
            (Member::Idle { .. }, Some(since)) => Member::Idle { since },
            (Member::QueuedToPoll { .. }, Some(since)) => Member::QueuedToPoll { since },
            _ => state,
        };
        pool.members.insert(index, state);
        // A member that arrived without our mint (adopted, or operator-restarted) must still
        // be off the spawn search.
        pool.taken.insert(index);
        if matches!(state, Member::Idle { .. }) && pool.minting == Some(index) {
            // The mint arrived.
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

/// Spends one of a pool's mint attempts, answering whether it was the last. Free, so it runs
/// under the pool lock while its narration happens outside.
fn count_mint_crash(pool: &mut Pool) -> bool {
    pool.mint_crashes += 1;
    pool.mint_crashes == MINT_CRASH_LIMIT
}

/// Releases a retire slot held past [`RETIRE_SETTLE_LIMIT`], answering its index. Cleared in
/// the same critical section, so no later tick narrates it twice.
fn take_expired_retire(pool: &mut Pool, now: Instant) -> Option<usize> {
    let (index, since) = pool.retiring?;
    if now.duration_since(since) < RETIRE_SETTLE_LIMIT {
        return None;
    }
    pool.retiring = None;
    Some(index)
}

/// Whether this daemon grows the pool `svc` is the base of: the pool of an `on` pattern
/// always, an `n(N)` pool only on a daemon of its own files, since a `served` daemon starts its
/// copies when the server asks.
fn grown_here(svc: &Service, served: bool) -> bool {
    match svc.pool {
        Some(PoolSpec::PerMachine(_)) => true,
        Some(PoolSpec::PerConfig(_)) => !served,
        None => false,
    }
}

/// The most copies the pool `svc` is the base of may hold; 1 for a service that is no pool.
fn ceiling_of(svc: &Service) -> usize {
    svc.pool.map_or(1, PoolSpec::ceiling)
}

/// Seeds a pool per service this daemon grows, `taken` pre-loaded with the indices `live`
/// already spells.
fn pools_of(
    config: &Config,
    live: &BTreeMap<String, Vec<usize>>,
    served: bool,
) -> BTreeMap<String, Pool> {
    config
        .services
        .iter()
        .filter(|s| grown_here(s, served))
        .map(|s| {
            let mut pool = Pool::new(s.name.clone(), ceiling_of(s));
            if let Some(indices) = live.get(&s.name) {
                pool.taken.extend(indices.iter().copied());
            }
            (s.name.clone(), pool)
        })
        .collect()
}

/// The copy indices of each pool base this daemon grows already spoken for by a live or
/// configured service: the case of a reload that made a base a pool.
fn live_by_base(
    config: &Config,
    running: &HashSet<String>,
    served: bool,
) -> BTreeMap<String, Vec<usize>> {
    config
        .services
        .iter()
        .filter(|s| grown_here(s, served))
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

/// The copy of `source` a mint arms, or a joined machine builds for a copy the server asked
/// for: renamed, its `AFKD_INSTANCE` rewritten, and its `pool` cleared, since a copy is never
/// pooled itself.
pub(crate) fn instance_copy(source: &Service, index: usize) -> Service {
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

/// The config a mint builds against: the config of record with this copy in it, replacing a
/// service already carrying its name, since a config of the same copy's name may have
/// authored it.
fn mint_config(config: &Config, copy: &Service) -> Config {
    let mut cfg = config.clone();
    match cfg.services.iter_mut().find(|s| s.name == copy.name) {
        Some(slot) => *slot = copy.clone(),
        None => cfg.services.push(copy.clone()),
    }
    cfg
}

/// Every method forwards to `inner` first and untouched, then folds; forwarding first also
/// keeps the fold off the host's registry lock.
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
        // The terminal stop edge: a retire's second half, and an operator's stop of an
        // ephemeral, which drops it too. Not while draining, so a winding-down dashboard
        // keeps its cards.
        if self.draining.load(Ordering::SeqCst) {
            return;
        }
        let Some((base, index)) = self.locate(service) else {
            return;
        };
        // The base parks the pool; it is never removed.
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
        // Every drain lands here, an operator's `r` on a copy included; transient there,
        // since the re-arm puts the member back to idle. Meanwhile a draining copy is not
        // capacity.
        self.set_member(service, Member::Retiring);
    }

    fn restart_after_run(&self, service: &str) {
        // The member stays capacity while its run ends: the drain lands on `service_stopping`.
        self.inner.restart_after_run(service);
    }

    fn run_started(&self, service: &str) {
        self.inner.run_started(service);
        self.set_member(service, Member::Busy);
    }

    fn run_item(&self, service: &str, item: &Item) {
        self.inner.run_item(service, item);
    }

    fn run_named(&self, service: &str, run: &str) {
        self.inner.run_named(service, run);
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

    fn run_parked(&self, service: &str, elapsed: Duration) {
        self.inner.run_parked(service, elapsed);
        self.set_member(service, self.idle_now());
    }

    fn run_stopped(&self, service: &str, elapsed: Duration) {
        self.inner.run_stopped(service, elapsed);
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
        // Dropped like a retired copy, but not on the first announcement: an init fault is
        // announced while the entry is still `Running`, and again once it is `Stopped`, and
        // `Remove` acts from `Stopped` alone. Told apart by the member's own state.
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
                // A never-armed mint is not in the table, so this inserts; its patience is
                // spent, so a crashing mint stops the pool rather than spinning it.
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
        // The base is left alone on both edges; the operator's `s` recovers it.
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
        // Leaked but alive: forget the member but keep its index taken, or the next mint
        // would `Insert` onto a name the supervisor still holds.
        let mut pools = self.pools();
        if let Some(pool) = pools.get_mut(&base) {
            pool.members.remove(&index);
            if pool.retiring_index() == Some(index) {
                pool.retiring = None;
            }
        }
    }

    fn quit_requested(&self, service: &str) -> Result<(), String> {
        self.inner.quit_requested(service)
    }

    fn daemon_call(
        &self,
        service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.inner.daemon_call(service, target, request, stop)
    }

    fn machine(&self, service: &str) -> Option<String> {
        self.inner.machine(service)
    }

    fn reload_requested(&self, service: &str) -> Result<(), String> {
        self.inner.reload_requested(service)
    }

    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        self.inner
            .queue_capacity_requested(service, queue, capacity);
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
        // A wait at a door is not work: folding it `Busy` would grow the pool against a lane
        // that admits nothing. A run is due, though, so it is no spare either. `run_started`
        // closes it.
        self.set_member(service, Member::Queued);
    }

    fn queue_waiting_to_poll(&self, service: &str, queue: &str) {
        self.inner.queue_waiting_to_poll(service, queue);
        // The beat waits before it polls, having claimed nothing: a spare, keeping the idle
        // spell it had. `check_started` closes it.
        self.set_member(
            service,
            Member::QueuedToPoll {
                since: self.clock.now(),
            },
        );
    }

    fn run_queue_waiting(&self, service: &str, queue: &str) {
        // Forward only: a copy whose run waits mid-run on a lane is still occupied, not spare.
        self.inner.run_queue_waiting(service, queue);
    }

    fn run_queue_entered(&self, service: &str) {
        self.inner.run_queue_entered(service);
    }

    fn check_started(&self, service: &str) {
        self.inner.check_started(service);
        // A poll is not occupation. It also closes a `queue_waiting_to_poll`, keeping the
        // spell the wait carried.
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
    use afkd_engine::testutil::RecordingReporter;
    use afkd_lang::MAX_INSTANCES;
    use afkd_system::SignalListener;

    use super::*;
    use crate::status::StatusHandle;
    use crate::testconfig::{load_src, load_tree};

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

        /// Moves the clock forward.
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
                Arc::new(crate::headless::NoDialer),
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
                false,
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
                    ProviderSettings::new(BTreeMap::new()),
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
                .map_or_default(|p| p.members.iter().map(|(k, m)| (*k, *m)).collect())
        }
    }

    /// The daemon transcript a [`Harness::logging`] (or a [`PoolRun`]) wrote to `home`.
    fn daemon_log(home: &std::path::Path) -> String {
        std::fs::read_to_string(home.join(afkd_wire::paths::DAEMON_LOG_FILENAME))
            .expect("the daemon log exists")
    }

    /// A single-service `instances on({"*": n(10)})` config whose trigger claims work.
    const POOLED: &str = r#"import "afkd"; import "svc:interval"

        bosse :: service(interval) {
          every     50ms
          instances on({ "*": n(10) })
          on_run proc(run: afkd.Run) {
            $ true
          }
        }
        "#;

    /// The config at fault: the same `on` pool, on a **paused** lane. The lane admits
    /// nothing, so every run parks at its door.
    const HELD: &str = r#"import "afkd"; import "svc:interval"

        hold :: queue { capacity 0 }

        bosse :: service(interval) {
          every     1h
          instances on({ "*": n(10) })
          queue     hold
          on_run proc(run: afkd.Run) {
            $ true
          }
        }
        "#;

    /// A pool of up to [`MAX_INSTANCES`] copies with `members`, no in-flight action, `taken`
    /// derived from the members.
    fn pool_with(members: &[(usize, Member)]) -> Pool {
        let mut pool = Pool::new("bosse.0".to_owned(), MAX_INSTANCES);
        for (index, member) in members {
            pool.members.insert(*index, *member);
            pool.taken.insert(*index);
        }
        pool
    }

    /// An idle member that has been idle for `ago` at `now`.
    fn idle_for(now: Instant, ago: Duration) -> Member {
        Member::Idle {
            since: now.checked_sub(ago).unwrap(),
        }
    }

    /// A member waiting at a lane's door before its poll, idle for `ago` at `now`.
    fn waiting_for(now: Instant, ago: Duration) -> Member {
        Member::QueuedToPoll {
            since: now.checked_sub(ago).unwrap(),
        }
    }

    /// `pool` with `edit` applied: the in-flight and drain fields a row sets by hand.
    fn edited(mut pool: Pool, edit: impl FnOnce(&mut Pool)) -> Pool {
        edit(&mut pool);
        pool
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

    // --- the decision function, one row per rule -------------------------------

    #[test]
    fn decide_applies_each_pool_rule() {
        let now = Instant::now();
        let cool = TEST_COOL_DOWN;
        let just_under = cool.checked_sub(Duration::from_millis(1)).unwrap();
        let idle = |ago| idle_for(now, ago);
        let waiting = |ago| waiting_for(now, ago);
        let all_busy: Vec<(usize, Member)> =
            (0..MAX_INSTANCES).map(|k| (k, Member::Busy)).collect();
        let four = |queued: Option<usize>| {
            let mut members: Vec<(usize, Member)> = (0..4).map(|k| (k, Member::Busy)).collect();
            if let Some(k) = queued {
                members[k].1 = Member::Queued;
            }
            pool_with(&members)
        };
        let check = |label: &str, pool: &Pool, want: Option<Action>| {
            assert_eq!(decide(pool, now, cool), want, "{label}");
        };
        for (label, pool, want) in [
            // The invariant itself: the moment the last spare is taken the pool grows —
            // once, at the lowest free index, not once per busy member.
            (
                "no spare: one mint at the lowest free index",
                pool_with(&[(0, Member::Busy), (1, Member::Busy), (3, Member::Busy)]),
                Some(Action::Spawn(2)),
            ),
            (
                "a spare not yet idle the whole cool-down stays",
                pool_with(&[(0, idle(cool * 2)), (1, idle(just_under))]),
                None,
            ),
            (
                "the cool-down boundary is inclusive",
                pool_with(&[(0, idle(cool * 2)), (1, idle(cool))]),
                Some(Action::Retire(1)),
            ),
            (
                "the coldest cooled spare is the one shed",
                pool_with(&[(0, idle(cool)), (1, idle(cool * 2)), (2, idle(cool * 3))]),
                Some(Action::Retire(2)),
            ),
            // "Keep one warm" is the whole point: a lone spare stays for any age at all.
            (
                "the last spare is never retired",
                pool_with(&[(0, Member::Busy), (1, idle(cool * 10_000))]),
                None,
            ),
            (
                "the base is never retired even when it is the coldest",
                pool_with(&[(0, idle(cool * 10)), (1, idle(cool))]),
                Some(Action::Retire(1)),
            ),
            (
                "a base that alone has cooled is kept",
                pool_with(&[(0, idle(cool * 10)), (1, idle(Duration::ZERO))]),
                None,
            ),
            ("the ceiling counts the base", pool_with(&all_busy), None),
            // The ceiling is the pool's own, the N of its `n(N)`, not the language's bound.
            (
                "a pool of ceiling 2 with both members busy mints nothing",
                edited(pool_with(&[(0, Member::Busy), (1, Member::Busy)]), |p| {
                    p.ceiling = 2;
                }),
                None,
            ),
            (
                "a pool of ceiling 3 with two busy members mints index 2",
                edited(pool_with(&[(0, Member::Busy), (1, Member::Busy)]), |p| {
                    p.ceiling = 3;
                }),
                Some(Action::Spawn(2)),
            ),
            (
                "a pool of ceiling 3 never mints past index 2, whatever is taken",
                edited(pool_with(&[(0, Member::Busy)]), |p| {
                    p.ceiling = 3;
                    p.taken.extend([1, 2]);
                }),
                None,
            ),
            // A draining member keeps its slot and its index until it drops, so a pool full
            // *because* one copy is on its way out does not overshoot the cap by it.
            (
                "a full pool shedding a copy stays at the ceiling",
                edited(pool_with(&all_busy), |p| {
                    p.members.insert(MAX_INSTANCES - 1, Member::Retiring);
                    p.retiring = Some((MAX_INSTANCES - 1, now));
                }),
                None,
            ),
            (
                "a mint in flight blocks a second mint",
                edited(pool_with(&[(0, Member::Busy)]), |p| p.minting = Some(1)),
                None,
            ),
            // The sanctioned asymmetry: the retire arm demands two real spares, so
            // shedding the coldest while a mint lands is the ordinary shrink, not churn.
            (
                "a retire may pass a mint in flight",
                edited(
                    pool_with(&[(0, idle(cool * 2)), (1, idle(cool * 2))]),
                    |p| p.minting = Some(2),
                ),
                Some(Action::Retire(1)),
            ),
            // Three cooled members, deliberately: the retiring one is filtered out of
            // `idle`, so with only two the "more than one idle" test would decline on its
            // own and the row would pass with the gate deleted.
            (
                "a retire in flight blocks a second retire",
                edited(
                    pool_with(&[
                        (0, idle(cool * 2)),
                        (1, idle(cool * 2)),
                        (2, idle(cool * 2)),
                    ]),
                    |p| p.retiring = Some((1, now)),
                ),
                None,
            ),
            (
                "a reload-forced drain still retires one at a time",
                edited(
                    pool_with(&[
                        (0, idle(cool * 2)),
                        (1, idle(cool * 2)),
                        (2, idle(cool * 2)),
                    ]),
                    |p| {
                        p.retiring = Some((1, now));
                        p.retire_all = true;
                    },
                ),
                None,
            ),
            // A cooled spare is only retired while a second member is idle, but that one
            // can take work a moment later; a graceful stop can take as long as its run.
            (
                "a retire in flight never blocks a mint, nor lends it its index",
                edited(
                    pool_with(&[(0, Member::Busy), (1, Member::Retiring), (2, Member::Busy)]),
                    |p| p.retiring = Some((1, now)),
                ),
                Some(Action::Spawn(3)),
            ),
            // A copy whose `Stop` is on the wire can fold back to `Idle` if its trigger wins
            // a run first; counting it as the spare would decline the mint for the drain.
            (
                "a copy with its stop on the wire is never the spare",
                edited(
                    pool_with(&[
                        (0, Member::Busy),
                        (1, idle(Duration::ZERO)),
                        (2, Member::Busy),
                    ]),
                    |p| p.retiring = Some((1, now)),
                ),
                Some(Action::Spawn(3)),
            ),
            (
                "the cooled spare goes and a busy higher copy keeps its index",
                pool_with(&[
                    (0, idle(Duration::ZERO)),
                    (1, idle(cool)),
                    (2, Member::Busy),
                ]),
                Some(Action::Retire(1)),
            ),
            // A force-abandoned copy's index stays `taken` while its leaked thread lives;
            // `Insert` is a no-op on a live name, so minting onto it would wedge.
            (
                "a taken but memberless index is stepped over",
                edited(pool_with(&[(0, Member::Busy)]), |p| p.taken.extend([1, 2])),
                Some(Action::Spawn(3)),
            ),
            (
                "with every index taken the pool declines rather than collide",
                edited(pool_with(&[(0, Member::Busy)]), |p| {
                    p.taken.extend(1..MAX_INSTANCES);
                }),
                None,
            ),
            // A reload whose base changed drains the copies whatever they are doing.
            (
                "retire_all takes the lowest copy, busy or not",
                edited(
                    pool_with(&[
                        (0, idle(Duration::ZERO)),
                        (1, Member::Busy),
                        (2, idle(Duration::ZERO)),
                    ]),
                    |p| p.retire_all = true,
                ),
                Some(Action::Retire(1)),
            ),
            (
                "retire_all takes the next copy once that one drops",
                edited(
                    pool_with(&[(0, idle(Duration::ZERO)), (2, idle(Duration::ZERO))]),
                    |p| p.retire_all = true,
                ),
                Some(Action::Retire(2)),
            ),
            (
                "retire_all never takes the base",
                edited(pool_with(&[(0, idle(Duration::ZERO))]), |p| {
                    p.retire_all = true;
                }),
                None,
            ),
            // A drain must be able to stop a copy parked at a shut door, or the flag never
            // clears and this pool answers `None` for the rest of the run.
            (
                "retire_all drains a queued ephemeral",
                edited(
                    pool_with(&[(0, idle(Duration::ZERO)), (1, Member::Queued)]),
                    |p| p.retire_all = true,
                ),
                Some(Action::Retire(1)),
            ),
            // The whole shape of the fault: one copy at a door that admits nothing holds the
            // mint, since another copy would only join the same line one deeper.
            (
                "a base waiting with a run due grows for nobody",
                pool_with(&[(0, Member::Queued)]),
                None,
            ),
            (
                "a waiting base alone grows for nobody",
                pool_with(&[(0, waiting(Duration::ZERO))]),
                None,
            ),
            (
                "a lane of one settles at the base plus one at the door with a run due",
                pool_with(&[(0, Member::Busy), (1, Member::Queued)]),
                None,
            ),
            (
                "a lane of two settles at two running plus one waiting to poll",
                pool_with(&[
                    (0, Member::Busy),
                    (1, Member::Busy),
                    (2, waiting(cool * 10)),
                ]),
                None,
            ),
            (
                "one copy with a run due among busy ones is still the bottleneck",
                four(Some(2)),
                None,
            ),
            (
                "the same pool with nothing queued grows",
                four(None),
                Some(Action::Spawn(4)),
            ),
            // A wait for a due run is neither work nor a spare, and such a base is in
            // service, not parked: the pool keeps its last warm spare however long it has
            // cooled …
            (
                "a base waiting with a run due keeps its one cooled spare",
                pool_with(&[(0, Member::Queued), (1, idle(cool * 2))]),
                None,
            ),
            // … and sheds only the cooled surplus …
            (
                "a base waiting with a run due sheds its cooled surplus",
                pool_with(&[(0, Member::Queued), (1, idle(cool)), (2, idle(cool * 2))]),
                Some(Action::Retire(2)),
            ),
            // … while the copies waiting with a run due are never retired for age.
            (
                "copies waiting with a run due are never retired for age",
                pool_with(&[
                    (0, idle(Duration::ZERO)),
                    (1, Member::Queued),
                    (2, Member::Queued),
                ]),
                None,
            ),
            // A wait before the poll has claimed nothing: that copy is a spare, so a shut
            // lane sheds its waiters one at a time, coldest first, down to the base.
            (
                "a shut lane sheds the coldest waiting copy",
                pool_with(&[
                    (0, waiting(cool * 4)),
                    (1, waiting(cool)),
                    (2, waiting(cool * 2)),
                    (3, waiting(cool * 3)),
                    (4, waiting(just_under)),
                ]),
                Some(Action::Retire(3)),
            ),
            (
                "the base and one cooled waiting copy: the copy goes",
                pool_with(&[(0, waiting(cool * 10)), (1, waiting(cool))]),
                Some(Action::Retire(1)),
            ),
            (
                "a shut lane keeps the base as its one waiter",
                pool_with(&[(0, waiting(cool * 10))]),
                None,
            ),
            (
                "one idle and two cooled waiters keep exactly one spare",
                pool_with(&[
                    (0, Member::Busy),
                    (1, idle(Duration::ZERO)),
                    (2, waiting(cool * 2)),
                    (3, waiting(cool * 3)),
                ]),
                Some(Action::Retire(3)),
            ),
            (
                "the coldest of idle and waiting goes, an idle one included",
                pool_with(&[
                    (0, Member::Busy),
                    (1, idle(cool * 3)),
                    (2, waiting(cool * 2)),
                ]),
                Some(Action::Retire(1)),
            ),
            (
                "a lone waiting spare stays",
                pool_with(&[(0, Member::Busy), (1, waiting(cool * 10_000))]),
                None,
            ),
            (
                "a waiter not yet cooled stays",
                pool_with(&[(0, idle(cool * 2)), (1, waiting(just_under))]),
                None,
            ),
            // Three cooled waiters, for the same reason as the idle row above.
            (
                "a retire in flight blocks a second waiter's retire",
                edited(
                    pool_with(&[
                        (0, waiting(cool * 2)),
                        (1, waiting(cool * 2)),
                        (2, waiting(cool * 2)),
                    ]),
                    |p| p.retiring = Some((1, now)),
                ),
                None,
            ),
            (
                "a waiting copy with its stop on the wire is never the spare",
                edited(
                    pool_with(&[
                        (0, Member::Busy),
                        (1, waiting(Duration::ZERO)),
                        (2, Member::Busy),
                    ]),
                    |p| p.retiring = Some((1, now)),
                ),
                Some(Action::Spawn(3)),
            ),
            (
                "retire_all drains a copy waiting to poll",
                edited(
                    pool_with(&[(0, idle(Duration::ZERO)), (1, waiting(Duration::ZERO))]),
                    |p| p.retire_all = true,
                ),
                Some(Action::Retire(1)),
            ),
            (
                "a pool that never armed mints nothing",
                Pool::new("bosse.0".into(), MAX_INSTANCES),
                None,
            ),
        ] {
            check(label, &pool, want);
        }

        // A parked base is out of service: it never mints, and it sheds every copy — on
        // their cool-downs, one at a time, down to the last one — rather than leaving them
        // polling their board forever.
        for base in PARKED_BASES {
            for (label, pool, want) in [
                (
                    "every copy busy mints nothing",
                    parked_pool(base, &[(1, Member::Busy), (2, Member::Busy)]),
                    None,
                ),
                (
                    "the cool-down still rules",
                    parked_pool(base, &[(1, idle(just_under)), (2, idle(Duration::ZERO))]),
                    None,
                ),
                // The coldest is the *higher* index here, so the order is proved rather
                // than inherited from the map's key order.
                (
                    "the coldest copy goes first",
                    parked_pool(base, &[(1, idle(cool)), (2, idle(cool * 2))]),
                    Some(Action::Retire(2)),
                ),
                (
                    "the last copy goes too",
                    parked_pool(base, &[(1, idle(cool))]),
                    Some(Action::Retire(1)),
                ),
                (
                    "a waiting copy goes too",
                    parked_pool(base, &[(1, waiting(cool))]),
                    Some(Action::Retire(1)),
                ),
                (
                    "the coldest of idle and waiting goes first",
                    parked_pool(base, &[(1, idle(cool)), (2, waiting(cool * 2))]),
                    Some(Action::Retire(2)),
                ),
                (
                    "a copy waiting with a run due stays",
                    parked_pool(base, &[(1, Member::Queued)]),
                    None,
                ),
                (
                    "one copy at a time",
                    edited(
                        parked_pool(base, &[(1, idle(cool)), (2, Member::Retiring)]),
                        |p| p.retiring = Some((2, now)),
                    ),
                    None,
                ),
                // Rule 4 guards the mint only: a pool that spent its mint patience still
                // drains once parked.
                (
                    "a crash-limited pool still drains",
                    edited(parked_pool(base, &[(1, idle(cool))]), |p| {
                        p.mint_crashes = MINT_CRASH_LIMIT;
                    }),
                    Some(Action::Retire(1)),
                ),
            ] {
                check(&format!("{label} ({base:?} base)"), &pool, want);
            }
        }
    }

    #[test]
    fn a_runs_claimed_item_reaches_the_reporter_the_pool_decorates() {
        let seen = Arc::new(RecordingReporter::new().recording_items());
        let daemon = Arc::new(DaemonLog::disabled());
        let status = Arc::new(HeadlessReporter::new(
            Arc::new(crate::headless::InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(crate::headless::NoDialer),
        ));
        let (control, _controls) = control_channel();
        let autoscale = Autoscale::install(
            Arc::clone(&seen) as Arc<dyn Reporter>,
            status,
            control,
            daemon,
            None,
            ManualClock::new() as Arc<dyn Clock + Send + Sync>,
            TEST_COOL_DOWN,
            Arc::new(load_src(POOLED)),
            false,
        );
        autoscale.run_started("bosse.1");
        autoscale.run_item("bosse.1", &Item::new("ENG-1718", "linear:ENG-1718"));
        assert_eq!(
            seen.snapshot(),
            ["run_started:bosse.1", "run_item:bosse.1:ENG-1718"]
        );
    }

    #[test]
    fn a_run_asks_the_reporter_the_pool_decorates_for_its_machine() {
        let joined = Arc::new(RecordingReporter::new().joined_as("orbit ✓ 日本"));
        let daemon = Arc::new(DaemonLog::disabled());
        let status = Arc::new(HeadlessReporter::new(
            Arc::new(crate::headless::InterruptInbox::new()),
            Arc::new(SignalListener::install().expect("install")),
            Arc::clone(&daemon),
            Arc::new(crate::headless::NoDialer),
        ));
        let (control, _controls) = control_channel();
        let autoscale = Autoscale::install(
            joined as Arc<dyn Reporter>,
            status,
            control,
            daemon,
            None,
            ManualClock::new() as Arc<dyn Clock + Send + Sync>,
            TEST_COOL_DOWN,
            Arc::new(load_src(POOLED)),
            false,
        );
        assert_eq!(
            autoscale.machine("bosse.1").as_deref(),
            Some("orbit ✓ 日本"),
            "a pooled copy's run names the machine the feed under the pool was joined as"
        );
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
            "ops.bosse.0",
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

    // --- a copy at a lane's door is never capacity; before its poll it is a spare --

    /// A harness whose `bosse` is armed and parked at the `hold` lane's door with a run
    /// already due — the runner path's fold every close below starts from.
    fn waiting_at_the_door() -> Harness {
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.queue_waiting("bosse.0", "hold");
        h
    }

    /// [`waiting_at_the_door`] for a beat that waits before it polls: the claim-bearing
    /// path's fold.
    fn waiting_to_poll() -> Harness {
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.queue_waiting_to_poll("bosse.0", "hold");
        h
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
        // lane, having claimed nothing yet. The idle spell it armed with runs on through
        // the wait and the poll, so the cool-down counts from the arm, not the door-exit.
        let h = waiting_to_poll();
        let armed = h.clock.now();
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.check_started("bosse.0");
        assert_eq!(
            h.members("bosse.0"),
            vec![(0, Member::Idle { since: armed })],
            "winning the lane keeps the spell the wait carried",
        );

        // A wait a stop cuts short is closed by neither, by contract — the drain's own
        // edge lands microseconds later and folds `Retiring`, so a doomed waiter is never
        // counted as capacity. Either wait.
        for h in [waiting_at_the_door(), waiting_to_poll()] {
            h.autoscale.service_stopping("bosse.0");
            assert_eq!(h.members("bosse.0"), vec![(0, Member::Retiring)]);
        }
    }

    #[test]
    fn a_wait_to_poll_never_restarts_the_idle_clock() {
        // A spare on a contended lane queues on most beats. If the wait, or the poll that
        // follows it, refreshed the idle stamp, the spare would never cool down. Arm two
        // copies, have both wait at the door and then poll across the whole cool-down, and
        // assert the copy keeps its arm instant throughout and still retires.
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        let armed = h.clock.now();
        for _ in 0..10 {
            h.clock.advance(TEST_COOL_DOWN / 5);
            for copy in ["bosse.0", "bosse.1"] {
                h.autoscale.queue_waiting_to_poll(copy, "hold");
            }
            assert_eq!(
                h.members("bosse.0")[1],
                (1, Member::QueuedToPoll { since: armed }),
                "the wait carries the spell in",
            );
            for copy in ["bosse.0", "bosse.1"] {
                h.autoscale.check_started(copy);
                h.autoscale.check_finished(copy);
            }
            assert_eq!(
                h.members("bosse.0")[1],
                (1, Member::Idle { since: armed }),
                "and the poll carries it out",
            );
        }
        let _ = h.drain();
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Stop:bosse.1".to_owned()],
            "the spare cooled down though it queued on every beat",
        );
    }

    #[test]
    fn a_wait_for_a_due_run_still_drops_the_idle_clock() {
        // A copy waiting with a run already due holds that run: stopping it would lose it.
        // So its wait drops the spell and it is never retired for age, however long the lane
        // stays shut; only the run's end starts a fresh spell.
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.autoscale.queue_waiting("bosse.1", "hold");
        h.clock.advance(TEST_COOL_DOWN * 10);
        let _ = h.drain();
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "a due run's waiter stays");
        assert_eq!(h.members("bosse.0")[1], (1, Member::Queued));

        h.autoscale.run_started("bosse.1");
        h.autoscale.run_ok("bosse.1", Duration::ZERO);
        h.clock.advance(
            TEST_COOL_DOWN
                .checked_sub(Duration::from_millis(1))
                .unwrap(),
        );
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            Vec::<String>::new(),
            "its spell restarted at the run's end",
        );
        h.clock.advance(Duration::from_millis(1));
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_owned()]);
    }

    /// Settles the retire the last tick sent: the stop's two edges, which drop the copy.
    fn settle_retire(h: &Harness, copy: &str) {
        h.autoscale.service_stopping(copy);
        h.autoscale.service_paused(copy, true);
        assert_eq!(h.drain(), vec![format!("Remove:{copy}")], "{copy} drops");
    }

    #[test]
    fn a_pool_waiting_to_poll_on_a_shut_lane_sheds_to_its_base() {
        // The symptom: a pool grown to five behind a lane brownout holds shut, every copy's
        // beat parked at the door before its poll. All five are spares, so the four copies
        // retire on their clocks — longest-idle first, one per settled stop — and the base
        // stays as the pool's one waiter.
        let h = Harness::new(HELD);
        for copy in 0..5 {
            let name = sibling("bosse.0", copy);
            h.autoscale.service_armed(&name);
            h.autoscale.queue_waiting_to_poll(&name, "hold");
            h.clock.advance(Duration::from_secs(60));
        }
        h.clock.advance(TEST_COOL_DOWN);
        let _ = h.drain();
        for copy in ["bosse.1", "bosse.2", "bosse.3", "bosse.4"] {
            h.autoscale.tick();
            assert_eq!(h.drain(), vec![format!("Stop:{copy}")], "the coldest goes");
            h.autoscale.tick();
            assert_eq!(h.drain(), Vec::<String>::new(), "one retire at a time");
            settle_retire(&h, copy);
        }
        assert!(
            matches!(h.members("bosse.0")[..], [(0, Member::QueuedToPoll { .. })]),
            "the base is kept, still waiting: {:?}",
            h.members("bosse.0"),
        );
        h.clock.advance(TEST_COOL_DOWN * 10);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "and nothing grows or goes");

        // A busy base, one copy idle and the rest at the door: still exactly one spare
        // kept. `bosse.2` won the lane and ran, so it is the latest to idle and it stays.
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        for copy in ["bosse.1", "bosse.2", "bosse.3"] {
            h.autoscale.service_armed(copy);
            h.autoscale.queue_waiting_to_poll(copy, "hold");
            h.clock.advance(Duration::from_secs(60));
        }
        h.autoscale.check_started("bosse.2");
        h.autoscale.run_started("bosse.2");
        h.autoscale.run_ok("bosse.2", Duration::ZERO);
        h.clock.advance(TEST_COOL_DOWN);
        let _ = h.drain();
        for copy in ["bosse.1", "bosse.3"] {
            h.autoscale.tick();
            assert_eq!(h.drain(), vec![format!("Stop:{copy}")], "a waiter goes");
            settle_retire(&h, copy);
        }
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "the last spare stays");
        assert_eq!(
            h.members("bosse.0")
                .into_iter()
                .map(|(k, m)| (k, m.spare_since().is_some()))
                .collect::<Vec<_>>(),
            vec![(0, false), (2, true)],
            "a busy base and exactly one spare",
        );
    }

    // --- a poll is never occupation --------------------------------------------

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
            vec!["Stop:bosse.1".to_owned()],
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
            Some(("bosse.1".to_owned(), "idle past the cool-down")),
        );
        assert_eq!(h.members("bosse.0")[1], (1, Member::Retiring));
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(1));
    }

    #[test]
    fn a_retire_of_a_waiting_copy_commits_and_backs_off_once_it_runs() {
        // The commit's re-read accepts a copy still waiting before its poll — it has
        // claimed nothing — and backs off from one whose wait has since become a run.
        let h = Harness::new(HELD);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.service_armed("bosse.1");
        h.autoscale.service_armed("bosse.2");
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.queue_waiting_to_poll("bosse.1", "hold");
        assert_eq!(
            h.autoscale.commit_retire("bosse.0", 1),
            Some(("bosse.1".to_owned(), "idle past the cool-down")),
            "a waiter is retired as a spare",
        );
        assert_eq!(h.members("bosse.0")[1], (1, Member::Retiring));

        h.autoscale.queue_waiting_to_poll("bosse.2", "hold");
        h.autoscale.check_started("bosse.2");
        h.autoscale.run_started("bosse.2");
        assert_eq!(h.autoscale.commit_retire("bosse.0", 2), None, "it runs now");
        assert_eq!(
            h.members("bosse.0")[2],
            (2, Member::Busy),
            "not overwritten"
        );

        // And a wait for a due run is never confirmed as a spare.
        h.autoscale.run_ok("bosse.2", Duration::ZERO);
        h.autoscale.queue_waiting("bosse.2", "hold");
        assert_eq!(
            h.autoscale.commit_retire("bosse.0", 2),
            None,
            "a run is due"
        );
        assert_eq!(h.members("bosse.0")[2], (2, Member::Queued));
    }

    #[test]
    fn a_reload_forced_drain_retires_a_busy_copy_without_confirming_it() {
        // The confirm is the cool-down arm's business only: a copy whose recipe left the
        // config is retired whatever it is doing (rule 2), so the forced drain skips the
        // re-read — and narrates its own reason, read from the live pool.
        let h = grown();
        reload_onto(
            &h,
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {
              every     5m
              instances on({ "*": n(10) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        h.autoscale.run_started("bosse.1");
        assert_eq!(
            h.autoscale.commit_retire("bosse.0", 1),
            Some(("bosse.1".to_owned(), "pool base changed")),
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
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_owned()]);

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
            vec!["Insert:bosse.2".to_owned(), "Start:bosse.2".to_owned()]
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
    fn a_retire_that_never_settles_expires_frees_the_pool_and_keeps_its_index() {
        // The freeze: a `Stop` is cooperative and open-ended, so a copy
        // whose run or `cleanup` never returns would hold the retire slot for the rest of
        // the daemon's life. The slot expires instead, and the pool sheds a *different*
        // cooled spare while the wedged one drains. Up to the boundary the one-at-a-time
        // guarantee is unchanged, and that leg is not vacuous: two members are idle and
        // cooled, so rule 6 would fire but for the gate.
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
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_owned()]);
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(1));

        // The stamp is `commit_retire`'s own clock read and nothing else: five sixths of
        // the bound, spent ticking and folding unrelated edges, hold the slot. A stamp a
        // passing tick refreshed would recede the boundary by a tick on every tick.
        for _ in 0..5 {
            h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
            h.autoscale.run_started("bosse.0");
            h.autoscale.run_ok("bosse.0", Duration::ZERO);
            h.autoscale.tick();
            assert_eq!(h.drain(), Vec::<String>::new(), "one retire at a time");
        }

        // The last sixth lands on the boundary the commit set.
        h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.2".to_owned()]);
        assert_eq!(h.autoscale.pools()["bosse.0"].retiring_index(), Some(2));
        assert_eq!(said("bosse.1"), 1, "the release is narrated");

        // A wedged pool says so once per copy, on the edge — a line per tick would bury the
        // daemon log. Ticking on within the second slot's bound repeats nothing …
        for _ in 0..5 {
            h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
            h.autoscale.tick();
        }
        assert_eq!(h.drain(), Vec::<String>::new());
        assert_eq!((said("bosse.1"), said("bosse.2")), (1, 0));
        // … and the second expiry is the positive control that later ticks still reach the
        // transcript. Only the base is idle now, so nothing is left to shed.
        h.clock.advance(RETIRE_SETTLE_LIMIT / 6);
        h.autoscale.tick();
        h.clock.advance(TEST_COOL_DOWN);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "no spare left to retire");
        assert_eq!((said("bosse.1"), said("bosse.2")), (1, 1));

        // Releasing the slot does not release the *name*. The wedged copies are still
        // live, and `Insert` is a no-op on a live name, so each keeps its index in
        // `taken` and its `Retiring` state, and the mint the base's next run asks for
        // steps over both.
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.3".to_owned(), "Start:bosse.3".to_owned()],
            "the mint takes a free index, and no control is re-sent to a wedged copy",
        );
        let pools = h.autoscale.pools();
        let pool = &pools["bosse.0"];
        for wedged in [1, 2] {
            assert!(pool.taken.contains(&wedged), "{wedged} stays reserved");
            assert_eq!(
                pool.members[&wedged],
                Member::Retiring,
                "{wedged} is never capacity again"
            );
        }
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
            vec!["Stop:bosse.1".to_owned()],
            "the copy that has idled longest goes first",
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new(), "one copy at a time");

        // Its terminal edge drops it and frees its index, exactly as an ordinary retire's
        // second half does.
        h.autoscale.service_paused("bosse.1", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_owned()]);

        // A minute more, so the last copy is strictly past its cool-down rather than
        // sitting on the inclusive boundary — that boundary is `a_second_idle_copy_is_
        // retired_only_after_the_cool_down`'s business.
        h.clock.advance(Duration::from_secs(60));
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Stop:bosse.2".to_owned()],
            "including the last copy: a parked pool keeps no spare warm",
        );
        h.autoscale.service_paused("bosse.2", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.2".to_owned()]);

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
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_owned()]);
        assert_eq!(h.members("bosse.0"), vec![(0, h.members("bosse.0")[0].1)]);

        // The index came back: the next mint reuses it rather than skipping to 2.
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_owned(), "Start:bosse.1".to_owned()],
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
            vec!["Insert:bosse.1".to_owned(), "Start:bosse.1".to_owned()],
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
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_owned()]);
        assert_eq!(h.members("bosse.0").len(), 1, "the crashed copy is gone");
    }

    #[test]
    fn three_crashed_mints_stop_the_pool_from_trying() {
        // The edge "if mints keep crashing, the pool stops trying, loudly", driven through
        // the real fold: each crashed mint spends one of the pool's three tries, and the
        // fourth tick decides nothing at all.
        let h = Harness::new(POOLED);
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        for attempt in 1..=MINT_CRASH_LIMIT {
            h.autoscale.tick();
            assert_eq!(
                h.drain(),
                vec!["Insert:bosse.1".to_owned(), "Start:bosse.1".to_owned()],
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
            r#"import "afkd"; import "svc:interval"

            alpha :: service(interval) {
              every 1h
              on_run proc(run: afkd.Run) {
                $ x
              }
            }

            bosse :: service(interval) {
              every 1h; instances on({ "*": n(10) })
              on_run proc(run: afkd.Run) {
                $ x
              }
            }

            zulu :: service(interval) {
              every 1h
              on_run proc(run: afkd.Run) {
                $ x
              }
            }
            "#,
        );
        let mut live = BTreeMap::new();
        live.insert("bosse.0".to_owned(), BTreeSet::from([1, 2]));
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
        assert_eq!(base.pool, Some(PoolSpec::PerMachine(10)));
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
        ("daemon.afk", "\n\nimport \"selfdev\"\nimport \"ship\"\n"),
        (
            "selfdev/board.afk",
            r#"import "afkd"; import "svc:interval"; import "svc:manual"

            discuss :: service(manual) {
              instances on({ "*": n(10) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }

            implement :: service(interval) {
              every 1h
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        ),
        (
            "ship/board.afk",
            r#"import "afkd"; import "svc:interval"

            nightly_release :: service(interval) {
              every 1h
              on_run proc(run: afkd.Run) {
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
        // The roster is the whole of what a claim-bearing trigger's park-owner gate tests an
        // `[afkd-park] service=<name>` marker against: a name **on** it is a sibling's, left alone;
        // a name **off** it is orphaned — renamed or deleted — so the card is narrated as abandoned
        // and taken, badge and all. Built against a config holding only itself, a copy's roster is
        // one name and every sibling's parked card reads as free.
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
        // The collision: the config can already hold a service under the `.N` name the pool
        // is about to mint. Splicing must **replace** that entry in
        // place, not append a second one — a duplicate name would build twice and show up on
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
                &ProviderSettings::new(BTreeMap::new()),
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
    fn run_ticks_returns_when_its_token_is_flipped() {
        // The tick thread is joined right after the supervisor drains, so it must return
        // on the stop and not outlive the run.
        let h = Harness::new(POOLED);
        let stop = StopToken::new();
        stop.stop();
        h.autoscale.run_ticks(&stop);
    }

    // --- the reload hand-off ---------------------------------------------------

    /// Reconciles `old` onto `new` with `running` marked running, through the **real**
    /// `reconcile` — so the verdict the hand-off reads is the one the daemon computes,
    /// not a hand-built struct.
    fn reconcile_of(old: &Config, new: &Config, running: &HashSet<String>) -> Reconcile {
        let cor = crate::reconcile::ConfigOfRecord {
            config: old.clone(),
            ..Default::default()
        };
        crate::reconcile::reconcile(&cor, new, running, &crate::factories::BuiltinSchema)
    }

    /// Hands `h`'s controller a reload of `POOLED` onto `new_src`, with `bosse` and
    /// `bosse.1` running.
    fn reload_onto(h: &Harness, new_src: &str) -> Config {
        let new = load_src(new_src);
        let running: HashSet<String> = ["bosse.0", "bosse.1"]
            .iter()
            .map(ToString::to_string)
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
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {
              every     5m
              instances on({ "*": n(10) })
              on_run proc(run: afkd.Run) {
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
    fn an_unrelated_reload_leaves_a_live_pool_alone() {
        // The common case: a reload that touches another service must not disturb a pool
        // in flight — no stop, no mint, and no drop of a card the config never mentions.
        let h = grown();
        reload_onto(
            &h,
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {
              every     50ms
              instances on({ "*": n(10) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }

            other :: service(interval) {
              every 9m
              on_run proc(run: afkd.Run) {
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
    fn a_reload_that_hands_the_pool_to_a_server_forgets_it_and_touches_nothing_running() {
        // The service stopped being a pool grown here: the daemon now runs a server's
        // configurations, which asks for the copies of an `n(N)` pool itself. Whatever
        // runs under a copy name is the server's business, not the controller's to stop.
        // The controller forgets the pool and sends nothing, ever again.
        let h = grown();
        h.autoscale.serve(true);
        let new = reload_onto(
            &h,
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {
              every     50ms
              instances n(2)
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        assert!(h.autoscale.pools().is_empty(), "the pool is forgotten");
        h.clock.advance(TEST_COOL_DOWN * 10);
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new());
        // …and its copy is no longer spliced into the order, which names only the config's
        // own services.
        assert_eq!(h.autoscale.live_order(&new), ["bosse.0"]);
    }

    #[test]
    fn a_reload_refreshes_a_pools_ceiling() {
        let h = grown();
        assert_eq!(h.autoscale.pools()["bosse.0"].ceiling, 10);
        reload_onto(
            &h,
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {
              every     50ms
              instances on({ "*": n(2) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        assert_eq!(h.autoscale.pools()["bosse.0"].ceiling, 2);
    }

    #[test]
    fn a_drained_pool_grows_again_on_the_reloaded_recipe() {
        // The other half of `retire_all`: the forced drain is a one-off, not a permanent
        // freeze. Once the last ephemeral is gone the flag clears and the pool grows
        // again — this time minting from the config the reload installed.
        let h = grown();
        reload_onto(
            &h,
            r#"import "afkd"; import "svc:interval"

            bosse :: service(interval) {
              every     5m
              instances on({ "*": n(10) })
              on_run proc(run: afkd.Run) {
                $ true
              }
            }
            "#,
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_owned()]);
        h.autoscale.service_paused("bosse.1", true);
        assert_eq!(h.drain(), vec!["Remove:bosse.1".to_owned()]);

        // The base goes busy again: a new copy is minted, and it carries the **new**
        // recipe (the reloaded 5m cadence), because the mint reads the config-of-record
        // the hand-off swapped in.
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_owned(), "Start:bosse.1".to_owned()],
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
            "import \"afkd\"; import \"svc:interval\"\n\nother :: service(interval) {\n  every 9m\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        );
        h.autoscale.tick();
        assert_eq!(h.drain(), vec!["Stop:bosse.1".to_owned()]);
        // The base is never a retire target, however the reload went — and unlike a
        // base-*edit* drain, this pool stays inert once emptied: there is no base left to
        // mint from, so it never grows again.
        h.autoscale.service_paused("bosse.1", true);
        let _ = h.drain();
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(h.drain(), Vec::<String>::new());
    }

    /// An `n(10)` pool of the whole configuration, `bosse`, beside an `on` pool of each
    /// machine, `kerl`, both on triggers that claim work.
    const BOTH_POOLS: &str = r#"import "afkd"; import "svc:interval"

        bosse :: service(interval) {
          every     50ms
          instances n(10)
          on_run proc(run: afkd.Run) {
            $ true
          }
        }

        kerl :: service(interval) {
          every     50ms
          instances on({ "*": n(10) })
          on_run proc(run: afkd.Run) {
            $ true
          }
        }
        "#;

    #[test]
    fn an_n_pool_grows_on_a_machine_of_its_own() {
        let h = Harness::new(&BOTH_POOLS.replace("instances on({ \"*\": n(10) })", ""));
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_owned(), "Start:bosse.1".to_owned()],
            "a busy base mints copy 1, as an `on` pool does"
        );
    }

    #[test]
    fn a_served_daemon_forgets_an_n_pool_and_keeps_an_on_one() {
        let h = Harness::new(BOTH_POOLS);
        for name in ["bosse.0", "kerl.0"] {
            h.autoscale.service_armed(name);
            h.autoscale.run_started(name);
        }
        h.autoscale.serve(true);
        let running: HashSet<String> = ["bosse.0", "kerl.0"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let new = load_src(BOTH_POOLS);
        let result = reconcile_of(&h.autoscale.config(), &new, &running);
        h.autoscale.on_reload(&new, &result, &running);

        assert_eq!(
            h.autoscale.pools().keys().cloned().collect::<Vec<_>>(),
            ["kerl.0"],
            "only the `on` pool is still grown here"
        );
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:kerl.1".to_owned(), "Start:kerl.1".to_owned()],
            "a busy `n(N)` base mints nothing, a busy `on` one does"
        );
    }

    #[test]
    fn a_newly_grown_pool_cannot_collide_with_its_live_copies() {
        // A daemon that stops running a server's configurations grows the `n(N)` pool itself:
        // the copies the server asked for are still running under the very names the fresh
        // pool would mint, and `Insert` is a documented no-op on a live name — so a mint onto
        // one would silently wedge the pool. The fresh pool's `taken` is pre-loaded from the
        // running set and the new config.
        let h = Harness::new(POOLED);
        h.autoscale.serve(true);
        let running: HashSet<String> = ["bosse.0", "bosse.1"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let served = load_src(&POOLED.replace("on({ \"*\": n(10) })", "n(10)"));
        let result = reconcile_of(&h.autoscale.config(), &served, &running);
        h.autoscale.on_reload(&served, &result, &running);
        assert!(
            h.autoscale.pools().is_empty(),
            "a served daemon grows no n(N)"
        );
        h.autoscale.serve(false);
        let result = reconcile_of(&h.autoscale.config(), &served, &running);
        h.autoscale.on_reload(&served, &result, &running);

        // `bosse.1` is live but is not the pool's member — the pool steps over it.
        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.2".to_owned(), "Start:bosse.2".to_owned()],
            "the mint skips the live `bosse.1`",
        );
    }

    // --- end to end over a real supervisor --------------------------------------

    /// The member is folded `Queued` — parked at a lane's door, which is neither capacity
    /// nor something rule 5 may mint against. For [`PoolRun::wait_member`].
    fn folded_queued(member: Option<Member>) -> bool {
        member == Some(Member::Queued)
    }

    /// A real supervisor over an `on` pool config, with the pool controller wired
    /// in exactly as `run_headless` wires it: the controller decorates the observer, is
    /// the reporter every built service reports through, and holds the run's retained
    /// build handles. What the test drives is production wiring, not a stand-in.
    struct PoolRun {
        autoscale: Arc<Autoscale>,
        control: ControlSender,
        events: Arc<RecordingReporter>,
        inbox: Arc<crate::headless::InterruptInbox>,
        handle: std::thread::JoinHandle<afkd_engine::supervisor::Shutdown>,
        home: tempfile::TempDir,
        clock: Arc<ManualClock>,
    }

    impl PoolRun {
        fn start(config: &Config, home: tempfile::TempDir) -> Self {
            Self::start_with(config, home, ProviderRegistry::builtin())
        }

        /// [`Self::start`] under `providers`, for a pool on an installed plugin's kind.
        fn start_with(
            config: &Config,
            home: tempfile::TempDir,
            providers: ProviderRegistry,
        ) -> Self {
            let providers = Arc::new(providers);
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
                Arc::new(crate::headless::NoDialer),
            ));
            let names: Vec<String> = config.services.iter().map(|s| s.name.clone()).collect();
            status.set_status(Arc::new(StatusHandle::new(
                home.path().join("status.json"),
                &home.path().join("afkd.conf"),
                &names,
            )));
            let events = Arc::new(RecordingReporter::new().recording_stopping());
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
                false,
            );
            let observer = Arc::clone(&autoscale) as Arc<dyn Reporter>;
            let (process_groups, active_runs, queues, provider_settings, services) =
                match crate::build_first(
                    &providers,
                    config,
                    crate::select_confiner(config),
                    None,
                    Some(Arc::clone(&observer)),
                    LogFormat::Console,
                    afkd_system::cgroup::MemoryCeilings::unmanaged(),
                )
                .expect("builds")
                {
                    crate::FirstBuild::Ready {
                        process_groups,
                        active_runs,
                        queues,
                        provider_settings,
                        services,
                    } => (
                        process_groups,
                        active_runs,
                        queues,
                        provider_settings,
                        services,
                    ),
                    crate::FirstBuild::Refused(why) => panic!("unexpected refusal: {why}"),
                };
            autoscale.attach_build(
                providers,
                Arc::clone(&process_groups),
                Arc::clone(&active_runs),
                Arc::clone(&queues),
                provider_settings,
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
                std::thread::spawn(move || supervisor.run(&signals, groups.as_ref(), &|_| {}));
            Self {
                autoscale,
                control,
                events,
                inbox,
                handle,
                home,
                clock,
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
            parsed["services"].as_array().map_or_default(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e["name"].as_str().map(str::to_owned))
                    .collect()
            })
        }

        /// Spins until `cond` holds, bounded so a regression fails rather than wedging.
        /// The fold does its drop **after** the wrapped reporter has recorded the event a
        /// `wait_for` returns on, so the two are not the same instant.
        fn wait_until(&self, what: &str, cond: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !cond(self) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Waits until the pool table itself — the state [`decide`] reads — shows
        /// copy `index` folded to a member `want` accepts.
        ///
        /// This is what every `tick()` below is sequenced on. A bare [`Self::wait_for`]
        /// returns on the *recorded* event, which is strictly earlier: the decorator
        /// forwards to `inner` before it folds, in every method these fixtures wait on, so
        /// a `tick` sequenced on the record alone can land in the gap, letting a member
        /// still folded `Idle`/`Busy` answer the rule.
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
            std::fs::read_to_string(self.home.path().join(afkd_wire::paths::DAEMON_LOG_FILENAME))
                .expect("the daemon log exists")
        }
    }

    /// On the real supervisor: a pool whose services wait on a lane declared `capacity 0`
    /// stays one copy wide. Were a waiting copy folded `Busy`, the tick would mint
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
            &load_src(&format!(
                r#"import "afkd"; import "svc:interval"

                daemon {{
                  runs_dir "{work}/runs"
                }}

                hold :: queue {{ capacity 0 }}

                bosse :: service(interval) {{
                  every     1h
                  instances on({{ "*": n(10) }})
                  queue     hold
                  work_dir  "{work}"
                  on_run proc(run: afkd.Run) {{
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
            !run.status_names().contains(&"bosse.1".to_owned()),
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

    /// A registry holding one installed plugin under `root`, `linear`, whose main trigger
    /// kind is a board tracker: the unit-drive spine, which takes its lane before it polls.
    fn linear_registry(root: &std::path::Path) -> ProviderRegistry {
        let dir = root.join("linear");
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(
            dir.join(afkd_plugin_host::plugins::MANIFEST_FILENAME),
            "name = \"linear\"\nversion = \"0.3.1\"\nproto = 2\nshape = \"provider\"\n\
             source = \"https://example.com/linear\"\nexec = \"afkd-linear\"\n\n\
             [[kind]]\nname = \"linear\"\nrole = \"trigger\"\nmain = true\n\
             [[kind.setting]]\nname = \"board\"\ntype = \"str\"\nrequired = true\n\
             [[kind.setting]]\nname = \"every\"\ntype = \"duration\"\n\
             [[kind.slot]]\nname = \"on_run\"\n\
             param = [ { name = \"run\", type = \"afkd.Run\" } ]\n",
        )
        .expect("manifest");
        let (plugins, faults) = afkd_plugin_host::plugins::Plugins::load_from(root);
        assert!(
            faults.is_empty(),
            "the fixture manifest is broken: {faults:?}"
        );
        ProviderRegistry::with_plugins(plugins)
    }

    /// On the real supervisor: an `on` pool on a plugin tracker behind a lane held
    /// shut, as brownout holds `shared.develop`. Every beat takes the lane before it polls, so
    /// every copy parks at the door having claimed nothing — and the plugin's binary is never
    /// spawned, which is what lets a test drive a plugin kind.
    ///
    /// Each copy's wait is the spine beat's own `queue_waiting_to_poll`, through the
    /// production build and the controller as the outermost reporter. The base's one run
    /// is a stand-in, driven into the controller by hand, since a real one would need the
    /// lane open and the plugin answering; it is what lets the pool mint a copy at all.
    #[test]
    fn a_copy_waiting_to_poll_on_a_shut_lane_retires_as_a_spare() {
        let home = tempfile::TempDir::new().unwrap();
        let work = home.path().to_path_buf();
        let providers = linear_registry(&work.join("plugins"));
        let config = crate::testconfig::load_tree_with(
            &[(
                "daemon.afk",
                format!(
                    r#"import "afkd"

                    import "@local/linear"

                    daemon {{
                      runs_dir "{work}/runs"
                    }}

                    hold :: queue {{ capacity 0 }}

                    bosse :: service(linear) {{
                      board     "https://linear.example/acme/板-backlog"
                      every     1h
                      instances on({{ "*": n(10) }})
                      queue     hold
                      work_dir  "{work}"
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}
                    "#,
                    work = work.display(),
                ),
            )],
            &providers,
        );
        let run = PoolRun::start_with(&config, home, providers);
        let waiting = |m: Option<Member>| matches!(m, Some(Member::QueuedToPoll { .. }));

        // The base's first beat parks at the door: a spare, and a cue not to mint.
        run.wait_for("queued_to_poll:bosse.0:hold");
        run.wait_member("`bosse.0` to fold waiting to poll", "bosse.0", 0, waiting);
        for _ in 0..3 {
            run.autoscale.tick();
        }
        assert_eq!(
            run.autoscale.pools()["bosse.0"].members.len(),
            1,
            "no copy grew"
        );
        assert_eq!(run.autoscale.pools()["bosse.0"].minting, None);

        // The stand-in run takes the base's spare away, so the pool mints `bosse.1`, whose
        // first beat parks at the same door. A busy base plus one waiter is the lane-of-N
        // bound, so the pool then holds.
        run.autoscale.run_started("bosse.0");
        run.autoscale.tick();
        run.wait_for("armed:bosse.1");
        run.wait_for("queued_to_poll:bosse.1:hold");
        run.wait_member("`bosse.1` to fold waiting to poll", "bosse.0", 1, waiting);
        run.clock.advance(TEST_COOL_DOWN * 10);
        run.autoscale.tick();
        assert!(
            !run.events.snapshot().iter().any(|e| e == "armed:bosse.2"),
            "a waiter blocks a mint: {:?}",
            run.events.snapshot(),
        );
        assert_eq!(
            run.autoscale.pools()["bosse.0"].retiring_index(),
            None,
            "a lone waiting spare stays",
        );

        // The base frees up: two spares, and the waiter, cooled since it armed though it
        // never left the door, is the one that goes. A plain stop cuts its wait.
        run.autoscale.run_ok("bosse.0", Duration::ZERO);
        run.autoscale.tick();
        run.wait_for("paused:bosse.1:true");
        run.wait_member("`bosse.1` to drop", "bosse.0", 1, |m| m.is_none());
        let seen = run.events.snapshot();
        assert!(
            !seen
                .iter()
                .any(|e| e == "checking:bosse.1" || e.starts_with("run_started:bosse.1")),
            "the retired waiter never polled or ran: {seen:?}",
        );
        let log = run.daemon_log();
        assert!(
            log.contains("bosse.1: retiring (idle past the cool-down)"),
            "the retire is narrated: {log}",
        );
        // The status drop follows the table's, outside the pool lock.
        run.wait_until("`afkd status` to drop `bosse.1`", |run| {
            !run.status_names().contains(&"bosse.1".to_owned())
        });
        assert_eq!(
            run.autoscale.pools()["bosse.0"]
                .members
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![0],
            "the pool is back to its base",
        );

        run.inbox.raise(Interrupt::Signal);
        let _ = run.handle.join();
    }

    /// A reload of `POOLED`'s base onto an `n(copies)` pool of the `linear` plugin trigger,
    /// the plugin discovered after the harness booted on the builtin registry. Returns the
    /// registry that reload discovered, not yet handed to the controller.
    fn reload_onto_linear(
        h: &Harness,
        work: &std::path::Path,
        copies: usize,
    ) -> Arc<ProviderRegistry> {
        let providers = linear_registry(&work.join("plugins"));
        let new = crate::testconfig::load_tree_with(
            &[(
                "daemon.afk",
                format!(
                    r#"import "afkd"

                    import "@local/linear"

                    bosse :: service(linear) {{
                      board     "https://linear.example/acme/backlog"
                      every     1h
                      instances n({copies})
                      on_run proc(run: afkd.Run) {{
                        $ true
                      }}
                    }}
                    "#,
                ),
            )],
            &providers,
        );
        let running: HashSet<String> = ["bosse.0".to_owned()].into();
        let result = reconcile_of(&h.autoscale.config(), &new, &running);
        h.autoscale.on_reload(&new, &result, &running);
        Arc::new(providers)
    }

    #[test]
    fn a_pool_mints_a_copy_on_a_plugin_installed_after_boot() {
        // The daemon booted on the builtin registry; a reload then discovered `linear`.
        // Without the hand-off the mint builds with the boot registry and fails with
        // `unknown trigger kind`.
        let home = tempfile::TempDir::new().unwrap();
        let h = Harness::logging(POOLED, home.path());
        let providers = reload_onto_linear(&h, home.path(), 2);
        h.autoscale.adopt_providers(providers);

        h.autoscale.service_armed("bosse.0");
        h.autoscale.run_started("bosse.0");
        h.autoscale.tick();

        let log = daemon_log(home.path());
        assert_eq!(
            h.drain(),
            vec!["Insert:bosse.1".to_owned(), "Start:bosse.1".to_owned()],
            "{log}",
        );
        assert!(!log.contains("spawn failed"), "{log}");
    }

    #[test]
    fn every_mint_after_a_reload_builds_with_the_registry_it_handed_over() {
        // The registry is discovered once per reload: two mints see the same `Arc`, not a
        // fresh walk each.
        let home = tempfile::TempDir::new().unwrap();
        let h = Harness::logging(POOLED, home.path());
        let providers = reload_onto_linear(&h, home.path(), 3);
        h.autoscale.adopt_providers(Arc::clone(&providers));

        h.autoscale.service_armed("bosse.0");
        for copy in 0..2 {
            let name = format!("bosse.{copy}");
            h.autoscale.run_started(&name);
            h.autoscale.tick();
            let current = h.autoscale.current_providers().expect("handles attached");
            assert!(Arc::ptr_eq(&current, &providers), "mint {copy}");
            h.autoscale.service_armed(&format!("bosse.{}", copy + 1));
        }
        let log = daemon_log(home.path());
        assert_eq!(
            h.drain(),
            [
                "Insert:bosse.1",
                "Start:bosse.1",
                "Insert:bosse.2",
                "Start:bosse.2"
            ],
            "{log}",
        );
        assert!(!log.contains("spawn failed"), "{log}");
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
        with_status(&h, dir.path(), &["bosse.0".to_owned()]);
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
