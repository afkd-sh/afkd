//! The unit-drive spine: the poll, claim, attempt and terminal lifecycle loop a plugin
//! trigger runs, written once. The plugin's side, which units are eligible, how a claim
//! is won and released and what the brief says, is a [`UnitsHalf`] impl; the drive,
//! which names no upstream concept, is [`UnitTrigger`].

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use afkd_engine::action::ActionHandle;
use afkd_engine::claimjournal::ClaimTracker;
use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::log::{stdio_sink, JsonlTraceSink, LogSink, LogStream, RunFileLog, RunFileTee};
use afkd_engine::logclock::{EpochLogClock, LogClock};
use afkd_engine::payload::Payload;
use afkd_engine::queue::Lane;
use afkd_engine::recover::panic_message;
use afkd_engine::report::ReportHandle;
use afkd_engine::run::RunGate;
use afkd_engine::run_id::{run_id, RunKind};
use afkd_engine::signal::Signal;
use afkd_engine::step::{RunFacts, RunVerdict, StepsRunner};
use afkd_engine::sync::{lock, StopToken};
use afkd_engine::trigger::{drive_poll_loop, DriveOutcome, PollBeat, Trigger};
use afkd_lang::{DurationSpec, Secrets, Value};

use crate::brief;
use crate::claim::CLAIM_RENEW;
use crate::watch::{ClaimMemory, Unheard};
use crate::TASK_FILE;

/// How many follow-up rounds one run may run beyond its first. A round is earned only by
/// a new comment the run-end sweep found unheard, so the cap bites only on a unit being
/// actively chatted at, which is why it is a constant rather than a config key.
const FOLLOW_UP_ROUNDS: u32 = 3;

/// Where a trigger's own diagnostics go: the per-service sink plus a non-run
/// `service_error` signal, shared with the units half and the mid-run watch so all three
/// report alike. A clone shares the handles.
#[derive(Clone)]
pub struct Diagnostics {
    sink: Arc<dyn LogSink>,
    report: ReportHandle,
}

impl std::fmt::Debug for Diagnostics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diagnostics")
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}

impl Diagnostics {
    /// The status-signal handle, for the drive loop's own countdown reporting.
    #[must_use]
    pub fn report(&self) -> &ReportHandle {
        &self.report
    }

    /// Surfaces one diagnostic: a sink line plus a non-run `service_error` signal.
    pub fn diagnose(&self, msg: &str) {
        self.sink
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
        self.report.service_error(msg);
    }

    /// Surfaces an upstream error as `afkd: {err}`.
    pub fn err(&self, err: &dyn std::fmt::Display) {
        self.diagnose(&format!("afkd: {err}"));
    }

    /// Surfaces one of the units half's success lines, such as a claim won, on stdout and
    /// with no `service_error`, so it never marks the card non-idle.
    pub fn narrate(&self, line: &str) {
        self.sink
            .write_line(LogStream::Stdout, format!("{line}\n").as_bytes());
    }
}

impl Default for Diagnostics {
    /// The headless defaults: the console sink and the no-op report handle.
    fn default() -> Self {
        Self {
            sink: stdio_sink(),
            report: ReportHandle::noop(),
        }
    }
}

/// The terminal disposition of a unit's attempts: clean, failed, or parked because a run
/// asked for human input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitOutcome {
    /// An attempt completed cleanly (the plugin's `on_done` moment).
    Clean,
    /// An attempt asked for human input (park; the plugin's `on_park` moment).
    Park,
    /// Every attempt faulted (the plugin's `on_fail` moment).
    Failed,
}

impl UnitOutcome {
    /// The signal-only mapping: a proceeding or breaking run is clean, a fault a failure.
    #[must_use]
    pub fn from_facts(facts: &RunFacts) -> Self {
        match facts.outcome {
            Signal::Proceed | Signal::Break => Self::Clean,
            Signal::Fault(_) => Self::Failed,
        }
    }
}

/// What the spine reads off the units half's validated settings: the poll cadence, the
/// attempt bound and the credentials; everything else stays with the [`UnitsHalf`] impl.
pub struct SpineSettings {
    /// The (jittered) interval between polls.
    pub poll_interval: DurationSpec,
    /// How many attempts one unit gets before it is failed. The spine clamps to `1`.
    pub max_attempts: u32,
    /// Credentials merged into every run's environment, under the per-unit keys.
    pub creds_env: BTreeMap<String, String>,
    /// How often a claimed unit is re-read while its run is in flight, so a human who speaks
    /// after the brief is heard by the agent already working. `None` runs no watcher. A range
    /// de-correlates concurrent units' watches.
    pub watch_interval: Option<DurationSpec>,
}

// Leaves out the credentials, which are secret.
impl std::fmt::Debug for SpineSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpineSettings")
            .field("poll_interval", &self.poll_interval)
            .field("max_attempts", &self.max_attempts)
            .field("watch_interval", &self.watch_interval)
            .finish_non_exhaustive()
    }
}

/// Why a claim attempt produced no unit. Only the claim site knows whether an error is
/// [`Fatal`](Self::Fatal), a definite upstream answer that this trigger can never claim
/// anything, which takes the service down, or [`Transient`](Self::Transient), retried next
/// beat, since a flaky network must never take a service down. `?` gives `Transient`.
#[derive(Debug)]
pub enum ClaimFault<E> {
    /// A retryable failure: swallowed into the service's diagnostics, retried next beat.
    Transient(E),
    /// An unrecoverable condition, as the operator-facing sentence the `crashed` alarm shows.
    Fatal(String),
}

impl<E> From<E> for ClaimFault<E> {
    fn from(e: E) -> Self {
        Self::Transient(e)
    }
}

/// A transient fault reads as its error, a fatal one as its sentence.
impl<E: std::fmt::Display> std::fmt::Display for ClaimFault<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(e) => e.fmt(f),
            Self::Fatal(sentence) => f.write_str(sentence),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for ClaimFault<E> {}

/// Where one file of an attempt's scratch directory comes from. Either way the
/// [`TASK_FILE`] entry is written under [`brief::framed`]; every other file byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScratchFile {
    /// The file's text, handed over inline.
    Text(String),
    /// A file the units half can read, copied in afresh for each attempt; a [`TASK_FILE`]
    /// handed over this way is read as UTF-8 so it can be framed.
    Copy(PathBuf),
}

/// The units half of a plugin trigger: everything [`UnitTrigger`] cannot know. It names
/// its upstream only as data ([`VENDOR`](Self::VENDOR)); the spine never branches on it.
pub trait UnitsHalf: Send + Sync {
    /// The units half's client seam.
    type Client;
    /// The units half's validated settings block.
    type Config;
    /// The claim identity, resolved once per drive.
    type Identity: Clone;
    /// One unit of work taken on. `Send + Sync` because the claim-renewal thread borrows it
    /// beside the run.
    type Unit: Send + Sync;
    /// The units half's upstream error. Only its rendering reaches the spine.
    type Error: std::fmt::Display;

    /// The kind label this trigger stamps into a run id.
    const RUN_KIND: &'static str;
    /// The units half's own word for itself, for the one diagnostic that names it.
    const VENDOR: &'static str;

    /// Builds the units half for `cfg`, talking to its upstream through `client`.
    fn new(client: Self::Client, cfg: &Self::Config) -> Self;

    /// The slice of `cfg` the spine itself drives on.
    fn spine(cfg: &Self::Config) -> SpineSettings;

    /// Resolves the claim identity, lazily at drive start so the factory stays network-free.
    ///
    /// # Errors
    ///
    /// Returns the units half's own error when the identity cannot be read upstream.
    fn resolve_me(&self) -> Result<Self::Identity, Self::Error>;

    /// Finds the next eligible unit and claims it, or `None`: the units half's whole intake,
    /// including its own claim transition. `clock` and `stop` are the beat's, for a claim
    /// that must settle (post a marker, wait, re-read) and re-check `stop` before it commits.
    ///
    /// # Errors
    ///
    /// Returns [`ClaimFault::Transient`] for a failure the next beat retries, and
    /// [`ClaimFault::Fatal`] for a definite upstream answer that this trigger can never claim
    /// anything.
    fn try_claim_next(
        &self,
        me: &Self::Identity,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Self::Unit>, ClaimFault<Self::Error>>;

    /// Releases one stale claim named by its journal key. `None` drops the entry unreleased;
    /// `Some(false)` leaves it to retry on the next arm.
    fn release_stale(&self, key: &str, me: &Self::Identity, diag: &Diagnostics) -> Option<bool>;

    /// Refreshes this unit's claim so a rival reads it as still live, every `renew_interval`
    /// while the run holds it; best-effort. `renewal` counts from 1 across the whole run and
    /// rides into the marker's body, which must change or the upstream need not move its
    /// last-touched stamp. The default does nothing.
    fn renew_claim(&self, _unit: &Self::Unit, _renewal: u64, _diag: &Diagnostics) {}

    /// The unit's in-flight journal key, `<location>#<number>`.
    fn unit_key(&self, unit: &Self::Unit) -> String;

    /// The unit's stable claim; defaults to [`unit_key`](Self::unit_key), which a half whose
    /// key changes per claim overrides.
    fn unit_claim(&self, unit: &Self::Unit) -> String {
        self.unit_key(unit)
    }

    /// The id half of the unit's run id.
    fn unit_id(&self, unit: &Self::Unit) -> String;

    /// The per-unit environment each run carries, merged over
    /// [`SpineSettings::creds_env`].
    fn unit_env(&self, unit: &Self::Unit) -> BTreeMap<String, String>;

    /// What the unit's run slots and hooks are passed after `run`: the claimed item's
    /// handle, for a kind whose slots name one.
    fn unit_payload(&self, _unit: &Self::Unit) -> Option<Payload> {
        None
    }

    /// The values the unit hands every slot of its kind between the run and the item, in
    /// the order the slots name them, with each secret they hold, which the unit's runs and
    /// hooks mask (reference §11.9). None by default.
    fn unit_values(&self, _unit: &Self::Unit) -> (Vec<Value>, Secrets) {
        (Vec::new(), Secrets::default())
    }

    /// The running trigger child its own plugin's actions go to, stamped on every attempt's
    /// and hook's context.
    fn unit_actions(&self) -> ActionHandle {
        ActionHandle::noop()
    }

    /// The files an attempt's scratch directory is minted with, as `(path, source)`, each
    /// parent created first. The [`TASK_FILE`] entry is written under [`brief::framed`],
    /// which names the item's source and marks its text as data; the rest verbatim, so the
    /// files the brief links sit beside it in [`TASK_DIR`](crate::TASK_DIR).
    fn scratch_layout(&self, unit: &Self::Unit) -> Vec<(PathBuf, ScratchFile)>;

    /// Opens a watch on one claimed unit for an attempt's run: a live view reporting what has
    /// been said on the unit since the last look, for the agent to read. The default yields
    /// none. Called after the attempt's scratch is written, so it never re-delivers the
    /// brief.
    ///
    /// `scratch` lets the watcher also record what it delivers into the brief: one run is
    /// often several agents, and the inbox hands each message to only one, so without the
    /// record a message the reviewer consumed would be invisible to the agent after it.
    /// `memory` is the claim's, not the attempt's, so a comment one attempt accounted for
    /// never earns the next a follow-up round.
    fn watch_unit(
        &self,
        _unit: &Self::Unit,
        _scratch: &Path,
        _memory: ClaimMemory,
    ) -> Option<Box<dyn crate::watch::UnitWatcher>> {
        None
    }

    /// Reclassifies one finished attempt, given its scratch dir; a half with a clarification
    /// gate reads its own marker there. Called inside the run's bracket, before the run's end
    /// is reported and recorded, so a run this parks is reported and recorded as parked, not
    /// failed; the run's duration and run id are not yet stamped on the `facts` it gets.
    fn classify(&self, _unit: &Self::Unit, _scratch: &Path, facts: &RunFacts) -> UnitOutcome {
        UnitOutcome::from_facts(facts)
    }

    /// One attempt out of `max` faulted, the last one included: the hook for a per-attempt
    /// mark on the unit. Failures are logged, never propagated.
    fn attempt_failed(
        &self,
        _unit: &Self::Unit,
        _n: u32,
        _max: u32,
        _facts: &RunFacts,
        _diag: &Diagnostics,
    ) {
    }

    /// One attempt faulted and was not parked, run after it, in its kept dir and once its
    /// transcripts are closed, so nothing the hook does is recorded in the attempt's own
    /// `run.log` or `trace.jsonl`. `ctx` is that attempt's own scratch dir and carries its
    /// fault, its duration and no payload; it runs under a live stop. The hook of a service's
    /// own `on_fail`; failures are logged, never propagated, and change nothing.
    fn after_fault(
        &self,
        _unit: &Self::Unit,
        _runner: &(dyn StepsRunner + Sync),
        _ctx: &RunContext,
        _diag: &Diagnostics,
    ) {
    }

    /// The unit's terminal lifecycle for `outcome`, run once after the attempts; failures are
    /// logged, never propagated. Returns whether the terminal state reached the remote:
    /// `false` holds the journal entry so this process's reaper retries rather than leave a
    /// live claim nobody will finish. Best-effort wind-down steps do not count.
    fn finish(
        &self,
        unit: &Self::Unit,
        me: &Self::Identity,
        outcome: UnitOutcome,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> bool;

    /// The unit's pre-run hook (`on_claim`), run once after the claim and before the first
    /// attempt, under a live stop that only a force quit cuts short.
    ///
    /// # Errors
    ///
    /// `Err` fails the run: no attempt, no [`finish`](Self::finish), and the claim given back
    /// through [`release_unrun`](Self::release_unrun).
    fn before_run(
        &self,
        _unit: &Self::Unit,
        _runner: &(dyn StepsRunner + Sync),
        _ctx: &RunContext,
        _diag: &Diagnostics,
    ) -> Result<(), String> {
        Ok(())
    }

    /// The unit's post-run hook for `outcome`, run once after [`finish`](Self::finish) under
    /// a live stop, with the deciding attempt's facts. Failures are logged and change neither
    /// the outcome nor the claim.
    fn after_finish(
        &self,
        _unit: &Self::Unit,
        _outcome: UnitOutcome,
        _runner: &(dyn StepsRunner + Sync),
        _ctx: &RunContext,
        _diag: &Diagnostics,
    ) {
    }

    /// Gives back a claim no attempt ran under, or one a stop cut while its run waited for a
    /// lane or a lock, which leaves the item as the run left it. `true` clears the journal
    /// entry; `false` holds it abandoned so the reaper retries. The default releases it as the
    /// reaper would.
    fn release_unrun(&self, unit: &Self::Unit, me: &Self::Identity, diag: &Diagnostics) -> bool {
        self.release_stale(&self.unit_key(unit), me, diag) != Some(false)
    }
}

/// How a `persist_runs false` trigger disposes of an attempt's run dir, injected because
/// this crate cannot name `afkd-system`'s `dispose_run_dir`.
pub type DisposeRunDir = Arc<dyn Fn(&Path, Option<&Path>, bool) + Send + Sync>;

/// Measures the bytes free on the filesystem holding a path, injected likewise.
pub type SpaceProbe = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>;

/// The free-space floor, in GiB, under which a trigger claims nothing. A full disk is a
/// host fault, not a unit's: claiming anyway burns every attempt in seconds on a disk
/// that cannot hold a brief.
const MIN_FREE_GIB: u64 = 2;

/// [`MIN_FREE_GIB`] in bytes.
pub const MIN_FREE_BYTES: u64 = MIN_FREE_GIB << 30;

/// `bytes` as GiB to one decimal, for the floor's log lines.
fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// What a unit's run still owes the remote when its claim settles undelivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owed {
    /// The terminal lifecycle, or an unknown remainder after a caught panic.
    Lifecycle,
    /// The give-back of a claim no attempt ran under, after a failing pre-run hook, or of one a
    /// stop cut while its run waited for a lane or a lock.
    Release,
}

/// A unit-driven trigger: the spine's drive over a [`UnitsHalf`] impl. Strictly serial,
/// one unit per poll run inline; a beat that finished a unit re-polls at once.
pub struct UnitTrigger<U: UnitsHalf> {
    units: U,
    poll_interval: DurationSpec,
    max_attempts: u32,
    /// How often a claimed unit is re-read while its run is in flight; `None` runs no watch.
    watch_interval: Option<DurationSpec>,
    /// How often the run re-asserts its claim; a test shortens it, since no fake clock can,
    /// the wait being the stop token's own.
    renew_interval: Duration,
    /// Root the per-unit-attempt scratch directories are created under.
    scratch_root: PathBuf,
    /// Working directory each run uses.
    working_dir: PathBuf,
    /// Credentials merged into every run's environment.
    creds_env: BTreeMap<String, String>,
    /// Where this trigger's own diagnostics go.
    diag: Diagnostics,
    /// The civil-time clock per-attempt run ids are minted against.
    naming_clock: Arc<dyn LogClock>,
    /// The per-service file-log tee each attempt's `run.log` is installed into.
    run_log: Option<Arc<RunFileTee>>,
    /// The per-service trace sink each attempt's `trace.jsonl` is armed on.
    trace_sink: Option<Arc<JsonlTraceSink>>,
    /// The operator run-now gate (`[t]`): a forced poll.
    gate: RunGate,
    /// The poke handle of the watch in flight, for one attempt's run, so a doorbell that
    /// arrives while the trigger is busy also re-reads the unit the agent is working on.
    live_watch: Mutex<Option<Arc<RunGate>>>,
    /// The claim journal binding, so a crash mid-run is recoverable; `None` off the headless
    /// run path.
    claim_journal: Option<ClaimTracker>,
    /// Units whose claim this process failed to settle once since it last delivered for them,
    /// by stable claim. A delivered verdict clears the strike; a second undelivered one in a
    /// row releases the entry and tells the operator, rather than re-running the agent every
    /// poll.
    undelivered: Mutex<HashSet<String>>,
    /// The `queue NAME` lane this service joined. A beat does irreversible remote work before
    /// it reaches the runner, so the lane covers the whole beat: a waiter must not have
    /// claimed anything. This acquire, at the service's level, decides its place in line.
    queue: Option<Lane>,
    /// Under `persist_runs false`: the temp base each attempt is minted under, and the
    /// disposal that deletes a clean dir and moves a kept one onto `scratch_root`.
    ephemeral: Option<(PathBuf, DisposeRunDir)>,
    /// Measures free space under `scratch_root` before each claim; `None` sets no floor.
    space_probe: Option<SpaceProbe>,
    /// Whether the last measured free space was under the floor, so each transition logs
    /// once rather than every beat.
    disk_low: AtomicBool,
}

// Leaves out the units, which need not be `Debug`, and the credentials, which are secret.
impl<U: UnitsHalf> std::fmt::Debug for UnitTrigger<U> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnitTrigger")
            .field("poll_interval", &self.poll_interval)
            .field("max_attempts", &self.max_attempts)
            .field("watch_interval", &self.watch_interval)
            .field("renew_interval", &self.renew_interval)
            .field("scratch_root", &self.scratch_root)
            .field("working_dir", &self.working_dir)
            .field("queue", &self.queue)
            .field("disk_low", &self.disk_low)
            .finish_non_exhaustive()
    }
}

impl<U: UnitsHalf> UnitTrigger<U> {
    /// Builds a trigger for `cfg`, talking to the upstream through `client`; `working_dir` is
    /// the service root and `scratch_root` where attempt scratch directories are created.
    pub fn new(
        client: U::Client,
        cfg: &U::Config,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> Self {
        let settings = U::spine(cfg);
        Self {
            units: U::new(client, cfg),
            poll_interval: settings.poll_interval,
            max_attempts: settings.max_attempts.max(1),
            watch_interval: settings.watch_interval,
            renew_interval: CLAIM_RENEW,
            scratch_root: scratch_root.into(),
            working_dir: working_dir.into(),
            creds_env: settings.creds_env,
            diag: Diagnostics::default(),
            naming_clock: Arc::new(EpochLogClock),
            run_log: None,
            trace_sink: None,
            gate: RunGate::new(),
            live_watch: Mutex::new(None),
            claim_journal: None,
            undelivered: Mutex::new(HashSet::new()),
            queue: None,
            ephemeral: None,
            space_probe: None,
            disk_low: AtomicBool::new(false),
        }
    }

    /// Routes this trigger's own diagnostics into `sink`.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.diag.sink = sink;
        self
    }

    /// Raises this trigger's own diagnostics as `service_error` signals on `report`.
    #[must_use]
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.diag.report = report;
        self
    }

    /// Sets the civil-time clock per-attempt run ids are minted against, shared with the log
    /// stamps so a dir name and its stamps read one instant.
    #[must_use]
    pub fn with_naming_clock(mut self, clock: Arc<dyn LogClock>) -> Self {
        self.naming_clock = clock;
        self
    }

    /// Sets how often the run re-asserts its claim; a test injects milliseconds, since the
    /// wait is the stop token's own and no fake clock can shorten it.
    #[must_use]
    pub fn with_renew_interval(mut self, interval: Duration) -> Self {
        self.renew_interval = interval;
        self
    }

    /// Sets the per-service file-log tee each attempt's `run.log` is installed into.
    #[must_use]
    pub fn with_run_log(mut self, run_log: Option<Arc<RunFileTee>>) -> Self {
        self.run_log = run_log;
        self
    }

    /// Sets the per-service trace sink each attempt's `trace.jsonl` is armed on.
    #[must_use]
    pub fn with_trace_sink(mut self, trace_sink: Option<Arc<JsonlTraceSink>>) -> Self {
        self.trace_sink = trace_sink;
        self
    }

    /// Opts the attempts out of the persistent runs tree (`persist_runs false`): each is
    /// minted under the temp base, then deleted when clean or moved onto `scratch_root`.
    #[must_use]
    pub fn with_ephemeral_scratch(mut self, ephemeral: Option<(PathBuf, DisposeRunDir)>) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    /// Holds every claim while the filesystem under `scratch_root` has less than
    /// [`MIN_FREE_BYTES`] free. Keyless triggers are not gated, since a pruning service is
    /// exactly what must keep running on a full disk.
    #[must_use]
    pub fn with_space_probe(mut self, probe: Option<SpaceProbe>) -> Self {
        self.space_probe = probe;
        self
    }

    /// Binds the claim journal, so the trigger records its claims and releases a crashed
    /// previous run's leftovers.
    #[must_use]
    pub fn with_claim_journal(mut self, tracker: Option<ClaimTracker>) -> Self {
        self.claim_journal = tracker;
        self
    }

    /// Joins the `queue NAME` lane, held for the whole beat: poll, claim, attempts and the
    /// terminal lifecycle.
    #[must_use]
    pub fn with_queue(mut self, lane: Option<Lane>) -> Self {
        self.queue = lane;
        self
    }

    /// The units half, for the plugin trigger's shutdown and its own tests.
    pub fn units(&self) -> &U {
        &self.units
    }

    /// One beat under the lane: opens the check window, resolves the identity, reaps, polls
    /// and runs the unit it claimed. Returns the beat and whether its poll claimed a unit,
    /// started or not.
    fn beat(
        &self,
        me: &mut Option<U::Identity>,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> (PollBeat, bool) {
        // Everything from here is remote, so the beat is checking; opening the window also
        // closes the lane wait, so the row reads `Queued → Checking → Busy`. It drops as this
        // returns, inside the drive's lane guard, so the lane frees last.
        let _check = CheckWindow::open(self.diag.report());
        if me.is_none() {
            *me = match self.units.resolve_me() {
                Ok(identity) => Some(identity),
                Err(e) => {
                    self.diag.err(&e);
                    None
                }
            };
        }
        // Identity not resolved yet: take the interval and retry next beat.
        let Some(me) = me.clone() else {
            return (PollBeat::Idle, false);
        };
        // Release claims nobody is finishing before the poll, every beat rather than once
        // per drive, so an entry abandoned mid-drive does not wait for the next arm. An
        // empty victim set is one journal read, and the frozen snapshot never touches a
        // live claim.
        self.reap_stale_claims(&me);
        match self.poll(&me, clock, stop) {
            Ok(Some(unit)) => {
                let beat = if self.run_unit(runner, stop, &unit, &me) {
                    PollBeat::Worked
                } else {
                    PollBeat::Idle
                };
                (beat, true)
            }
            Ok(None) => (PollBeat::Idle, false),
            // A definite verdict: fail the service rather than poll forever against an
            // upstream that has already answered.
            Err(reason) => (PollBeat::Faulted(reason), false),
        }
    }

    /// One poll's bookkeeping: claim the next eligible unit and record it in-flight.
    /// Transient failures are logged and swallowed. Under the free-space floor nothing is
    /// claimed, so a host fault spends no unit's attempts. `pub` as a test seam.
    ///
    /// # Errors
    ///
    /// `Err` is the units half's fatal sentence, passed out untouched for the supervisor's single
    /// announcement rather than a second, softer `service_error`.
    pub fn poll(
        &self,
        me: &U::Identity,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<U::Unit>, String> {
        if !self.has_room() {
            return Ok(None);
        }
        let unit = match self.units.try_claim_next(me, &self.diag, clock, stop) {
            Ok(None) => return Ok(None),
            Ok(Some(unit)) => unit,
            Err(ClaimFault::Transient(e)) => {
                self.diag.err(&e);
                return Ok(None);
            }
            Err(ClaimFault::Fatal(reason)) => return Err(reason),
        };
        // Recorded before running, so a crash mid-run leaves an entry the next start
        // releases and retries.
        if let Some(tracker) = &self.claim_journal {
            tracker.claim(&self.units.unit_key(&unit));
        }
        Ok(Some(unit))
    }

    /// Whether the runs tree has room for another claim. No probe, or a failing one, counts
    /// as room: only a measured shortfall holds claims, and only a measurement can say the
    /// disk recovered. Each crossing of the floor is logged once.
    fn has_room(&self) -> bool {
        let Some(probe) = &self.space_probe else {
            return true;
        };
        let Ok(free) = probe(&self.scratch_root) else {
            return true;
        };
        if free < MIN_FREE_BYTES {
            if !self.disk_low.swap(true, Ordering::SeqCst) {
                self.diag.err(&format!(
                    "{} free under {}, below the {MIN_FREE_GIB} GiB floor; claiming nothing \
                     until there is room",
                    gib(free),
                    self.scratch_root.display()
                ));
            }
            return false;
        }
        if self.disk_low.swap(false, Ordering::SeqCst) {
            self.diag.narrate(&format!(
                "afkd: {} free under {}, back over the {MIN_FREE_GIB} GiB floor; claiming again",
                gib(free),
                self.scratch_root.display()
            ));
        }
        true
    }

    /// Releases a crashed previous run's leftover claims on the remote so each unit is retried
    /// from the top, then clears the entries. Runs at the top of every beat, so a lifecycle
    /// this process still owes lands before it claims anything new. `pub` as a test seam.
    pub fn reap_stale_claims(&self, me: &U::Identity) {
        let Some(tracker) = &self.claim_journal else {
            return;
        };
        for key in tracker.in_flight() {
            let Some(released) = self.units.release_stale(&key, me, &self.diag) else {
                // A key naming nothing releasable is dropped so it is not retried.
                tracker.release(&key);
                continue;
            };
            if released {
                // The key may equally be one this process abandoned a moment ago.
                self.diag
                    .diagnose(&format!("afkd: released a stale claim on {key}"));
                tracker.release(&key);
            }
        }
    }

    /// Runs one unit, keeping its claim alive for the run, and returns whether the beat did
    /// work. A caught panic becomes a diagnostic so the poll loop keeps going; it is caught
    /// inside a [`RecoveryScope`](afkd_engine::recover::RecoveryScope) so a front-end's panic
    /// hook stands down.
    ///
    /// The renewal thread is stopped only after `finish`, which is itself a slow round-trip
    /// during which a rival must still lose. Accepted race: a renewal may land on a marker
    /// `finish` just deleted, costing one diagnostic on a claim that is over. `pub` as a
    /// test seam.
    pub fn run_unit(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &U::Unit,
        me: &U::Identity,
    ) -> bool {
        // Owing the lifecycle until delivered, so a caught panic that skipped `finish` holds
        // the claim. Outside the `catch_unwind` so the verdict survives the unwind.
        let owed = Mutex::new(Some(Owed::Lifecycle));
        // Not a child of the run's stop: a drain lets the run and its hooks finish, so the
        // claim must keep renewing through it rather than age out to a rival.
        let renew_stop = StopToken::new();
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| self.renew_while(unit, &renew_stop));
            // Nothing panicky outside this `catch_unwind`: a scoped thread's panic resumes at
            // scope exit and would fly past the recovery.
            let outcome = {
                let _recover = afkd_engine::recover::RecoveryScope::enter();
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.run_unit_inner(runner, stop, unit, me, &owed)
                }))
            };
            // Before the scope's join, so the thread is stopped on the panic path too.
            renew_stop.stop();
            outcome
        });
        let did_work = match outcome {
            Ok(did_work) => did_work,
            Err(payload) => {
                self.diag.diagnose(&format!(
                    "afkd: unit panicked during run/wind-down: {}",
                    panic_message(payload.as_ref())
                ));
                // A caught panic is not work: take the interval.
                false
            }
        };
        let owed = *lock(&owed);
        self.settle_claim(unit, owed);
        did_work
    }

    /// Re-asserts the unit's claim every `renew_interval` until `stop` flips, starting after
    /// the first interval since the marker is fresh. The wait is the stop token's, since a
    /// `dyn Clock` is not `Sync`. A panicking units-half hook is caught here: a scoped
    /// thread's panic would otherwise resume past `run_unit`'s recovery and down the service.
    fn renew_while(&self, unit: &U::Unit, stop: &StopToken) {
        let mut renewal = 0;
        while stop.wait_timeout(self.renew_interval) == WaitOutcome::Elapsed {
            renewal += 1;
            let renewed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.units.renew_claim(unit, renewal, &self.diag);
            }));
            if let Err(payload) = renewed {
                // The `VENDOR` word, not the unit key: calling `unit_key` here would be outside any
                // `catch_unwind`, on the one path where the units half just proved it can panic.
                self.diag.diagnose(&format!(
                    "afkd: {} panicked renewing a claim; it will age out: {}",
                    U::VENDOR,
                    panic_message(payload.as_ref())
                ));
                return;
            }
        }
    }

    /// Clears or holds the unit's journal entry now the run is over: delivered releases it
    /// and clears the unit's strike; undelivered holds it abandoned so this process's reaper
    /// retries what the run still `owed`. A second undelivered verdict since the last
    /// delivered one releases it and tells the operator what failed, since retrying would
    /// re-run the whole agent every poll.
    fn settle_claim(&self, unit: &U::Unit, owed: Option<Owed>) {
        let Some(tracker) = &self.claim_journal else {
            return;
        };
        let key = self.units.unit_key(unit);
        let claim = self.units.unit_claim(unit);
        let Some(owed) = owed else {
            tracker.release(&key);
            lock(&self.undelivered).remove(&claim);
            return;
        };
        let first_strike = lock(&self.undelivered).insert(claim.clone());
        if first_strike {
            tracker.abandon(&key);
        } else {
            tracker.release(&key);
        }
        self.diag.diagnose(&match (owed, first_strike) {
            (Owed::Lifecycle, true) => format!(
                "afkd: could not deliver the terminal lifecycle for {key}; \
                 holding the claim for the next poll"
            ),
            (Owed::Lifecycle, false) => format!(
                "afkd: the terminal lifecycle for {claim} failed twice; \
                 leaving the claim in place for a human"
            ),
            (Owed::Release, true) => format!(
                "afkd: could not give back the unrun claim on {key}; \
                 holding the claim for the next poll"
            ),
            (Owed::Release, false) => format!(
                "afkd: could not give back the unrun claim on {claim}, its second undelivered \
                 verdict; leaving the claim in place for a human"
            ),
        });
    }

    /// The unit body: pre-run hook, attempts, terminal lifecycle, post-run hook. Did work on
    /// a clean run or a park, which is not immediately re-claimable, so a re-poll cannot
    /// hot-loop on it. A failing pre-run hook gives the claim back and takes the interval, and
    /// so does a run a stop cut while it waited for a lane or a lock.
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &U::Unit,
        me: &U::Identity,
        owed: &Mutex<Option<Owed>>,
    ) -> bool {
        let started = Instant::now();
        // No attempt dir exists yet, so the hook's scratch is the runs root; the claim is
        // work in hand, so the hook runs to its end.
        let ctx = self
            .unit_context(
                unit,
                self.scratch_root.clone(),
                self.hook_token(unit, "claim"),
            )
            .with_live_stop();
        if let Err(reason) = self.units.before_run(unit, runner, &ctx, &self.diag) {
            let report = self.diag.report();
            report.run_started();
            report.run_failed(&reason, started.elapsed());
            self.diag.err(&reason);
            let released = self.units.release_unrun(unit, me, &self.diag);
            *lock(owed) = (!released).then_some(Owed::Release);
            return false;
        }
        let (outcome, facts) = self.run_attempts(runner, stop, unit);
        // A stop cut the run while it waited for a lane or a lock: no fault of the unit and no
        // attempt spent, so no terminal lifecycle and no hook. The claim goes back as it was.
        if facts.verdict() == RunVerdict::Stopped {
            self.diag.narrate(&format!(
                "afkd: a stop cut the run of {} while it waited; giving the claim back",
                self.units.unit_key(unit)
            ));
            let released = self.units.release_unrun(unit, me, &self.diag);
            *lock(owed) = (!released).then_some(Owed::Release);
            return false;
        }
        // Store the verdict for `run_unit`; nothing after this touches it, so a panicking
        // post-run hook costs the beat its `did_work`, never the claim its verdict.
        let delivered = self.units.finish(unit, me, outcome, &facts, &self.diag);
        *lock(owed) = (!delivered).then_some(Owed::Lifecycle);
        // The deciding attempt's dir, whatever `keep_runs` left of it.
        let scratch = facts.run_id.as_ref().map_or_else(
            || self.scratch_root.clone(),
            |id| self.scratch_root.join(id),
        );
        // The hook always runs to completion: an item a stop cut short still lands where
        // `on_fail` puts it.
        let ctx = self
            .unit_context(unit, scratch, self.hook_token(unit, "finish"))
            .with_live_stop()
            .with_post_run(facts.post_run(outcome != UnitOutcome::Failed));
        self.units
            .after_finish(unit, outcome, runner, &ctx, &self.diag);
        matches!(outcome, UnitOutcome::Clean | UnitOutcome::Park)
    }

    /// The context anything run for `unit` runs in, an attempt or a hook, with a fresh stop
    /// that each caller stamps: the run's for an attempt, a live one for a hook.
    fn unit_context(&self, unit: &U::Unit, scratch: PathBuf, token: RunToken) -> RunContext {
        let mut ctx = RunContext::new(self.working_dir.clone(), scratch, token);
        ctx.extra_env = self.creds_env.clone();
        ctx.extra_env.extend(self.units.unit_env(unit));
        // Stable across every run of this unit and distinct across units.
        ctx.claim = Some(self.units.unit_claim(unit));
        ctx.payload = self.units.unit_payload(unit);
        let (values, secrets) = self.units.unit_values(unit);
        ctx.slot_values = values;
        ctx.mask.extend(&secrets);
        ctx.actions = self.units.unit_actions();
        // `AFKD_SCRATCH_DIR` is exported centrally by the service runner.
        ctx
    }

    /// The run token of `unit`'s hook at `moment`, `<kind>-<id>-<moment>`.
    fn hook_token(&self, unit: &U::Unit, moment: &str) -> RunToken {
        RunToken::new(format!(
            "{}-{}-{moment}",
            U::RUN_KIND,
            self.units.unit_id(unit)
        ))
    }

    /// Runs the unit's rounds, up to `max_attempts` attempts each, stopping at the first
    /// terminal outcome that is not a retryable fault; a park never burns the remaining
    /// attempts. Returns the deciding attempt's outcome and facts.
    ///
    /// Text the run-end sweep or the undrained inbox found was heard by nobody, so the unit
    /// earns another round against the same claim before its terminal lifecycle: on a unit
    /// the lifecycle closes there is no later run to answer in. No round for a failed unit, a
    /// wound-down service, or past [`FOLLOW_UP_ROUNDS`], which is diagnosed. A wound-down
    /// service starts no further attempt either. An attempt a stop cut while it waited for a
    /// lane or a lock ends the attempts at once, whatever it was classified as.
    pub fn run_attempts(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &U::Unit,
    ) -> (UnitOutcome, RunFacts) {
        // One claim, one memory: each attempt rewrites its brief from claim-time data, so
        // without it attempt 2 would forget, and be told again, every correction attempt 1
        // was given.
        let memory = ClaimMemory::default();
        // Monotonic across the run, so every attempt has its own run id; the within-round
        // index is what "attempt n of max" renders.
        let mut n = 0;
        let mut rounds = 0;
        loop {
            let mut outcome = UnitOutcome::Failed;
            let mut facts = RunFacts::none();
            let mut unheard = Unheard::default();
            for attempt in 1..=self.max_attempts {
                n += 1;
                (outcome, facts, unheard) = self.run_one_attempt(runner, stop, unit, n, &memory);
                // A stop that cut the run's wait is no attempt that failed: it counts no
                // attempt, starts no other and no follow-up round, and `run_unit_inner` gives
                // the claim back.
                if facts.verdict() == RunVerdict::Stopped {
                    return (outcome, facts);
                }
                if outcome != UnitOutcome::Failed {
                    break;
                }
                self.units
                    .attempt_failed(unit, attempt, self.max_attempts, &facts, &self.diag);
                if stop.is_stopped() {
                    break;
                }
            }
            if outcome == UnitOutcome::Failed || !unheard.any() || stop.is_stopped() {
                return (outcome, facts);
            }
            let key = self.units.unit_key(unit);
            if rounds == FOLLOW_UP_ROUNDS {
                self.diag.diagnose(&format!(
                    "afkd: {key} was spoken to after the last agent stopped and the \
                     follow-up round cap was reached; the last message went unanswered \
                     in this run"
                ));
                return (outcome, facts);
            }
            rounds += 1;
            self.diag.narrate(&format!(
                "afkd: {key} was spoken to after the last agent stopped; running another round"
            ));
        }
    }

    /// Mints a fresh attempt scratch from the units half's layout, runs the service once
    /// against it, sweeps the watch one last time, and classifies. The third value is what the
    /// sweep found unheard. Under `persist_runs false` the dir lives in temp and is disposed
    /// right after `classify`, its last reader; a panicking attempt stays in temp. `pub` as a
    /// test seam.
    pub fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &U::Unit,
        n: u32,
        memory: &ClaimMemory,
    ) -> (UnitOutcome, RunFacts, Unheard) {
        let live_root: &Path = self
            .ephemeral
            .as_ref()
            .map_or(&self.scratch_root, |(temp, _)| temp);
        // One run id for the dir and the token; `unit_key` stays the claim identity.
        let name = run_id(
            self.naming_clock.now_local(),
            &RunKind::Unit {
                kind: U::RUN_KIND,
                id: self.units.unit_id(unit),
                attempt: n,
            },
            |candidate| live_root.join(candidate).exists(),
        );
        let scratch = self.prepare_scratch(live_root, unit, &name);
        // The guard clears `run.log` and `trace.jsonl` on the way out.
        let dir = live_root.join(&name);
        let run_log = RunFileLog::open(
            self.run_log.as_ref(),
            self.trace_sink.as_ref(),
            move |file| {
                std::fs::File::create(dir.join(file))
                    .ok()
                    .map(|f| Box::new(f) as Box<dyn Write + Send>)
            },
        );
        let mut ctx = self
            .unit_context(unit, scratch.clone(), RunToken::new(name.clone()))
            .with_stop(stop.clone());
        // The watch's inbox rides the context to the worker, which delivers what arrives
        // into the live conversation.
        let watch = self.watch_interval.as_ref().and_then(|interval| {
            self.units
                .watch_unit(unit, &scratch, memory.clone())
                .map(|watcher| crate::watch::run_watch(watcher, *interval, stop, &self.diag))
        });
        // A guard, since `run_unit` catches an unwind above this frame: a missed teardown
        // would leave the poller talking to the upstream for the life of the daemon.
        let mut watch_guard = match watch {
            Some(watch) => {
                ctx = ctx.with_inbox(watch.inbox());
                // Published for the run, so a doorbell arriving now reaches this watch.
                *lock(&self.live_watch) = Some(watch.poke_handle());
                Some(LiveWatch {
                    watch: Some(watch),
                    published: &self.live_watch,
                })
            }
            None => None,
        };
        // The plugin's verdict is taken inside the run's bracket, before the run's end is
        // reported and recorded, so a run it parks ends as parked and never as failed. The
        // same `scratch` the agent got, which survives a worktree teardown and belongs to
        // this attempt alone.
        let classified = Cell::new(None);
        let parks = |facts: &RunFacts| {
            let outcome = self.units.classify(unit, &scratch, facts);
            classified.set(Some(outcome));
            outcome == UnitOutcome::Park
        };
        let facts = runner.run_once_settled(&ctx, &parks);
        // The last moment anything said can be answered in this run: unpublish the poke
        // handle and read the unit once more. Nothing this finds was heard.
        let unheard = watch_guard
            .as_mut()
            .and_then(LiveWatch::take)
            .map_or_default(|watch| watch.end_with_sweep(stop));
        // A bracket that refused the run (the in-flight latch, the lane) never called
        // `parks`, so the verdict is taken here: exactly once either way.
        let outcome = classified
            .take()
            .unwrap_or_else(|| self.units.classify(unit, &scratch, &facts));
        // Close the watch and the transcripts first, on every path, so they are complete
        // before they move and before a hook runs beside them.
        drop(watch_guard);
        drop(run_log);
        if let Some((_, dispose)) = &self.ephemeral {
            dispose(
                &scratch,
                Some(&self.scratch_root),
                outcome == UnitOutcome::Clean,
            );
        }
        // A fault the trigger did not park is a failed run: its `on_fail`, in the dir it is
        // kept in. A parked run and a stopped one, whose fault is a stop's, are none. Its
        // transcripts are closed, so the hook is recorded in neither.
        if facts.verdict() == RunVerdict::Failed {
            let ctx = self
                .unit_context(
                    unit,
                    self.scratch_root.join(&name),
                    self.hook_token(unit, &format!("fail-{n}")),
                )
                .after_fault(&facts);
            self.units.after_fault(unit, runner, &ctx, &self.diag);
        }
        (outcome, facts, unheard)
    }

    /// Creates the attempt's run directory `<root>/<name>` and writes the units half's layout
    /// into it, stopping at the first error, which is diagnosed and surfaces later as a
    /// fault. The one chokepoint every units half crosses, so the [`TASK_FILE`] frame is
    /// applied here and no plugin can route around it.
    fn prepare_scratch(&self, root: &Path, unit: &U::Unit, name: &str) -> PathBuf {
        let dir = root.join(name);
        let write_layout = || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            let claim = self.units.unit_claim(unit);
            for (rel, file) in self.units.scratch_layout(unit) {
                let path = dir.join(&rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let is_brief = rel == Path::new(TASK_FILE);
                match file {
                    ScratchFile::Copy(from) if !is_brief => {
                        std::fs::copy(from, path)?;
                    }
                    ScratchFile::Copy(from) => {
                        let text = std::fs::read_to_string(from)?;
                        let framed = brief::framed(U::VENDOR, U::RUN_KIND, &claim, &text);
                        std::fs::write(path, framed)?;
                    }
                    ScratchFile::Text(text) if is_brief => {
                        let framed = brief::framed(U::VENDOR, U::RUN_KIND, &claim, &text);
                        std::fs::write(path, framed)?;
                    }
                    ScratchFile::Text(text) => std::fs::write(path, text)?,
                }
            }
            Ok(())
        };
        if let Err(e) = write_layout() {
            let key = self.units.unit_key(unit);
            self.diag.diagnose(&format!(
                "afkd: {} could not prepare scratch for {key}: {e}",
                U::VENDOR
            ));
        }
        dir
    }
}

/// Holds one attempt's mid-run watch for its run, and on `Drop` clears the published poke
/// handle and stops and joins the polling thread. A guard because the run can panic, and
/// a missed teardown would keep polling the upstream with a stale handle.
struct LiveWatch<'a> {
    /// `Option` so `Drop` or the run-end sweep can take it by value.
    watch: Option<crate::watch::Watch>,
    published: &'a Mutex<Option<Arc<RunGate>>>,
}

impl LiveWatch<'_> {
    /// Takes the watch for the run-end sweep, unpublishing the poke handle first; `Drop` is
    /// idempotent over this.
    fn take(&mut self) -> Option<crate::watch::Watch> {
        *lock(self.published) = None;
        self.watch.take()
    }
}

impl Drop for LiveWatch<'_> {
    fn drop(&mut self) {
        *lock(self.published) = None;
        if let Some(watch) = self.watch.take() {
            watch.end();
        }
    }
}

/// Brackets one beat's upstream window, the identity resolve, reap, poll, claim and any
/// run: `check_started` on open, `check_finished` on drop. A guard, because the beat has
/// several exits and a panic path. The close lands after the run by construction, which
/// is why its consumer folds it as a compare-and-set.
///
/// [`Reporter::check_finished`]: afkd_engine::report::Reporter::check_finished
struct CheckWindow<'a> {
    report: &'a ReportHandle,
}

impl<'a> CheckWindow<'a> {
    /// Announces the open and takes the guard that will announce the close.
    fn open(report: &'a ReportHandle) -> Self {
        report.check_started();
        Self { report }
    }
}

impl Drop for CheckWindow<'_> {
    fn drop(&mut self) {
        self.report.check_finished();
    }
}

impl<U: UnitsHalf> Trigger for UnitTrigger<U> {
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // Resolved lazily, so the factory stays network-free.
        let mut me: Option<U::Identity> = None;
        // Strictly serial: one unit per poll, run inline, so a service has one live unit at
        // a time; `drive_poll_loop` owns the cadence.
        drive_poll_loop(
            &self.gate,
            clock,
            stop,
            &self.poll_interval,
            self.diag.report(),
            || {
                // Take the lane before anything remote: a beat that cannot get it claims nothing,
                // so a waiter never holds a unit it will not start on. The guard covers the whole
                // beat; the `QueuedRunner` beneath re-enters it as a no-op, which is why the wait
                // is announced here, as a wait to poll: having claimed nothing, the waiter is a
                // spare the pool controller may retire.
                let mut lane = match &self.queue {
                    None => None,
                    Some(lane) => match lane.acquire_notifying(stop, || {
                        self.diag.report().queue_waiting_to_poll(lane.name());
                        self.diag
                            .narrate(&format!("afkd: waiting for queue {}", lane.name()));
                    }) {
                        Some(guard) => Some(guard),
                        // The stop won the wait: poll and claim nothing. No check window opens,
                        // since one opened here could not be honestly closed.
                        None => return PollBeat::Idle,
                    },
                };
                // From here the beat is a run in flight: what it claims is work a reload's
                // restart lets finish, every attempt and the finish, before it winds the stop.
                // A restart that already wound it refuses the beat, which then claims nothing.
                let Some(_in_flight) = runner.hold() else {
                    if let Some(lane) = &mut lane {
                        lane.give_back();
                    }
                    return PollBeat::Idle;
                };
                let (beat, claimed) = self.beat(&mut me, runner, clock, stop);
                // A beat that claimed nothing gives its turn back, so a service that polls often
                // spends its share of the lane on work and not on empty checks.
                if let (false, Some(lane)) = (claimed, &mut lane) {
                    lane.give_back();
                }
                beat
            },
        )
    }

    fn run_now(&self) {
        // Wake an idle drive loop to poll now…
        self.gate.request();
        // …and a run in flight's watch: on a busy trigger the gate alone only queues a
        // follow-up behind the current run.
        if let Some(watch) = lock(&self.live_watch).as_ref() {
            watch.request();
        }
    }
}

/// The spine's own suite, driven through a scripted [`UnitsHalf`] double rather
/// than a real plugin: what is proven here is the drive, once, for every plugin
/// trigger.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::{is_claim, CLAIM_MARKER};
    use crate::TASK_FILE;
    use afkd_engine::action::PostRun;
    use afkd_engine::claimjournal::ClaimJournal;
    use afkd_engine::control::ControlHandle;
    use afkd_engine::log::RUN_LOG_FILE;
    use afkd_engine::payload::Item;
    use afkd_engine::queue::{Place, QueueSlot, QueuedRunner, STRIDE};
    use afkd_engine::report::Reporter;
    use afkd_engine::run::{InFlight, Retire};
    use afkd_engine::supervisor::ReportingRunner;
    use afkd_engine::testutil::{FakeClock, RecordingReporter, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trace::TraceHandle;
    use afkd_lang::QueuePriority;
    use std::collections::VecDeque;
    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::PoisonError;
    use std::sync::{Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    #[test]
    fn a_claim_fault_reads_as_its_error_or_its_sentence() {
        fn is_error<E: std::error::Error + Send + Sync + 'static>() {}
        let transient: ClaimFault<std::io::Error> =
            std::io::Error::other("GET /cards: 502 Bad Gateway — 上流").into();
        assert_eq!(transient.to_string(), "GET /cards: 502 Bad Gateway — 上流");
        let fatal: ClaimFault<std::io::Error> =
            ClaimFault::Fatal("the token cannot read board `夜間`; nothing will ever claim".into());
        assert_eq!(
            fatal.to_string(),
            "the token cannot read board `夜間`; nothing will ever claim"
        );
        is_error::<ClaimFault<std::io::Error>>();
        is_error::<ClaimFault<String>>();
    }

    /// The double's nested scratch entry, `<NESTED_DIR>/<NESTED_FILE>`: a sub-location
    /// the spine has to mint itself.
    const NESTED_DIR: &str = "unit";
    /// The file under [`NESTED_DIR`], holding the unit's bare number.
    const NESTED_FILE: &str = "number";
    /// The scratch-root marker the double's `classify` parks on. In production a
    /// plugin's own `classify` decides a park; the spine only routes the verdict.
    const PARK_MARKER: &str = "park";

    /// The body of the renewing double's `n`th claim renewal: still a claim, and
    /// different every renewal, so the upstream cannot leave its last-touched stamp.
    fn renewal_body(owner: &str, n: u64) -> String {
        format!("{CLAIM_MARKER} owner={owner} renewal={n}")
    }

    /// The scripted units half's claim identity: a **struct**, not a `String`, so the
    /// associated-type seam is exercised rather than assumed (one upstream's identity
    /// is a whole user record, another's a bare login).
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Me {
        id: u64,
        login: String,
    }

    /// One scripted unit. Its brief carries what actually breaks a formatter — a
    /// multi-line body with wide CJK, an emoji and a trailing blank line — because the
    /// scratch layout is written verbatim and read back byte-for-byte.
    #[derive(Clone, Debug)]
    struct ScriptUnit {
        location: String,
        number: u64,
        brief: String,
        /// Files handed over by path, written after the text entries; one at [`TASK_FILE`]
        /// stands in for the inline brief.
        copies: Vec<(PathBuf, PathBuf)>,
    }

    impl ScriptUnit {
        fn new(location: &str, number: u64) -> Self {
            Self {
                location: location.into(),
                number,
                brief: format!(
                    "修复 #{number}: the retry storm 🚨\n\n\
                     The client retries forever once the token expires.\n\n    max_backoff = 30\n"
                ),
                copies: Vec::new(),
            }
        }
    }

    /// The scripted units half's state, shared between the test and the double.
    #[derive(Default)]
    struct Script {
        /// This double's name in the shared poll witness. Set by [`Script::tagged`];
        /// empty (and unread) for the single-trigger tests.
        tag: String,
        /// Every `try_claim_next` this script — or any script sharing the log — was asked
        /// for, by `tag`, in call order. Pushed **before** anything else the double does,
        /// so "this trigger was never polled" and "these triggers polled in this order" are
        /// both direct readings. An `Arc` rather than a bare `Mutex` like the fields
        /// below precisely so two scripts on one lane write into ONE log.
        polls: Arc<Mutex<Vec<String>>>,
        /// Units handed out by successive polls, front first; an empty queue is an
        /// idle poll.
        queue: Mutex<VecDeque<ScriptUnit>>,
        /// `resolve_me` fails while set.
        no_identity: AtomicBool,
        /// `try_claim_next` fails while set.
        poll_error: AtomicBool,
        /// `try_claim_next` returns this **fatal** verdict while set — the upstream has
        /// answered definitively and no later beat can do better.
        claim_fatal: Mutex<Option<String>>,
        /// Locations whose stale claim the double can reconstruct and release.
        releasable: Mutex<Vec<String>>,
        /// Every `release_stale` key the double split and released, in order.
        reaped: Mutex<Vec<String>>,
        /// Every scratch dir a `classify` was handed, in order.
        classified: Mutex<Vec<PathBuf>>,
        /// Every terminal lifecycle, as `(key, outcome, facts)`.
        finished: Mutex<Vec<(String, UnitOutcome, RunFacts)>>,
        /// `finish` reports the terminal state as **undelivered** while set — the
        /// double's `on_done`/`on_fail` did not reach the remote.
        undelivered: AtomicBool,
        /// Every `attempt_failed(n, max)` the double was told about, in order — so a
        /// round's per-attempt mark can be told from the run's monotonic attempt index.
        attempt_marks: Mutex<Vec<(u32, u32)>>,
        /// The scripted unit's **comment thread**: what a watch on the claimed unit
        /// reads. A run posts into it ([`CommentingRunner`]), which is physically what
        /// "a human commented while the agent was working" is.
        comments: Mutex<Vec<crate::watch::WatchedComment>>,
        /// How many times a watch read that thread. Every watched test pins an hour-long
        /// `watch_interval`, so no tick can run and this counts run-end **sweeps**.
        comment_reads: AtomicU64,
        /// The ordered witness of what happened when — one entry per attempt, one per
        /// terminal lifecycle — so "the rounds all ran before `finish`" is a direct
        /// reading rather than an inference from two counts.
        timeline: Mutex<Vec<String>>,
        /// The double runs reference §11.9 hooks while set: `before_run` and
        /// `after_finish` each write a line into `timeline` and their context into
        /// `hook_contexts`. Unset — the default — they are the trait's no-ops.
        hooks: AtomicBool,
        /// `before_run` fails with this reason while set — a failing `on_claim`.
        claim_hook_fault: Mutex<Option<String>>,
        /// `after_finish` diagnoses this while set — a failing `on_done`.
        finish_hook_fault: Mutex<Option<String>>,
        /// Every context a hook was handed, in order.
        hook_contexts: Mutex<Vec<RunContext>>,
        /// Every context `after_fault` was handed, in order, with whether its scratch dir
        /// existed at the time of the call.
        fail_contexts: Mutex<Vec<(RunContext, bool)>>,
    }

    /// One comment on the scripted unit.
    fn script_comment(id: &str, author: &str, body: &str, at: u64) -> crate::watch::WatchedComment {
        crate::watch::WatchedComment {
            id: id.into(),
            author: author.into(),
            author_name: author.into(),
            body: body.into(),
            at: std::time::UNIX_EPOCH + Duration::from_secs(at),
        }
    }

    /// The thread a claim leaves behind: one comment the brief was built from, so a
    /// watcher opened over these comments starts **seeded** and its first read reports
    /// rather than baselines — the shape every comment-reading claim has.
    fn claimed_thread() -> Mutex<Vec<crate::watch::WatchedComment>> {
        Mutex::new(vec![script_comment("c1", "robin", "the original ask", 100)])
    }

    impl Script {
        fn shared() -> Arc<Self> {
            Arc::new(Self {
                releasable: Mutex::new(vec!["acme/widgets".into()]),
                comments: claimed_thread(),
                ..Self::default()
            })
        }
        /// A script that logs its polls into the shared witness `polls` under `tag` —
        /// the shape two services contending for one lane need.
        fn tagged(tag: &str, polls: &Arc<Mutex<Vec<String>>>) -> Arc<Self> {
            Arc::new(Self {
                tag: tag.into(),
                polls: Arc::clone(polls),
                releasable: Mutex::new(vec!["acme/widgets".into()]),
                comments: claimed_thread(),
                ..Self::default()
            })
        }
        fn queue(self: &Arc<Self>, units: impl IntoIterator<Item = ScriptUnit>) -> &Arc<Self> {
            lock(&self.queue).extend(units);
            self
        }
        fn finished(&self) -> Vec<(String, UnitOutcome, RunFacts)> {
            lock(&self.finished).clone()
        }
        /// How many times a watch read the comments — every one of them a run-end sweep,
        /// given the hour-long interval the watched tests pin.
        fn sweeps(&self) -> u64 {
            self.comment_reads.load(Ordering::SeqCst)
        }
    }

    /// The scripted units half's settings block.
    struct ScriptCfg {
        poll_interval: DurationSpec,
        max_attempts: u32,
        /// The watch interval, as the spine sees it. `None` — the default — is a spine
        /// that asks for no watch, and must behave exactly as it did before the run-end
        /// sweep existed.
        watch_interval: Option<DurationSpec>,
    }

    impl Default for ScriptCfg {
        fn default() -> Self {
            Self {
                poll_interval: DurationSpec::Fixed(Duration::from_secs(180)),
                max_attempts: 1,
                watch_interval: None,
            }
        }
    }

    /// A watched service, with `max_attempts` per round. The interval is an **hour**, so
    /// the polling thread provably cannot tick inside a test and every comment read the
    /// script counts is the run-end sweep's.
    fn watching(max_attempts: u32) -> ScriptCfg {
        ScriptCfg {
            max_attempts,
            watch_interval: Some(DurationSpec::Fixed(Duration::from_secs(3600))),
            ..ScriptCfg::default()
        }
    }

    /// The scripted units half: enough of a real one (a nested scratch layout, a
    /// marker-reading `classify`, a recording `finish`) to drive every spine path.
    struct ScriptUnits {
        script: Arc<Script>,
    }

    impl UnitsHalf for ScriptUnits {
        type Client = Arc<Script>;
        type Config = ScriptCfg;
        type Identity = Me;
        type Unit = ScriptUnit;
        type Error = String;

        const RUN_KIND: &'static str = "issue";
        const VENDOR: &'static str = "scriptunits";

        fn new(client: Self::Client, _cfg: &Self::Config) -> Self {
            Self { script: client }
        }

        fn spine(cfg: &Self::Config) -> SpineSettings {
            SpineSettings {
                poll_interval: cfg.poll_interval,
                max_attempts: cfg.max_attempts,
                creds_env: BTreeMap::from([("SCRIPT_TOKEN".to_owned(), "PAT".to_owned())]),
                watch_interval: cfg.watch_interval,
            }
        }

        fn resolve_me(&self) -> Result<Me, String> {
            if self.script.no_identity.load(Ordering::SeqCst) {
                return Err("current user: 401 unauthorized".into());
            }
            Ok(Me {
                id: 7,
                login: "afkd-bot".into(),
            })
        }

        fn try_claim_next(
            &self,
            me: &Me,
            diag: &Diagnostics,
            _clock: &dyn Clock,
            _stop: &StopToken,
        ) -> Result<Option<ScriptUnit>, ClaimFault<String>> {
            // The poll witness, first thing: a beat that reaches the units half at all is
            // recorded here, whether or not anything is eligible.
            lock(&self.script.polls).push(self.script.tag.clone());
            if self.script.poll_error.load(Ordering::SeqCst) {
                return Err(ClaimFault::Transient("list issues: 502 bad gateway".into()));
            }
            if let Some(reason) = lock(&self.script.claim_fatal).clone() {
                return Err(ClaimFault::Fatal(reason));
            }
            let unit = lock(&self.script.queue).pop_front();
            if unit.is_some() {
                // The claim-time lifecycle moment the units half logs through the spine's
                // diagnostics rather than propagating.
                diag.diagnose(&format!("afkd: claimed for {}", me.login));
            }
            Ok(unit)
        }

        fn release_stale(&self, key: &str, _me: &Me, _diag: &Diagnostics) -> Option<bool> {
            let (location, number) = key
                .rsplit_once('#')
                .filter(|(location, _)| !location.is_empty())?;
            let number: u64 = number.parse().ok()?;
            let releasable = lock(&self.script.releasable).contains(&location.to_owned());
            if releasable {
                lock(&self.script.reaped).push(format!("{location}#{number}"));
            }
            Some(releasable)
        }

        fn unit_key(&self, unit: &ScriptUnit) -> String {
            format!("{}#{}", unit.location, unit.number)
        }

        fn unit_id(&self, unit: &ScriptUnit) -> String {
            unit.number.to_string()
        }

        fn unit_payload(&self, unit: &ScriptUnit) -> Option<Payload> {
            Some(Payload::Item(Item::new(
                unit.number.to_string(),
                self.unit_key(unit),
            )))
        }

        /// A trigger child serving `@acme/kanban` while hooks run, the trait's default
        /// otherwise — so the test can tell the stamp from the context default.
        fn unit_actions(&self) -> ActionHandle {
            if self.script.hooks.load(Ordering::SeqCst) {
                ActionHandle::new(Arc::new(KanbanChild))
            } else {
                ActionHandle::noop()
            }
        }

        fn unit_env(&self, unit: &ScriptUnit) -> BTreeMap<String, String> {
            BTreeMap::from([
                ("SCRIPT_REPO".to_owned(), unit.location.clone()),
                ("SCRIPT_ISSUE_NUMBER".to_owned(), unit.number.to_string()),
            ])
        }

        fn scratch_layout(&self, unit: &ScriptUnit) -> Vec<(PathBuf, ScratchFile)> {
            let brief_copied = unit
                .copies
                .iter()
                .any(|(rel, _)| rel == Path::new(TASK_FILE));
            let brief = (!brief_copied).then(|| {
                (
                    PathBuf::from(TASK_FILE),
                    ScratchFile::Text(unit.brief.clone()),
                )
            });
            brief
                .into_iter()
                .chain([
                    // A **nested** entry: the spine has to mint the sub-location itself.
                    (
                        PathBuf::from(NESTED_DIR).join(NESTED_FILE),
                        ScratchFile::Text(unit.number.to_string()),
                    ),
                ])
                .chain(
                    unit.copies
                        .iter()
                        .map(|(rel, from)| (rel.clone(), ScratchFile::Copy(from.clone()))),
                )
                .collect()
        }

        /// The mid-run watch, as a **real** [`CommentWatcher`] over the scripted comments:
        /// what a sweep decides, filters and renders is production code here, and only
        /// the thread beneath it is scripted.
        fn watch_unit(
            &self,
            _unit: &ScriptUnit,
            scratch: &Path,
            memory: ClaimMemory,
        ) -> Option<Box<dyn crate::watch::UnitWatcher>> {
            let seen: Vec<String> = lock(&self.script.comments)
                .iter()
                .map(|c| c.id.clone())
                .collect();
            let script = Arc::clone(&self.script);
            let fetch = Box::new(move || {
                script.comment_reads.fetch_add(1, Ordering::SeqCst);
                Some(lock(&script.comments).clone())
            });
            Some(Box::new(crate::watch::CommentWatcher::new(
                fetch,
                Some(seen),
                crate::watch::WatchSpec {
                    me: "afkd-bot".into(),
                    scratch,
                    memory,
                    noun: "this issue",
                },
            )))
        }

        fn classify(&self, _unit: &ScriptUnit, scratch: &Path, facts: &RunFacts) -> UnitOutcome {
            lock(&self.script.classified).push(scratch.to_path_buf());
            if scratch.join(PARK_MARKER).is_file() {
                return UnitOutcome::Park;
            }
            UnitOutcome::from_facts(facts)
        }

        fn attempt_failed(
            &self,
            _unit: &ScriptUnit,
            n: u32,
            max: u32,
            _facts: &RunFacts,
            _diag: &Diagnostics,
        ) {
            lock(&self.script.attempt_marks).push((n, max));
        }

        fn after_fault(
            &self,
            _unit: &ScriptUnit,
            _runner: &(dyn StepsRunner + Sync),
            ctx: &RunContext,
            _diag: &Diagnostics,
        ) {
            lock(&self.script.fail_contexts).push((ctx.clone(), ctx.scratch_dir.is_dir()));
        }

        fn finish(
            &self,
            unit: &ScriptUnit,
            _me: &Me,
            outcome: UnitOutcome,
            facts: &RunFacts,
            _diag: &Diagnostics,
        ) -> bool {
            lock(&self.script.timeline).push("finish".into());
            lock(&self.script.finished).push((self.unit_key(unit), outcome, facts.clone()));
            !self.script.undelivered.load(Ordering::SeqCst)
        }

        fn before_run(
            &self,
            _unit: &ScriptUnit,
            _runner: &(dyn StepsRunner + Sync),
            ctx: &RunContext,
            _diag: &Diagnostics,
        ) -> Result<(), String> {
            if !self.script.hooks.load(Ordering::SeqCst) {
                return Ok(());
            }
            lock(&self.script.timeline).push(format!("before_run {}", ctx.run_token));
            lock(&self.script.hook_contexts).push(ctx.clone());
            lock(&self.script.claim_hook_fault)
                .clone()
                .map_or(Ok(()), Err)
        }

        fn after_finish(
            &self,
            _unit: &ScriptUnit,
            outcome: UnitOutcome,
            _runner: &(dyn StepsRunner + Sync),
            ctx: &RunContext,
            diag: &Diagnostics,
        ) {
            if !self.script.hooks.load(Ordering::SeqCst) {
                return;
            }
            lock(&self.script.timeline).push(format!("after_finish {outcome:?} {}", ctx.run_token));
            lock(&self.script.hook_contexts).push(ctx.clone());
            if let Some(reason) = lock(&self.script.finish_hook_fault).clone() {
                diag.err(&reason);
            }
        }
    }

    /// A runner standing in for a tracker skill's *ask* action: it writes the
    /// `park` marker into the attempt's scratch dir, then returns cleanly.
    struct MarkerRunner {
        seen: Mutex<Vec<PathBuf>>,
    }
    impl MarkerRunner {
        fn new() -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
            }
        }
        /// The scratch dir of each attempt, in call order.
        fn attempts(&self) -> Vec<PathBuf> {
            lock(&self.seen).clone()
        }
    }
    impl StepsRunner for MarkerRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            lock(&self.seen).push(base.scratch_dir.clone());
            std::fs::write(base.scratch_dir.join(PARK_MARKER), b"").unwrap();
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    /// A runner replaying one [`RunFacts`] per attempt — the shape that can tell the
    /// *first* attempt's facts from the *last*, which the shared
    /// `ScriptRunner::with_facts` (one crafted value for every run) cannot.
    struct FactsRunner {
        facts: Mutex<VecDeque<RunFacts>>,
        seen: Mutex<Vec<PathBuf>>,
    }
    impl FactsRunner {
        fn new(facts: impl IntoIterator<Item = RunFacts>) -> Self {
            Self {
                facts: Mutex::new(facts.into_iter().collect()),
                seen: Mutex::new(Vec::new()),
            }
        }
        /// The scratch dir of each attempt, in call order.
        fn attempts(&self) -> Vec<PathBuf> {
            lock(&self.seen).clone()
        }
    }
    impl StepsRunner for FactsRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }
        fn run_once_facts(&self, base: &RunContext) -> RunFacts {
            lock(&self.seen).push(base.scratch_dir.clone());
            lock(&self.facts).pop_front().unwrap_or_else(RunFacts::none)
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    /// The comment a human writes into the tail window — after the watch's last tick,
    /// with the agent still running — in the shape that actually breaks a renderer:
    /// multi-line, a fenced block, wide CJK, an emoji and trailing whitespace.
    const LATE: &str = "别用 30 秒的固定退避 🚨\n\nUse the header the server sends:\n\n\
                        ```toml\n[retry]\nmax_backoff = \"30s\"\n```\n\nand cap it there.   ";

    /// A runner that is **spoken to while it works**: each attempt posts the next
    /// scripted comment onto the script's unit before returning, which is physically
    /// what a human commenting mid-run is. With the hour-long `watch_interval` the
    /// watched tests pin, no poll can see it — only the run-end sweep can.
    ///
    /// Its facts carry the attempt's index as `turns`, so the terminal lifecycle's facts
    /// can be told apart round by round.
    struct CommentingRunner {
        script: Arc<Script>,
        /// One entry per attempt, front first: what that attempt's run says on the unit.
        /// An exhausted queue is a quiet run.
        says: Mutex<VecDeque<String>>,
        outcome: Signal,
        seen: Mutex<Vec<PathBuf>>,
    }

    impl CommentingRunner {
        fn new(
            script: &Arc<Script>,
            says: impl IntoIterator<Item = String>,
            outcome: Signal,
        ) -> Self {
            Self {
                script: Arc::clone(script),
                says: Mutex::new(says.into_iter().collect()),
                outcome,
                seen: Mutex::new(Vec::new()),
            }
        }
        /// The scratch dir of each attempt, in call order.
        fn attempts(&self) -> Vec<PathBuf> {
            lock(&self.seen).clone()
        }
    }

    impl StepsRunner for CommentingRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }
        fn run_once_facts(&self, base: &RunContext) -> RunFacts {
            lock(&self.seen).push(base.scratch_dir.clone());
            let n = lock(&self.seen).len() as u32;
            lock(&self.script.timeline).push(format!("run {n}"));
            if let Some(body) = lock(&self.says).pop_front() {
                let id = lock(&self.script.comments).len() + 1;
                let comment =
                    script_comment(&format!("c{id}"), "robin", &body, 100 + id as u64 * 10);
                lock(&self.script.comments).push(comment);
            }
            RunFacts {
                turns: Some(n),
                ..RunFacts::of(self.outcome.clone())
            }
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    /// Every [`DisposeRunDir`] call an ephemeral harness saw, as
    /// `(run_dir, keep_under, clean)`.
    type DisposeLog = Arc<Mutex<Vec<(PathBuf, Option<PathBuf>, bool)>>>;

    /// A trigger over a scripted units half, with its diagnostics captured.
    struct Harness {
        tmp: TempDir,
        scratch_root: PathBuf,
        /// The temp base [`Harness::ephemeral`] mints attempts under — a sibling of
        /// `scratch_root`, so a test can tell the two apart.
        temp_root: PathBuf,
        /// Every disposal an ephemeral harness made, in order.
        disposed: DisposeLog,
        script: Arc<Script>,
        capture: Arc<RecordingSink>,
        recorder: Arc<RecordingReporter>,
        trigger: UnitTrigger<ScriptUnits>,
    }

    impl Harness {
        fn with(script: Arc<Script>, cfg: &ScriptCfg) -> Self {
            let tmp = TempDir::new().unwrap();
            let scratch_root = tmp.path().join("scratch");
            let capture = RecordingSink::shared();
            let recorder = RecordingReporter::shared();
            let trigger = UnitTrigger::<ScriptUnits>::new(
                Arc::clone(&script),
                cfg,
                tmp.path().join("work"),
                &scratch_root,
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_report(recorder.handle("svc"));
            Self {
                temp_root: tmp.path().join("tmp"),
                disposed: DisposeLog::default(),
                tmp,
                scratch_root,
                script,
                capture,
                recorder,
                trigger,
            }
        }
        fn new(script: Arc<Script>) -> Self {
            Self::with(script, &ScriptCfg::default())
        }
        /// This harness as a `persist_runs false` service: attempts mint under
        /// `temp_root`, on the fixed naming clock, and are disposed of through a
        /// recording stand-in for `afkd_system::fs::dispose_run_dir` (this crate cannot
        /// name it) — delete when clean, else move under the keep root. Both roots share
        /// one tempdir, so a `rename` is the move.
        fn ephemeral(mut self) -> Self {
            let disposed = Arc::clone(&self.disposed);
            let dispose: DisposeRunDir = Arc::new(move |run_dir, keep_under, clean| {
                lock(&disposed).push((
                    run_dir.to_path_buf(),
                    keep_under.map(Path::to_path_buf),
                    clean,
                ));
                if clean {
                    std::fs::remove_dir_all(run_dir).unwrap();
                } else if let Some(root) = keep_under {
                    std::fs::create_dir_all(root).unwrap();
                    std::fs::rename(run_dir, root.join(run_dir.file_name().unwrap())).unwrap();
                } else {
                    return;
                }
                let _ = std::fs::remove_dir(run_dir.parent().unwrap());
            });
            self.trigger = self
                .trigger
                .with_naming_clock(Arc::new(FixedClock))
                .with_ephemeral_scratch(Some((self.temp_root.clone(), dispose)));
            self
        }
        fn events(&self) -> Vec<String> {
            self.recorder.snapshot()
        }
    }

    fn me() -> Me {
        Me {
            id: 7,
            login: "afkd-bot".into(),
        }
    }

    /// A [`LogClock`] pinned to a fixed instant, so the §5 run id is deterministic.
    struct FixedClock;
    impl LogClock for FixedClock {
        fn now_local(&self) -> afkd_engine::logclock::StampTime {
            afkd_engine::logclock::StampTime {
                year: 2026,
                month: 7,
                day: 8,
                hour: 9,
                minute: 40,
                second: 0,
                millis: 0,
            }
        }
    }

    // --- Attempts ---

    #[test]
    fn an_exhausted_unit_reports_the_last_attempts_facts() {
        // Every attempt faults, so the unit is Failed and the facts that ride into the
        // terminal dispatch are the LAST attempt's, not the first's — the `@{run:…}`
        // seam's endpoint. Each attempt carries distinct facts so the two are telling
        // apart.
        let h = Harness::with(
            Script::shared(),
            &ScriptCfg {
                max_attempts: 2,
                ..ScriptCfg::default()
            },
        );
        let attempt = |n: u32, cost: f64| RunFacts {
            outcome: Signal::Fault(format!("cargo test: {n} failed")),
            duration: Duration::from_millis(0),
            cost,
            turns: Some(n),
            tokens: Some(120 * u64::from(n)),
            run_id: Some(format!("260708-094000-issue-7-{n}")),
            parked: false,
            stopped: false,
        };
        let runner = FactsRunner::new([attempt(1, 0.17), attempt(2, 0.42)]);

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(runner.attempts().len(), 2, "both attempts burned");
        let finished = h.script.finished();
        assert_eq!(finished.len(), 1);
        let (key, outcome, facts) = &finished[0];
        assert_eq!(key, "acme/widgets#7");
        assert_eq!(*outcome, UnitOutcome::Failed);
        assert!((facts.cost - 0.42).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(2));
        assert_eq!(facts.tokens, Some(240));
        assert_eq!(facts.run_id.as_deref(), Some("260708-094000-issue-7-2"));
    }

    #[test]
    fn a_park_classification_is_terminal_and_does_not_burn_attempts() {
        // The clarification gate, spine-side: the units half's `classify` reads its marker
        // out of the attempt's own scratch dir and parks. A park is terminal like a
        // clean run — three attempts were allowed, one ran — and it reaches `finish` as
        // `Park`, not as a failure.
        let h = Harness::with(
            Script::shared(),
            &ScriptCfg {
                max_attempts: 3,
                ..ScriptCfg::default()
            },
        );
        let runner = MarkerRunner::new();

        let did_work = h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(
            runner.attempts().len(),
            1,
            "a park never burns the remaining attempts"
        );
        assert_eq!(h.script.finished()[0].1, UnitOutcome::Park);
        assert!(did_work, "a park did work, like a clean run");
        // The dir `classify` was handed is the attempt's own — the marker can only ever
        // speak for the attempt that wrote it.
        assert_eq!(lock(&h.script.classified).clone(), runner.attempts());
    }

    // --- Rounds: the run-end sweep (`crate::watch`) ---

    /// A comment that lands after the watch's last tick is found by the
    /// run-end sweep, earns the unit a second round of the *same* run with the text
    /// already in that round's brief, and only then does the terminal lifecycle run —
    /// once, last, carrying the last round's facts.
    #[test]
    fn a_sweep_that_finds_something_runs_another_round_before_finish() {
        let h = Harness::with(Script::shared(), &watching(1));
        // Round 1's run is spoken to; round 2's is not, so the run settles.
        let runner = CommentingRunner::new(&h.script, [LATE.to_owned()], Signal::Proceed);

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(
            lock(&h.script.timeline).clone(),
            vec!["run 1", "run 2", "finish"],
            "the second round runs before anything terminal"
        );
        // `n` keeps counting across rounds: each attempt keeps its own §5 dir.
        let dirs: Vec<String> = runner
            .attempts()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            dirs[0].ends_with("-issue-7-1") && dirs[1].ends_with("-issue-7-2"),
            "{dirs:?}"
        );
        let finished = h.script.finished();
        assert_eq!(
            finished.len(),
            1,
            "one terminal lifecycle, not one per round"
        );
        assert_eq!(
            finished[0].2.turns,
            Some(2),
            "…carrying the last round's facts"
        );
        // The comment nobody heard is in round 2's brief before round 2's agent reads it,
        // and the frame is written once and first: the delivery's own `---` rule lands
        // *under* the header rather than escaping it (ADR-0081 §2).
        let brief = std::fs::read_to_string(runner.attempts()[1].join(TASK_FILE)).unwrap();
        assert!(
            brief.starts_with(&brief::header("scriptunits", "issue", "acme/widgets#7"))
                && brief.contains("修复 #7")
                && brief.contains("max_backoff")
                && brief.contains(LATE.trim_end()),
            "round 2's brief carries the swept comment under the framed claim-time task:\n{brief}"
        );
    }

    /// A unit that had no comments when it was claimed is no different: the claim read the
    /// empty thread, so a comment made during the run is news the sweep delivers, not a
    /// baseline it swallows.
    #[test]
    fn a_comment_during_the_run_on_an_uncommented_unit_earns_a_round() {
        let script = Arc::new(Script {
            releasable: Mutex::new(vec!["acme/widgets".into()]),
            ..Script::default()
        });
        let h = Harness::with(script, &watching(1));
        let runner = CommentingRunner::new(&h.script, [LATE.to_owned()], Signal::Proceed);

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(
            lock(&h.script.timeline).clone(),
            vec!["run 1", "run 2", "finish"],
            "the comment earns a second round"
        );
        let brief = std::fs::read_to_string(runner.attempts()[1].join(TASK_FILE)).unwrap();
        assert!(
            brief.contains(LATE.trim_end()),
            "round 2's brief carries the comment:\n{brief}"
        );
    }

    /// A unit being actively chatted at cannot run forever: the rounds are
    /// capped, and hitting the cap leaves a line naming the unit whose last comment went
    /// unanswered rather than silence.
    #[test]
    fn the_round_cap_bounds_the_rounds_and_names_the_unit() {
        let h = Harness::with(Script::shared(), &watching(1));
        // Every round is spoken to inside the tail window of the one before it.
        let runner = CommentingRunner::new(
            &h.script,
            (1..=8).map(|i| format!("再补充第 {i} 点 🚨\n\n{LATE}")),
            Signal::Proceed,
        );

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(
            runner.attempts().len(),
            1 + FOLLOW_UP_ROUNDS as usize,
            "one round plus the cap's worth of follow-ups"
        );
        assert_eq!(h.script.finished().len(), 1);
        let texts = h.capture.texts();
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.contains("running another round"))
                .count(),
            FOLLOW_UP_ROUNDS as usize,
            "{texts:?}"
        );
        assert!(
            h.capture.saw(
                "afkd: acme/widgets#7 was spoken to after the last agent stopped and the \
                 follow-up round cap was reached"
            ),
            "{texts:?}"
        );
        assert!(
            h.events()
                .iter()
                .any(|e| e.starts_with("service_error:svc:")),
            "the cap is operator-visible, not just a scrollback line: {:?}",
            h.events()
        );
    }

    /// A unit that spent its attempt budget earns no round, however much was
    /// said while it was failing — and the units half's per-attempt mark still renders the
    /// *within-round* index, never an `n` past `max`.
    #[test]
    fn a_failed_outcome_earns_no_round() {
        let h = Harness::with(Script::shared(), &watching(2));
        let runner = CommentingRunner::new(
            &h.script,
            (1..=4).map(|i| format!("still broken, see 第 {i} 条 🚨")),
            Signal::Fault("cargo test: 3 failed".into()),
        );

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(
            runner.attempts().len(),
            2,
            "the budget, and nothing after it"
        );
        assert_eq!(
            lock(&h.script.attempt_marks).clone(),
            vec![(1, 2), (2, 2)],
            "the mark renders 'attempt n of max', so n never passes max"
        );
        let finished = h.script.finished();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].1, UnitOutcome::Failed);
    }

    /// Shutdown is not the time for another agent or another upstream read —
    /// whether it is a service stop or a drain that only winds the service down.
    #[test]
    fn a_stopped_run_earns_no_round_and_no_sweep() {
        for flip in [StopToken::stop, StopToken::wind_down] {
            let h = Harness::with(Script::shared(), &watching(1));
            let runner = CommentingRunner::new(&h.script, [LATE.to_owned()], Signal::Proceed);
            let stop = StopToken::new();
            flip(&stop);

            h.trigger
                .run_unit(&runner, &stop, &ScriptUnit::new("acme/widgets", 7), &me());

            assert_eq!(runner.attempts().len(), 1, "no round on the way down");
            assert_eq!(h.script.sweeps(), 0, "and no upstream read either");
        }
    }

    /// The overwhelming majority: nothing was said, so the run is one round
    /// and one terminal lifecycle, for one extra comment read.
    #[test]
    fn a_quiet_unit_runs_one_round_and_one_terminal_lifecycle() {
        let h = Harness::with(Script::shared(), &watching(1));
        let runner = CommentingRunner::new(&h.script, [], Signal::Proceed);

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(lock(&h.script.timeline).clone(), vec!["run 1", "finish"]);
        assert_eq!(h.script.sweeps(), 1, "one extra comment read per run");
    }

    /// A spine that asks for no watch is left exactly as it was: no upstream read
    /// and no round, however loudly the unit is spoken to.
    #[test]
    fn without_a_watch_interval_nothing_sweeps_and_nothing_repeats() {
        let h = Harness::with(Script::shared(), &ScriptCfg::default());
        let runner = CommentingRunner::new(
            &h.script,
            (1..=3).map(|i| format!("第 {i} 条 🚨\n\n{LATE}")),
            Signal::Proceed,
        );

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert_eq!(lock(&h.script.timeline).clone(), vec!["run 1", "finish"]);
        assert_eq!(h.script.sweeps(), 0, "the upstream is never read mid-run");
        assert_eq!(h.script.finished()[0].1, UnitOutcome::Clean);
    }

    // --- The claim journal (ADR-0059) ---

    /// An in-memory [`ClaimJournal`], the shape the app's file-backed one has: the
    /// in-flight set per owner, readable back by the test.
    #[derive(Default)]
    struct MemoryJournal {
        held: Mutex<Vec<String>>,
    }
    impl ClaimJournal for MemoryJournal {
        fn claim(&self, _owner: &str, key: &str) {
            lock(&self.held).push(key.to_owned());
        }
        fn release(&self, _owner: &str, key: &str) {
            lock(&self.held).retain(|k| k != key);
        }
        fn abandon(&self, _owner: &str, key: &str) {
            // One set stands in for both the live and victim halves here, so insert
            // only if absent — `claim` already pushed the key this run started from.
            let mut held = lock(&self.held);
            if !held.iter().any(|k| k == key) {
                held.push(key.to_owned());
            }
        }
        fn in_flight(&self, _owner: &str) -> Vec<String> {
            lock(&self.held).clone()
        }
    }

    fn journal() -> (ClaimTracker, Arc<MemoryJournal>) {
        let journal = Arc::new(MemoryJournal::default());
        let tracker = ClaimTracker::new(Arc::clone(&journal) as Arc<dyn ClaimJournal>, "svc");
        (tracker, journal)
    }

    #[test]
    fn a_claim_is_journalled_before_the_run_and_released_after() {
        let (tracker, journal) = journal();
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker));

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/widgets#7".to_owned()],
            "the claim is recorded BEFORE the run"
        );

        trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );
        assert!(
            journal.in_flight("svc").is_empty(),
            "the finished run clears the entry"
        );
    }

    /// The trigger child [`ScriptUnits`]' hooked double stamps: it serves `@acme/kanban`,
    /// and answers nothing, because no test here runs code that calls or enters it.
    struct KanbanChild;

    impl afkd_engine::action::PluginActions for KanbanChild {
        fn serves(&self, install: &str) -> bool {
            install == "@acme/kanban"
        }

        fn call(
            &self,
            install: &str,
            action: &str,
            _args: Vec<(Option<String>, Value)>,
        ) -> Result<afkd_engine::action::ActionEnd, String> {
            Err(format!("{install}.{action}: not called here"))
        }

        fn enter(
            &self,
            install: &str,
            withable: &str,
            _args: Vec<(Option<String>, Value)>,
        ) -> Result<Box<dyn afkd_engine::action::PluginScope>, String> {
            Err(format!("{install}.{withable}: not entered here"))
        }
    }

    /// A runner whose attempt faults after it writes the `park` marker: a run its trigger
    /// parks, which is not a failed one.
    struct ParkingFaultRunner;
    impl StepsRunner for ParkingFaultRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            std::fs::write(base.scratch_dir.join(PARK_MARKER), b"").unwrap();
            Signal::Fault("daemon.afk:5: asked a question — 提問".into())
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    #[test]
    fn each_faulted_attempt_runs_after_fault_in_its_own_kept_dir() {
        // Two attempts under `max_attempts 2`, both faulting, in an ephemeral service:
        // each gets its own call, in `scratch_root/<that attempt's run id>`, which exists
        // by then although the attempt ran in temp, carrying its own fault and no payload.
        let h = Harness::with(
            Script::shared(),
            &ScriptCfg {
                max_attempts: 2,
                ..ScriptCfg::default()
            },
        )
        .ephemeral();
        let fault = |n: u32| format!("daemon.afk:3: cargo test: {n} failed — 失敗");
        let attempt = |n: u32| RunFacts {
            duration: Duration::from_millis(40 * u64::from(n)),
            ..RunFacts::of(Signal::Fault(fault(n)))
        };
        let runner = FactsRunner::new([attempt(1), attempt(2)]);

        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        let attempts = runner.attempts();
        assert_eq!(attempts.len(), 2);
        let calls = lock(&h.script.fail_contexts).clone();
        assert_eq!(calls.len(), 2, "one call per faulted attempt");
        for (i, (ctx, existed)) in calls.iter().enumerate() {
            let n = u32::try_from(i + 1).unwrap();
            let id = attempts[i].file_name().unwrap();
            assert_eq!(ctx.scratch_dir, h.scratch_root.join(id), "attempt {n}");
            assert!(existed, "attempt {n}: its kept dir exists at the call");
            assert_eq!(ctx.run_token.as_str(), format!("issue-7-fail-{n}"));
            assert_eq!(
                ctx.post_run,
                Some(PostRun {
                    ok: false,
                    duration: Duration::from_millis(40 * u64::from(n)),
                    error: fault(n),
                }),
                "attempt {n}: its own fault"
            );
            assert_eq!(ctx.payload, None, "attempt {n}");
            assert!(ctx.slot_values.is_empty(), "attempt {n}");
            assert_eq!(ctx.claim.as_deref(), Some("acme/widgets#7"), "attempt {n}");
            assert_eq!(ctx.extra_env["SCRIPT_ISSUE_NUMBER"], "7", "attempt {n}");
        }
        assert_ne!(calls[0].0.scratch_dir, calls[1].0.scratch_dir);
        assert!(
            h.scratch_root
                .join(attempts[0].file_name().unwrap())
                .is_dir(),
            "the faulted attempt is kept"
        );
    }

    #[test]
    fn a_clean_attempt_and_a_parked_one_run_no_after_fault() {
        let h = Harness::new(Script::shared());
        h.trigger.run_unit(
            &FactsRunner::new([RunFacts::of(Signal::Proceed)]),
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );
        assert!(lock(&h.script.fail_contexts).is_empty(), "a clean attempt");

        let h = Harness::new(Script::shared());
        h.trigger.run_unit(
            &ParkingFaultRunner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );
        assert_eq!(
            h.script.finished()[0].1,
            UnitOutcome::Park,
            "the faulted attempt was parked"
        );
        assert!(lock(&h.script.fail_contexts).is_empty(), "a parked one");
    }

    #[test]
    fn every_attempt_and_hook_context_carries_the_units_trigger_child() {
        // reference §13.5: an attempt's `on_run` reaches its trigger's plugin over the
        // running child exactly as a hook does, so both contexts carry the double's
        // handle. Two attempts, so a stamp only on the first is caught.
        let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
        let h = Harness::with(
            Arc::clone(&script),
            &ScriptCfg {
                max_attempts: 2,
                ..ScriptCfg::default()
            },
        );
        let runner = ScriptRunner::new([Signal::Fault("cargo test — 失敗".into())]);
        h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );
        let attempts = runner.seen();
        assert_eq!(attempts.len(), 2);
        let hooks = lock(&script.hook_contexts).clone();
        assert_eq!(hooks.len(), 2, "on_claim and the post-run hook");
        for ctx in attempts.iter().chain(&hooks) {
            assert!(ctx.actions.serves("@acme/kanban"), "{}", ctx.run_token);
            assert!(!ctx.actions.serves("@acme/other"), "{}", ctx.run_token);
        }
    }

    /// A script whose double runs hooks, `before_run` failing with `claim_fault` when
    /// set, queued with `unit`.
    fn hooked(unit: ScriptUnit, claim_fault: Option<&str>) -> Arc<Script> {
        let script = Script::shared();
        script.hooks.store(true, Ordering::SeqCst);
        *lock(&script.claim_hook_fault) = claim_fault.map(str::to_owned);
        script.queue([unit]);
        script
    }

    /// The pre-run hook's failure, as `PluginUnits` spells one: wide text, a dash.
    const ON_CLAIM_FAULT: &str =
        "on_claim failed for acme/widgets#7: daemon.afk:9: @acme/kanban.move_to: no such list — 看板";

    #[test]
    fn a_failing_pre_run_hook_runs_no_attempt_and_gives_the_claim_back() {
        let (tracker, journal) = journal();
        let script = hooked(ScriptUnit::new("acme/widgets", 7), Some(ON_CLAIM_FAULT));
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker));
        let runner = ScriptRunner::proceeding();

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        let did_work = trigger.run_unit(&runner, &StopToken::new(), &unit, &me());

        assert!(!did_work, "a failed run takes the interval");
        assert!(runner.seen().is_empty(), "no attempt ran");
        assert_eq!(
            lock(&script.timeline).clone(),
            vec!["before_run issue-7-claim"],
            "no finish and no post-run hook"
        );
        assert!(script.finished().is_empty());
        // The default `release_unrun` asks the reaper's release, once, for the key.
        assert_eq!(lock(&script.reaped).clone(), vec!["acme/widgets#7"]);
        assert!(
            journal.in_flight("svc").is_empty(),
            "a landed release clears it"
        );
        let events = h.recorder.snapshot();
        let failed = format!("run_failed:svc:{ON_CLAIM_FAULT}");
        assert_eq!(
            events
                .iter()
                .filter(|e| e.starts_with("run_"))
                .collect::<Vec<_>>(),
            ["run_started:svc", failed.as_str()],
            "one failed run: {events:?}"
        );
        assert!(
            h.capture.saw(&format!("afkd: {ON_CLAIM_FAULT}")),
            "{:?}",
            h.capture.texts()
        );
        // The hook ran in the unit's context: its claim, its env, the runs root.
        let ctx = lock(&script.hook_contexts)[0].clone();
        assert_eq!(ctx.claim.as_deref(), Some("acme/widgets#7"));
        assert_eq!(ctx.scratch_dir, h.scratch_root);
        assert_eq!(ctx.extra_env["SCRIPT_TOKEN"], "PAT");
        assert_eq!(ctx.extra_env["SCRIPT_ISSUE_NUMBER"], "7");
        assert_eq!(ctx.post_run, None);
    }

    #[test]
    fn a_pre_run_release_that_does_not_land_is_held_and_reaped_next_beat() {
        let (tracker, journal) = journal();
        let script = hooked(ScriptUnit::new("acme/gadgets", 7), Some(ON_CLAIM_FAULT));
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker));

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        trigger.run_unit(&ScriptRunner::proceeding(), &StopToken::new(), &unit, &me());
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/gadgets#7".to_owned()],
            "an unreleased claim is held"
        );
        assert!(lock(&script.reaped).is_empty());

        lock(&script.releasable).push("acme/gadgets".into());
        trigger.reap_stale_claims(&me());
        assert_eq!(lock(&script.reaped).clone(), vec!["acme/gadgets#7"]);
        assert_eq!(journal.in_flight("svc"), [] as [String; 0]);
    }

    /// The facts of an attempt a stop cut while its run waited for a lane, as the evaluator
    /// words one.
    fn stopped_facts() -> RunFacts {
        RunFacts {
            stopped: true,
            ..RunFacts::of(Signal::Fault(
                "daemon.afk:7: stopped while waiting on queue heavy — 重い".into(),
            ))
        }
    }

    #[test]
    fn a_run_a_stop_cut_while_it_waited_gives_its_claim_back_and_counts_no_attempt() {
        let (tracker, journal) = journal();
        let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
        let h = Harness::with(
            Arc::clone(&script),
            &ScriptCfg {
                max_attempts: 3,
                ..ScriptCfg::default()
            },
        );
        let trigger = h.trigger.with_claim_journal(Some(tracker));
        let runner = FactsRunner::new([stopped_facts(), stopped_facts()]);

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        let did_work = trigger.run_unit(&runner, &StopToken::new(), &unit, &me());

        assert!(!did_work, "a stopped run takes the interval");
        assert_eq!(runner.attempts().len(), 1, "no second attempt");
        assert!(
            lock(&script.attempt_marks).is_empty(),
            "no attempt is counted failed"
        );
        assert!(
            lock(&script.fail_contexts).is_empty(),
            "no on_fail for a stopped run"
        );
        assert!(script.finished().is_empty(), "no terminal lifecycle");
        assert_eq!(
            lock(&script.timeline).clone(),
            vec!["before_run issue-7-claim"],
            "no finish and no post-run hook"
        );
        // The default `release_unrun` asks the reaper's release, once, for the key.
        assert_eq!(lock(&script.reaped).clone(), vec!["acme/widgets#7"]);
        assert!(
            journal.in_flight("svc").is_empty(),
            "a landed release clears the entry"
        );
        assert!(
            h.capture
                .saw("a stop cut the run of acme/widgets#7 while it waited"),
            "{:?}",
            h.capture.texts()
        );
    }

    #[test]
    fn a_stopped_runs_release_that_does_not_land_is_held_for_the_reaper() {
        let (tracker, journal) = journal();
        let script = hooked(ScriptUnit::new("acme/gadgets", 7), None);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker));
        let runner = FactsRunner::new([stopped_facts()]);

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        trigger.run_unit(&runner, &StopToken::new(), &unit, &me());
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/gadgets#7".to_owned()],
            "an unreleased claim is held abandoned"
        );
        assert!(lock(&script.reaped).is_empty());
        assert!(script.finished().is_empty());

        lock(&script.releasable).push("acme/gadgets".into());
        trigger.reap_stale_claims(&me());
        assert_eq!(lock(&script.reaped).clone(), vec!["acme/gadgets#7"]);
        assert_eq!(journal.in_flight("svc"), [] as [String; 0]);
    }

    #[test]
    fn the_post_run_hook_follows_finish_with_its_outcome_and_facts() {
        let facts = RunFacts {
            duration: Duration::from_millis(83_500),
            cost: 0.4251,
            turns: Some(9),
            run_id: Some("260708-094000-issue-7-1".into()),
            ..RunFacts::of(Signal::Proceed)
        };
        let fault = "daemon.afk:12: command failed: cargo test — 日本 (exit status 1)";
        let failed = RunFacts {
            turns: None,
            run_id: None,
            ..RunFacts::of(Signal::Fault(fault.into()))
        };
        let runners: [(Box<dyn StepsRunner + Sync>, UnitOutcome); 3] = [
            (
                Box::new(FactsRunner::new([facts.clone()])),
                UnitOutcome::Clean,
            ),
            (Box::new(MarkerRunner::new()), UnitOutcome::Park),
            (Box::new(FactsRunner::new([failed])), UnitOutcome::Failed),
        ];
        for (runner, outcome) in &runners {
            let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
            let h = Harness::new(Arc::clone(&script));
            let did_work = h.trigger.run_unit(
                runner.as_ref(),
                &StopToken::new(),
                &ScriptUnit::new("acme/widgets", 7),
                &me(),
            );
            assert_eq!(did_work, *outcome != UnitOutcome::Failed);
            let timeline = lock(&script.timeline).clone();
            assert_eq!(timeline[0], "before_run issue-7-claim");
            assert_eq!(
                timeline[timeline.len() - 2..],
                [
                    "finish".to_owned(),
                    format!("after_finish {outcome:?} issue-7-finish")
                ],
                "{timeline:?}"
            );
            assert_eq!(script.finished()[0].1, *outcome);
            let contexts = lock(&script.hook_contexts).clone();
            let ctx = contexts[1].clone();
            let deciding = &script.finished()[0].2;
            let ok = *outcome != UnitOutcome::Failed;
            assert_eq!(ctx.post_run, Some(deciding.post_run(ok)));
            let error = if ok { "" } else { fault };
            assert_eq!(
                ctx.post_run.as_ref().map(|p| (p.ok, p.error.as_str())),
                Some((ok, error))
            );
            assert_eq!(ctx.claim.as_deref(), Some("acme/widgets#7"));
            // Both hooks are passed the unit's item, as every attempt is.
            let item = Some(Payload::Item(Item::new("7", "acme/widgets#7")));
            assert_eq!((&contexts[0].payload, &ctx.payload), (&item, &item));
            let dir = deciding
                .run_id
                .as_ref()
                .map_or_else(|| h.scratch_root.clone(), |id| h.scratch_root.join(id));
            assert_eq!(ctx.scratch_dir, dir);
        }
    }

    #[test]
    fn a_failing_post_run_hook_changes_neither_the_verdict_nor_the_beat() {
        let run = |fault: Option<&str>| {
            let (tracker, journal) = journal();
            let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
            *lock(&script.finish_hook_fault) = fault.map(str::to_owned);
            let h = Harness::new(Arc::clone(&script));
            let trigger = h.trigger.with_claim_journal(Some(tracker));
            let unit = trigger
                .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
                .expect("no fatal claim verdict")
                .expect("claimed");
            let did_work =
                trigger.run_unit(&ScriptRunner::proceeding(), &StopToken::new(), &unit, &me());
            let run_events: Vec<String> = h
                .recorder
                .snapshot()
                .into_iter()
                .filter(|e| e.starts_with("run_"))
                .collect();
            (
                did_work,
                journal.in_flight("svc"),
                script.finished()[0].1,
                run_events,
                h.capture.texts(),
            )
        };
        let fault = "on_done failed for acme/widgets#7: @acme/kanban.comment: board is read-only";
        let (did_work, held, outcome, events, texts) = run(Some(fault));
        let (clean_work, clean_held, clean_outcome, clean_events, _) = run(None);
        assert_eq!(
            (did_work, held, outcome, events),
            (clean_work, clean_held, clean_outcome, clean_events)
        );
        assert!(did_work);
        assert_eq!(outcome, UnitOutcome::Clean);
        assert!(
            texts.iter().any(|t| t.contains(&format!("afkd: {fault}"))),
            "{texts:?}"
        );
    }

    /// A runner that flips the drive's stop as its attempt runs — [`StopToken::stop`]
    /// for a service stop landing mid-run, [`StopToken::wind_down`] for a drain — then
    /// ends with `outcome`, writing the park marker first when `park`.
    struct FlippingRunner {
        stop: StopToken,
        flip: fn(&StopToken),
        outcome: Signal,
        park: bool,
        seen: Mutex<Vec<PathBuf>>,
    }

    impl FlippingRunner {
        fn new(stop: &StopToken, flip: fn(&StopToken), outcome: Signal) -> Self {
            Self {
                stop: stop.clone(),
                flip,
                outcome,
                park: false,
                seen: Mutex::new(Vec::new()),
            }
        }
        fn parking(stop: &StopToken, flip: fn(&StopToken)) -> Self {
            Self {
                park: true,
                ..Self::new(stop, flip, Signal::Proceed)
            }
        }
        /// The scratch dir of each attempt, in call order.
        fn attempts(&self) -> Vec<PathBuf> {
            lock(&self.seen).clone()
        }
    }

    impl StepsRunner for FlippingRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            lock(&self.seen).push(base.scratch_dir.clone());
            (self.flip)(&self.stop);
            if self.park {
                std::fs::write(base.scratch_dir.join(PARK_MARKER), b"").unwrap();
            }
            self.outcome.clone()
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    /// The fault a cut attempt ends with, as the evaluator words one.
    const CUT: &str = "daemon.afk:117: stopped — 看板 card A8B5dQJy";

    /// **The spine half.** An attempt that fails while the service winds down —
    /// a drain or a service stop, or an abandon cutting it at its next statement — is the
    /// deciding one: its mark is posted, no other attempt starts, and the unit goes
    /// straight to `finish(Failed)` and its `on_fail`, with the one attempt it actually ran.
    #[test]
    fn a_failed_attempt_on_a_wound_down_service_starts_no_other() {
        for flip in [StopToken::wind_down, StopToken::stop] {
            let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
            let h = Harness::with(
                Arc::clone(&script),
                &ScriptCfg {
                    max_attempts: 3,
                    ..ScriptCfg::default()
                },
            );
            let stop = StopToken::new();
            let runner = FlippingRunner::new(&stop, flip, Signal::Fault(CUT.into()));

            let did_work =
                h.trigger
                    .run_unit(&runner, &stop, &ScriptUnit::new("acme/widgets", 7), &me());

            assert!(!did_work);
            assert_eq!(runner.attempts().len(), 1, "no second attempt");
            assert_eq!(run_dirs(&h.scratch_root).len(), 1, "one attempt dir");
            assert_eq!(lock(&script.attempt_marks).clone(), [(1, 3)]);
            let finished = script.finished();
            assert_eq!(finished.len(), 1);
            assert_eq!(finished[0].1, UnitOutcome::Failed);
            assert_eq!(finished[0].2.outcome, Signal::Fault(CUT.into()));
            assert_eq!(
                lock(&script.timeline).clone(),
                [
                    "before_run issue-7-claim",
                    "finish",
                    "after_finish Failed issue-7-finish"
                ]
            );
        }
    }

    /// **The graceful half.** `on_claim`, `on_done`, `on_park` and `on_fail` run
    /// under a live stop — neither wound down nor cancelled — whatever has happened to
    /// the service's: a stop landing mid-attempt for the post-run hooks, and a stop
    /// already flipped before the run for `on_claim`. So none of them faults `stopped`
    /// at its first statement.
    #[test]
    fn hooks_run_under_a_live_stop_whatever_the_service_stop() {
        let fault = Signal::Fault(CUT.into());
        for flip in [StopToken::stop, StopToken::wind_down] {
            let stop = StopToken::new();
            let runners: [(FlippingRunner, UnitOutcome); 3] = [
                (
                    FlippingRunner::new(&stop, flip, Signal::Proceed),
                    UnitOutcome::Clean,
                ),
                (FlippingRunner::parking(&stop, flip), UnitOutcome::Park),
                (
                    FlippingRunner::new(&stop, flip, fault.clone()),
                    UnitOutcome::Failed,
                ),
            ];
            for (runner, outcome) in &runners {
                let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
                let h = Harness::new(Arc::clone(&script));
                let stop = runner.stop.clone();
                h.trigger
                    .run_unit(runner, &stop, &ScriptUnit::new("acme/widgets", 7), &me());

                assert!(stop.is_stopped(), "the attempt flipped the drive's stop");
                assert_eq!(script.finished()[0].1, *outcome);
                let contexts = lock(&script.hook_contexts).clone();
                assert_eq!(contexts.len(), 2, "on_claim and the post-run hook");
                for ctx in &contexts {
                    assert!(
                        !ctx.stop.is_stopped() && !ctx.stop.is_cancelled(),
                        "{outcome:?}: a hook ran under {:?}",
                        ctx.stop
                    );
                }
            }
            // `on_claim` after a claim the stop did not prevent.
            let script = hooked(ScriptUnit::new("acme/widgets", 7), None);
            let h = Harness::new(Arc::clone(&script));
            let stop = StopToken::new();
            flip(&stop);
            h.trigger.run_unit(
                &ScriptRunner::proceeding(),
                &stop,
                &ScriptUnit::new("acme/widgets", 7),
                &me(),
            );
            let on_claim = lock(&script.hook_contexts)[0].clone();
            assert_eq!(on_claim.run_token.to_string(), "issue-7-claim");
            assert!(!on_claim.stop.is_stopped() && !on_claim.stop.is_cancelled());
        }
    }

    #[test]
    fn a_panicking_unit_abandons_its_claim() {
        // A panic can land anywhere in the unit body — including *before* `finish` ran,
        // so the unit's terminal state may never have reached the remote. The verdict
        // `run_unit` carries out of the unwind starts owing the lifecycle precisely for this
        // case, so the entry is held (abandoned, hence reapable by this process) rather
        // than cleared: the reap that follows performs the recovery.
        let (tracker, journal) = journal();
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker));

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        trigger.run_unit(
            &ScriptRunner::panicking("boom in the unit body"),
            &StopToken::new(),
            &unit,
            &me(),
        );

        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/widgets#7".to_owned()],
            "a panic before `finish` is an undelivered lifecycle, not a clean end",
        );
        assert!(
            h.capture
                .saw("could not deliver the terminal lifecycle for acme/widgets#7"),
            "{:?}",
            h.capture.texts()
        );

        // And the entry is one THIS process's reaper acts on, without a restart.
        trigger.reap_stale_claims(&me());
        assert_eq!(lock(&h.script.reaped).clone(), vec!["acme/widgets#7"]);
        assert_eq!(journal.in_flight("svc"), [] as [String; 0]);
    }

    #[test]
    fn an_undelivered_finish_abandons_and_the_second_one_releases() {
        // The §4 gate, proven once for every plugin trigger. A units half whose
        // terminal lifecycle never reaches the remote gets ONE retry: the first verdict
        // abandons the key (so the reap replays it), the second releases it with a
        // give-up line — otherwise the recovery, which makes the unit eligible again, would
        // re-claim the unit and re-run the whole agent every poll, forever.
        let (tracker, journal) = journal();
        let script = Script::shared();
        script.undelivered.store(true, Ordering::SeqCst);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker.clone()));
        let unit = ScriptUnit::new("acme/widgets", 7);

        tracker.claim("acme/widgets#7");
        trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/widgets#7".to_owned()],
            "the first undelivered verdict holds the claim",
        );

        // The same unit again — a fresh claim after the recovery returned it.
        tracker.claim("acme/widgets#7");
        trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );
        assert!(
            journal.in_flight("svc").is_empty(),
            "the second verdict releases rather than abandoning again",
        );

        let texts = h.capture.texts();
        assert!(
            h.capture
                .saw("could not deliver the terminal lifecycle for acme/widgets#7"),
            "{texts:?}"
        );
        assert!(
            h.capture.saw(
                "the terminal lifecycle for acme/widgets#7 failed twice; \
                 leaving the claim in place for a human"
            ),
            "{texts:?}"
        );
    }

    #[test]
    fn a_delivered_finish_clears_the_undelivered_strike() {
        // The strike counts per episode: a failure the reaper recovered, then a delivered
        // finish, leaves the next failure a first one, held for its retry.
        let (tracker, journal) = journal();
        let script = Script::shared();
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker.clone()));
        let unit = ScriptUnit::new("acme/widgets", 7);
        let run = |undelivered: bool| {
            script.undelivered.store(undelivered, Ordering::SeqCst);
            tracker.claim("acme/widgets#7");
            trigger.run_unit(
                &ScriptRunner::new([Signal::Proceed]),
                &StopToken::new(),
                &unit,
                &me(),
            );
        };

        run(true);
        assert_eq!(journal.in_flight("svc"), vec!["acme/widgets#7".to_owned()]);
        trigger.reap_stale_claims(&me());
        assert_eq!(journal.in_flight("svc"), [] as [String; 0], "reaped");

        run(false);
        assert_eq!(
            journal.in_flight("svc"),
            [] as [String; 0],
            "a delivered finish clears the entry"
        );

        run(true);
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/widgets#7".to_owned()],
            "a first failure since the last delivery holds the claim for a retry"
        );
        assert!(!h.capture.saw("failed twice"), "{:?}", h.capture.texts());
    }

    #[test]
    fn a_failed_unrun_release_says_what_failed() {
        let (tracker, journal) = journal();
        let script = hooked(ScriptUnit::new("acme/widgets", 7), Some(ON_CLAIM_FAULT));
        lock(&script.releasable).clear();
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_claim_journal(Some(tracker.clone()));

        let unit = trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        trigger.run_unit(&ScriptRunner::proceeding(), &StopToken::new(), &unit, &me());
        assert_eq!(
            journal.in_flight("svc"),
            vec!["acme/widgets#7".to_owned()],
            "the first failed give-back holds the claim"
        );
        assert!(
            h.capture.saw(
                "afkd: could not give back the unrun claim on acme/widgets#7; \
                 holding the claim for the next poll"
            ),
            "{:?}",
            h.capture.texts()
        );
        assert!(
            !h.capture.saw("terminal lifecycle"),
            "no lifecycle ran: {:?}",
            h.capture.texts()
        );

        tracker.claim("acme/widgets#7");
        trigger.run_unit(&ScriptRunner::proceeding(), &StopToken::new(), &unit, &me());
        assert_eq!(
            journal.in_flight("svc"),
            [] as [String; 0],
            "the second failed give-back releases"
        );
        assert!(
            h.capture.saw(
                "afkd: could not give back the unrun claim on acme/widgets#7, its second \
                 undelivered verdict; leaving the claim in place for a human"
            ),
            "{:?}",
            h.capture.texts()
        );
    }

    /// The panic path is caught and diagnosed, and still tears the watch down —
    /// through the guard's `Drop`, the only teardown that runs — asking the upstream
    /// nothing on the way.
    #[test]
    fn a_panicking_unit_is_caught_and_diagnosed() {
        let h = Harness::with(Script::shared(), &watching(1));
        let runner = ScriptRunner::panicking("boom in the unit body");

        let did_work = h.trigger.run_unit(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            &me(),
        );

        assert!(!did_work, "a caught panic is not work");
        assert!(
            runner.recovering_at_run(),
            "the unit body runs inside a RecoveryScope so the panic hook stands down"
        );
        assert!(h.capture.saw("panicked"), "{:?}", h.capture.texts());
        assert_eq!(h.script.sweeps(), 0, "a panicking attempt sweeps nothing");
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
        assert!(!h
            .recorder
            .snapshot()
            .iter()
            .any(|e| e.starts_with("run_failed")));
    }

    #[test]
    fn the_reaper_releases_in_flight_keys_drops_unparseable_ones_and_retries_the_rest() {
        // All three arms in one pass: a key the double can release (cleared + logged), a
        // key with no `#number` half (dropped unreleased — nothing to release), and a key
        // whose location the double cannot reconstruct (LEFT in the journal to retry).
        let (tracker, journal) = journal();
        tracker.claim("acme/widgets#7");
        tracker.claim("not-a-key");
        tracker.claim("other/repo#9");
        let h = Harness::new(Script::shared());
        let trigger = h.trigger.with_claim_journal(Some(tracker));

        trigger.reap_stale_claims(&me());

        assert_eq!(
            lock(&h.script.reaped).clone(),
            vec!["acme/widgets#7".to_owned()],
            "only the reconstructable key is released on the remote"
        );
        assert_eq!(
            journal.in_flight("svc"),
            vec!["other/repo#9".to_owned()],
            "the declined release stays to retry; the unparseable key is dropped"
        );
        assert!(h.capture.saw("released a stale claim on acme/widgets#7"));
    }

    // --- The attempt's scratch dir + run context ---

    #[test]
    fn an_attempt_writes_the_whole_scratch_layout_under_the_grammar_name() {
        // ADR-0050 §3/§5: an attempt mints `<yymmdd>-<hhmmss>-<kind>-<id>-<attempt>` as
        // its scratch dir, writes every layout entry into it — including one under a
        // sub-location the spine has to create — and holds the attempt's `run.log`
        // INSIDE it (never a sibling).
        let h = Harness::new(Script::shared());
        let tee = Arc::new(RunFileTee::new(
            Arc::new(EpochLogClock),
            RecordingSink::shared(),
        ));
        let trigger = h
            .trigger
            .with_naming_clock(Arc::new(FixedClock))
            .with_run_log(Some(Arc::clone(&tee)));
        let unit = ScriptUnit::new("acme/widgets", 7);
        let runner = ScriptRunner::new([Signal::Proceed]);

        trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );

        let dir = h.scratch_root.join("260708-094000-issue-7-1");
        assert!(dir.is_dir(), "the grammar-named scratch dir exists");
        assert_eq!(runner.seen()[0].scratch_dir, dir);
        // The brief lands under the untrusted-text frame, carrying the double's own
        // source line, and its body verbatim — multi-line, wide CJK and emoji intact.
        assert_eq!(
            std::fs::read_to_string(dir.join(TASK_FILE)).unwrap(),
            brief::framed(
                "scriptunits",
                "issue",
                "acme/widgets#7",
                "修复 #7: the retry storm 🚨\n\n\
                 The client retries forever once the token expires.\n\n    max_backoff = 30\n"
            )
        );
        // The nested entry minted its own sub-location.
        assert_eq!(
            std::fs::read_to_string(dir.join(NESTED_DIR).join(NESTED_FILE)).unwrap(),
            "7"
        );
        assert!(
            dir.join(RUN_LOG_FILE).is_file(),
            "`run.log` sits inside the run dir"
        );
        assert!(!h.scratch_root.join("260708-094000-issue-7-1.log").exists());
    }

    #[test]
    fn a_brief_handed_over_by_path_is_framed_and_the_files_beside_it_arrive_byte_for_byte() {
        // The brief is the `task/` folder: a README copied in is framed like inline text,
        // and a binary beside it, which is no UTF-8 at all, is copied untouched.
        let src = TempDir::new().unwrap();
        let readme = src.path().join("README.md");
        let body = "修复 #7: see ![the mockup](mockup.bin) 🚨\n";
        std::fs::write(&readme, body).unwrap();
        let binary = src.path().join("mockup.bin");
        let bytes: Vec<u8> = (0..=255u8).chain([0xc3, 0x28, 0x00, 0xff]).collect();
        assert!(std::str::from_utf8(&bytes).is_err());
        std::fs::write(&binary, &bytes).unwrap();
        let h = Harness::new(Script::shared());
        let trigger = h.trigger.with_naming_clock(Arc::new(FixedClock));
        let mut unit = ScriptUnit::new("acme/widgets", 7);
        unit.copies = vec![
            (PathBuf::from(TASK_FILE), readme),
            (Path::new(crate::TASK_DIR).join("mockup.bin"), binary),
        ];

        trigger.run_one_attempt(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );

        let dir = h.scratch_root.join("260708-094000-issue-7-1");
        assert_eq!(
            std::fs::read_to_string(dir.join(TASK_FILE)).unwrap(),
            brief::framed("scriptunits", "issue", "acme/widgets#7", body)
        );
        assert_eq!(
            std::fs::read(dir.join(crate::TASK_DIR).join("mockup.bin")).unwrap(),
            bytes
        );
        assert!(!h.capture.saw("could not prepare scratch"));
    }

    #[test]
    fn a_scratch_prep_failure_names_the_units_halfs_own_word() {
        // The one diagnostic that names the units half: it crosses as data (`VENDOR`), so a
        // failure in the spine still reads in the operator's vocabulary. Here the
        // scratch root is a *file*, so minting the run dir under it cannot succeed.
        let tmp = TempDir::new().unwrap();
        let blocked = tmp.path().join("not-a-dir");
        std::fs::write(&blocked, b"").unwrap();
        let capture = RecordingSink::shared();
        let trigger = UnitTrigger::<ScriptUnits>::new(
            Script::shared(),
            &ScriptCfg::default(),
            tmp.path().join("work"),
            &blocked,
        )
        .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>);

        trigger.run_one_attempt(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            1,
            &ClaimMemory::default(),
        );

        assert!(
            capture.saw("afkd: scriptunits could not prepare scratch for acme/widgets#7:"),
            "{:?}",
            capture.texts()
        );
    }

    #[test]
    fn the_context_carries_creds_plus_unit_env_the_claim_and_the_stop() {
        let h = Harness::new(Script::shared());
        let runner = ScriptRunner::new([Signal::Proceed]);
        let stop = StopToken::new();

        h.trigger.run_one_attempt(
            &runner,
            &stop,
            &ScriptUnit::new("acme/widgets", 7),
            1,
            &ClaimMemory::default(),
        );

        let base = &runner.seen()[0];
        // The creds map and the per-unit keys are merged, neither losing the other.
        assert_eq!(
            base.extra_env.get("SCRIPT_TOKEN").map(String::as_str),
            Some("PAT")
        );
        assert_eq!(
            base.extra_env.get("SCRIPT_REPO").map(String::as_str),
            Some("acme/widgets")
        );
        assert_eq!(
            base.extra_env
                .get("SCRIPT_ISSUE_NUMBER")
                .map(String::as_str),
            Some("7")
        );
        // The pre-run claim (ADR-0067) is the stable `unit_key`.
        assert_eq!(base.claim.as_deref(), Some("acme/widgets#7"));
        assert_eq!(base.working_dir, h.tmp.path().join("work"));
        // The run's stop token is this drive's, so a shutdown reaches the attempt.
        stop.stop();
        assert!(
            base.stop.is_stopped(),
            "the attempt's context carries THIS drive's stop token"
        );
    }

    // --- The two swallow paths ---

    #[test]
    fn an_unresolved_identity_never_polls() {
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        script.no_identity.store(true, Ordering::SeqCst);
        let h = Harness::new(Arc::clone(&script));
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger.drive(
            &runner,
            &FakeClock::interrupting([Tick::Elapsed]),
            &StopToken::new(),
        );

        assert!(runner.seen().is_empty(), "no identity ⇒ no poll ⇒ no run");
        assert!(
            lock(&script.queue).len() == 1,
            "the eligible unit was never claimed"
        );
        assert!(h.capture.saw("current user: 401 unauthorized"));
    }

    // --- The drive loop: forced run + the cadence contract ---

    #[test]
    fn a_transient_claim_error_keeps_polling_but_a_fatal_ends_the_drive() {
        // The distinction the spine exists to draw, both legs over the SAME tick script so
        // the contrast is asserted rather than assumed: a flaky network must never take a
        // service down, but an upstream that has answered *definitely* must not be polled
        // forever behind a healthy-looking card.
        let reason = "label “afkd/claimed” cannot be created on acme/widgets: 403 forbidden";
        let ticks = || FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);

        // (a) transient: swallowed into the service's
        // diagnostics with its stage, retried on the next beat, and the drive still drains.
        let script = Script::shared();
        script.poll_error.store(true, Ordering::SeqCst);
        let h = Harness::new(Arc::clone(&script));
        let outcome = h
            .trigger
            .drive(&ScriptRunner::new([]), &ticks(), &StopToken::new());
        assert_eq!(outcome, DriveOutcome::Drained, "a 502 is not a crash");
        assert_eq!(
            lock(&script.polls).len(),
            2,
            "every scripted beat still reached the upstream"
        );
        assert!(
            h.capture.saw("afkd: list issues: 502 bad gateway"),
            "the transient error is logged with its stage: {:?}",
            h.capture.texts()
        );
        assert!(h.recorder.saw("service_error:svc:"), "{:?}", h.events());

        // (b) fatal — the same script, one beat: the verdict ends the drive and travels out
        // verbatim for the supervisor to crash the service with.
        let script = Script::shared();
        *lock(&script.claim_fatal) = Some(reason.to_owned());
        let h = Harness::new(Arc::clone(&script));
        let outcome = h
            .trigger
            .drive(&ScriptRunner::new([]), &ticks(), &StopToken::new());
        assert_eq!(outcome, DriveOutcome::Faulted(reason.to_owned()));
        assert_eq!(
            lock(&script.polls).len(),
            1,
            "the fatal verdict ended the drive on its own beat"
        );
        // And it is announced ONCE, by the supervisor: the spine neither logs it to the
        // service sink nor raises the transient `service_error` signal next to it.
        assert_eq!(h.capture.texts(), Vec::<String>::new());
        assert!(!h.recorder.saw("service_error:svc:"), "{:?}", h.events());
    }

    #[test]
    fn a_forced_run_polls_immediately() {
        // An operator `[t]` forces an immediate poll: a `RunNow` beat claims and runs an
        // eligible unit exactly as an `Elapsed` beat would. A pre-`run_now()` turns the
        // first `Interrupted` tick into a forced poll, then the stop drains.
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(script);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger.run_now();
        h.trigger
            .drive(&runner, &FakeClock::interrupting([]), &StopToken::new());

        assert_eq!(runner.seen().len(), 1, "a forced run polls and runs a unit");
    }

    /// Drives one beat over `runner` and reports the waits the clock recorded: the first
    /// is the arm-time zero (a poller checks the moment it arms), the second is what the
    /// beat's disposition asked for.
    fn cadence(script: Arc<Script>, runner: &(dyn StepsRunner + Sync)) -> Vec<Duration> {
        let h = Harness::new(script);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
        h.trigger.drive(runner, &clock, &StopToken::new());
        clock.waits()
    }

    #[test]
    fn each_beat_takes_its_cadence() {
        // A poller checks at once on arming, so the first wait is zero; the second is
        // what the beat's disposition asked for. A clean run, and a park — which DID run
        // a unit and is not immediately re-claimable, so it cannot hot-loop — re-poll at
        // once. An exhausted unit typically stays re-claimable, so re-polling on failure
        // would hot-loop the upstream: it takes the interval, as an empty queue does.
        let clean = ScriptRunner::new([Signal::Proceed]);
        let park = MarkerRunner::new();
        let failed = ScriptRunner::new([Signal::Fault("cargo test: 3 failed".into())]);
        let idle = ScriptRunner::new([Signal::Proceed]);
        let interval = Duration::from_secs(180);
        let cases: [(&str, bool, &(dyn StepsRunner + Sync), Duration); 4] = [
            ("clean", true, &clean, Duration::ZERO),
            ("park", true, &park, Duration::ZERO),
            ("failed", true, &failed, interval),
            ("idle", false, &idle, interval),
        ];
        for (label, queued, runner, then) in cases {
            let script = Script::shared();
            if queued {
                script.queue([ScriptUnit::new("acme/widgets", 7)]);
            }
            assert_eq!(
                cadence(script, runner),
                vec![Duration::ZERO, then],
                "{label}"
            );
        }
    }

    // --- The queue lane ---
    //
    // A beat claims a unit REMOTELY before it reaches the runner, so the lane has
    // to cover the whole beat, not just the run. These drive the real
    // `QueuedRunner { ReportingRunner { … } }` stack wherever the claim is about the two
    // layers meeting, rather than a hand-rolled one.

    /// A fresh shared poll witness for two contending scripts.
    fn poll_log() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    /// Recorded events with the [`ScriptUnits`] double's own claim narration dropped: it
    /// goes out through `diagnose` (so it lands as `service_error:…`) between the poll and
    /// the run, and a lane-ordering assertion is about the beat's edges and the run's.
    fn lane_edges(events: Vec<String>) -> Vec<String> {
        events
            .into_iter()
            .filter(|e| !e.starts_with("service_error:"))
            .collect()
    }

    /// Spins (in small sips) until `cond` holds, up to a generous deadline; `true` if it
    /// held, `false` once the deadline passed.
    ///
    /// The **non-panicking** half of [`wait_until`], for a wait inside a `thread::scope`
    /// whose spawned beat may itself be the wedged party: `thread::scope` joins its
    /// threads while unwinding, so a panic raised here would hang in that join rather
    /// than fail. Such a caller unwedges the beat (flips its stop) and asserts on the
    /// returned flag *after* the scope, where a panic is safe.
    fn settled(cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }

    /// [`settled`], panicking past the deadline. Only for a wait whose scoped beats are
    /// parked on the **test's own lane guard**, which is a closure local, so unwinding
    /// releases it before the join and the panic lands. `what` names what was expected to
    /// happen, so a beat that sails past the lane instead of parking on it reads as that
    /// rather than as a bare timeout.
    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        assert!(settled(cond), "never happened: {what}");
    }

    /// The real wired run stack a supervised queued service runs through:
    /// `QueuedRunner { ReportingRunner { inner } }`, in `build_retained`'s exact order.
    /// The reporter is the one authoritative run span and it is the **innermost** layer,
    /// so the lane decorator's wait sits outside the bracket entirely — which is why a
    /// pre-poll wait, taken a level above both, cannot land inside it either.
    fn production_stack(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        slot: &Arc<QueueSlot>,
    ) -> QueuedRunner {
        production_stack_with(inner, slot, RecordingReporter::shared().handle("svc"))
    }

    /// [`production_stack`] over a caller-supplied handle, for a test whose subject is
    /// the **order** of the beat's own edges against the run's: the default builds a
    /// throwaway recorder, so a `Harness`'s `events()` would not see the run at all.
    fn production_stack_with(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        slot: &Arc<QueueSlot>,
        report: ReportHandle,
    ) -> QueuedRunner {
        QueuedRunner::new(
            Arc::new(ReportingRunner::new(
                inner,
                report.clone(),
                RecordingSink::shared() as Arc<dyn LogSink>,
                ControlHandle::noop(),
                "svc".to_owned(),
                None,
                TraceHandle::noop(),
                false,
            )),
            Lane::from(Arc::clone(slot)),
            report,
        )
    }

    #[test]
    fn a_high_beat_takes_the_lane_ahead_of_an_earlier_low_one() {
        // The level reaches the **pre-poll** acquire, which is the one that matters
        // for a poller — it is where the claim decision is made, above the runner. A
        // `low` beat parks first and a `high` one joins behind it; on release the shared
        // poll witness reads `high` first, so the hotfix service is served ahead of the
        // reindexing one however late it came due. A third trigger on **no** lane polls
        // immediately, while the lane is still held, and so is unaffected by any of it.
        let slot = QueueSlot::new("ops.媒体-heavy");
        let polls = poll_log();
        let low = Script::tagged("low", &polls);
        low.queue([ScriptUnit::new("acme/widgets", 7)]);
        let high = Script::tagged("high", &polls);
        high.queue([ScriptUnit::new("acme/gadgets", 9)]);
        let free = Script::tagged("free", &polls);
        free.queue([ScriptUnit::new("acme/sprockets", 11)]);
        let h_low = Harness::new(Arc::clone(&low));
        let h_high = Harness::new(Arc::clone(&high));
        let h_free = Harness::new(Arc::clone(&free));
        let t_low = h_low.trigger.with_queue(Some(Lane::new(
            Arc::clone(&slot),
            "low",
            Place::new(QueuePriority::Low, NonZeroU32::MIN),
        )));
        let t_high = h_high.trigger.with_queue(Some(Lane::new(
            Arc::clone(&slot),
            "high",
            Place::new(QueuePriority::High, NonZeroU32::MIN),
        )));
        let t_free = h_free.trigger.with_queue(None);
        let runner_low = ScriptRunner::new([Signal::Proceed]);
        let runner_high = ScriptRunner::new([Signal::Proceed]);
        let runner_free = ScriptRunner::new([Signal::Proceed]);

        thread::scope(|scope| {
            // The lane guard is a closure local: an assertion that unwinds below releases
            // it before `thread::scope` joins, so the parked waiters finish their beats
            // and the panic lands instead of hanging in the join.
            let held = slot.hold();
            scope.spawn(|| {
                t_low.drive(
                    &runner_low,
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
            });
            wait_until("the low beat parks on the held lane", || {
                slot.waiting() == 1
            });
            scope.spawn(|| {
                t_high.drive(
                    &runner_high,
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
            });
            wait_until("the high beat joins the line behind it", || {
                slot.waiting() == 2
            });

            // The unqueued trigger is not in the line at all and runs its unit to
            // completion while the lane is still held.
            t_free.drive(
                &runner_free,
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            );
            assert_eq!(
                lock(&polls).clone(),
                vec!["free".to_owned()],
                "a queued beat polled its units half, or the unqueued one did not"
            );
            assert_eq!(slot.waiting(), 2, "the unqueued beat took a ticket");
            drop(held);
        });

        assert_eq!(
            lock(&polls).clone(),
            vec!["free".to_owned(), "high".to_owned(), "low".to_owned()],
            "the lane goes to the high beat first, however late it arrived"
        );
        for script in [&low, &high, &free] {
            assert_eq!(script.finished().len(), 1);
            assert_eq!(script.finished()[0].1, UnitOutcome::Clean);
        }
    }

    #[test]
    fn a_working_beats_immediate_repoll_queues_behind_a_waiting_lane_mate() {
        // A beat that ran a unit re-polls IMMEDIATELY (`drive_poll_loop` collapses the
        // next wait to ZERO), so a service draining a backlog beats through the loop with
        // no interval between. That re-poll must go to the BACK of the lane, or one busy
        // service holds `queue` for the whole length of its backlog and every lane-mate
        // starves. `a` has two units, so its first beat works and re-polls while `b` is
        // already ticketed; the shared witness then reads b's poll BETWEEN a's two.
        let slot = QueueSlot::new("heavy");
        let polls = poll_log();
        let a = Script::tagged("a", &polls);
        a.queue([
            ScriptUnit::new("acme/widgets", 7),
            ScriptUnit::new("acme/widgets", 8),
        ]);
        let b = Script::tagged("b", &polls);
        b.queue([ScriptUnit::new("acme/gadgets", 9)]);
        let ha = Harness::new(Arc::clone(&a));
        let hb = Harness::new(Arc::clone(&b));
        let ta = ha.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let tb = hb.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let runner_a = ScriptRunner::proceeding();
        let runner_b = ScriptRunner::proceeding();

        thread::scope(|scope| {
            // Closure-local guard, as above: unwinding releases the lane before the join.
            let held = slot.hold();
            // Two `Elapsed`: the first beat, then the beat the ZERO re-poll asks for. The
            // third wait finds the script dry and `interrupting` ends the drive.
            scope.spawn(|| {
                ta.drive(
                    &runner_a,
                    &FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]),
                    &StopToken::new(),
                )
            });
            wait_until("a parks on the held lane", || slot.waiting() == 1);
            scope.spawn(|| {
                tb.drive(
                    &runner_b,
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
            });
            wait_until("b joins the line behind a", || slot.waiting() == 2);
            drop(held);
        });

        assert_eq!(
            lock(&polls).clone(),
            vec!["a".to_owned(), "b".to_owned(), "a".to_owned()],
            "the re-poll jumped the line instead of re-queueing behind the waiter"
        );
        assert_eq!(a.finished().len(), 2, "a drained both its units");
        assert_eq!(b.finished().len(), 1, "b ran its unit once");
    }

    #[test]
    fn a_stop_during_the_lane_wait_claims_nothing_and_finishes_nothing() {
        // A `stop` that lands while a queued plugin-trigger service waits for the lane must end
        // the beat with NOTHING claimed and no terminal lifecycle dispatched. Without the
        // lane above the poll the beat has already claimed by then, the wait aborts
        // inside `QueuedRunner` as `RunFacts::none()` ⇒ `Clean`, and `finish` runs the
        // `on_done` arm — a unit marked done and commented "landed in 0s" that was never
        // worked.
        let slot = QueueSlot::new("heavy");
        let polls = poll_log();
        let script = Script::tagged("waiter", &polls);
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = production_stack(Arc::clone(&inner) as Arc<_>, &slot);
        let stop = StopToken::new();

        // The lane stays held across the join, so it is the *stop* that ends the beat
        // and not the release. The wait therefore cannot panic inside the scope — the
        // beat it would leave parked is the one the join waits on — so the miss is
        // carried out and asserted below; the stop is flipped either way and unwedges it.
        let held = slot.hold();
        let mut parked = false;
        thread::scope(|scope| {
            scope
                .spawn(|| trigger.drive(&runner, &FakeClock::interrupting([Tick::Elapsed]), &stop));
            parked = settled(|| slot.waiting() == 1);
            stop.stop();
        });
        drop(held);

        assert!(
            parked,
            "never happened: the beat parks on the held lane before polling"
        );
        assert!(
            script.finished().is_empty(),
            "the beat dispatched a terminal lifecycle — an `on_done`/`on_fail` for a unit \
             that never ran: {:?}",
            script.finished()
        );
        assert!(
            lock(&polls).is_empty(),
            "the stopped beat polled its units half"
        );
        assert_eq!(lock(&script.queue).len(), 1, "the unit was claimed");
        assert_eq!(inner.runs(), 0, "a run reached the inner runner");
        // The wait was announced, and the stop-cut wait gets NO close: the drain's own
        // `stopping`/`stopped` edges settle the card. In particular the beat never opens
        // its check window — it took no lane and will touch no upstream, so a `checking:svc`
        // here would be a window nothing could honestly close.
        assert_eq!(
            h.recorder.snapshot(),
            vec!["queued_to_poll:svc:heavy".to_owned()],
            "a stop-cut wait announced something other than the wait itself"
        );
    }

    // --- A reload's restart and the beat in flight ---

    /// The wired run stack with the arm's in-flight `latch` shared into it, as
    /// `build_retained` shares the retained spec's: the beat's hold reaches the latch through
    /// the lane decorator.
    fn latched_stack(
        inner: Arc<dyn StepsRunner + Send + Sync>,
        slot: &Arc<QueueSlot>,
        latch: &Arc<InFlight>,
    ) -> QueuedRunner {
        let report = RecordingReporter::shared().handle("svc");
        QueuedRunner::new(
            Arc::new(
                ReportingRunner::new(
                    inner,
                    report.clone(),
                    RecordingSink::shared() as Arc<dyn LogSink>,
                    ControlHandle::noop(),
                    "svc".to_owned(),
                    None,
                    TraceHandle::noop(),
                    false,
                )
                .with_in_flight(Arc::clone(latch)),
            ),
            Lane::from(Arc::clone(slot)),
            report,
        )
    }

    /// A reporter that writes the latch's deferred `service_stopping` into the script's
    /// timeline, so the wind reads in order against the attempts and `finish`.
    struct TimelineReporter {
        script: Arc<Script>,
    }

    impl Reporter for TimelineReporter {
        fn service_armed(&self, _service: &str) {}
        fn service_paused(&self, _service: &str, _paused: bool) {}
        fn service_stopping(&self, _service: &str) {
            lock(&self.script.timeline).push("stopping".into());
        }
        fn run_started(&self, _service: &str) {}
        fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
        fn run_ok(&self, _service: &str, _elapsed: Duration) {}
        fn run_failed(&self, _service: &str, _reason: &str, _elapsed: Duration) {}
        fn agent_finished(
            &self,
            _service: &str,
            _turns: Option<u32>,
            _tokens: Option<u64>,
            _cost: Option<f64>,
        ) {
        }
        fn service_error(&self, _service: &str, _reason: &str) {}
        fn service_crashed(&self, _service: &str, _reason: &str) {}
    }

    /// A runner whose first attempt is where a reload's restart lands: it retires the arm
    /// on the drive's `stop`, then every attempt writes whether its own stop is wound into
    /// the timeline and faults, so the unit spends all its attempts.
    struct RetiringRunner {
        script: Arc<Script>,
        latch: Arc<InFlight>,
        stop: StopToken,
        /// What the retire answered, once the first attempt has made it.
        retired: Mutex<Option<Retire>>,
    }

    impl StepsRunner for RetiringRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            let mut retired = lock(&self.retired);
            if retired.is_none() {
                *retired = Some(self.latch.retire(&self.stop));
            }
            drop(retired);
            let level = if base.stop.is_stopped() {
                "wound"
            } else {
                "live"
            };
            let mut timeline = lock(&self.script.timeline);
            let n = timeline.len() + 1;
            timeline.push(format!("attempt {n} {level}"));
            Signal::Fault("cargo test: 1 failed".into())
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    #[test]
    fn a_restart_during_a_claimed_unit_waits_through_every_attempt_and_the_finish() {
        // A reload lands while the unit's first attempt runs. The beat holds the arm from the
        // claim on, so the restart waits: the second attempt still runs live, `finish` gives
        // the unit its verdict, and only the beat's end winds the drive's stop.
        let slot = QueueSlot::new("heavy");
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::with(
            Arc::clone(&script),
            &ScriptCfg {
                max_attempts: 2,
                ..ScriptCfg::default()
            },
        );
        let trigger = h.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let latch = Arc::new(InFlight::new(ReportHandle::new(
            Arc::new(TimelineReporter {
                script: Arc::clone(&script),
            }) as Arc<dyn Reporter>,
            "svc",
        )));
        let stop = StopToken::new();
        let inner = Arc::new(RetiringRunner {
            script: Arc::clone(&script),
            latch: Arc::clone(&latch),
            stop: stop.clone(),
            retired: Mutex::new(None),
        });
        let runner = latched_stack(Arc::clone(&inner) as Arc<_>, &slot, &latch);

        trigger.drive(&runner, &FakeClock::interrupting([Tick::Elapsed]), &stop);

        assert_eq!(
            *lock(&inner.retired),
            Some(Retire::AfterRun),
            "the claimed unit holds the arm"
        );
        assert_eq!(
            lock(&script.timeline).clone(),
            vec![
                "attempt 1 live".to_owned(),
                "attempt 2 live".to_owned(),
                "finish".to_owned(),
                "stopping".to_owned(),
            ],
            "every attempt and the finish ran before the restart wound the stop"
        );
        assert!(stop.is_stopped(), "the beat's end wound the drive's stop");
        assert!(!stop.is_cancelled(), "wound down, never cancelled");
        let finished = script.finished();
        assert_eq!(finished.len(), 1, "the unit got its verdict");
        assert_eq!(finished[0].1, UnitOutcome::Failed);
    }

    #[test]
    fn a_restart_while_the_beat_waits_at_a_held_lane_winds_at_once_and_never_polls() {
        // The beat waiting for the lane has claimed nothing, so it holds nothing: the
        // restart winds the drive's stop at once, the wait gives up, and nothing is polled.
        let slot = QueueSlot::new("heavy");
        let polls = poll_log();
        let script = Script::tagged("waiter", &polls);
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let latch = Arc::new(InFlight::new(ReportHandle::noop()));
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = latched_stack(Arc::clone(&inner) as Arc<_>, &slot, &latch);
        let stop = StopToken::new();

        let held = slot.hold();
        let mut parked = false;
        let mut retired = None;
        let mut ended = false;
        thread::scope(|scope| {
            let beat = scope.spawn(|| {
                trigger.drive(&runner, &FakeClock::interrupting([Tick::Elapsed]), &stop);
            });
            parked = settled(|| slot.waiting() == 1);
            retired = Some(latch.retire(&stop));
            ended = settled(|| beat.is_finished());
            // Unwedges a beat the retire failed to wind, so the scope joins and the
            // assertions below say what went wrong.
            stop.stop();
        });
        drop(held);

        assert!(parked, "never happened: the beat parks on the held lane");
        assert_eq!(
            retired,
            Some(Retire::Now),
            "a beat at the door holds nothing"
        );
        assert!(ended, "the wound stop did not end the lane wait");
        assert!(lock(&polls).is_empty(), "the beat polled its units half");
        assert!(script.finished().is_empty(), "the beat finished a unit");
        assert_eq!(inner.runs(), 0, "a run reached the inner runner");
    }

    #[test]
    fn a_poll_that_claims_nothing_gives_its_lane_turn_back() {
        // A tracker service polls often and mostly finds nothing. Each beat takes the lane
        // before it polls, so each would spend a stride of the service's share, and a lane-mate
        // at the same weight would then go ahead of it for checks that did no work. A beat that
        // claims nothing gives the turn back: the pass reads as if the empty poll never ran.
        let slot = QueueSlot::new("ops.媒体-heavy");
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_queue(Some(Lane::new(
            Arc::clone(&slot),
            "ops.develop",
            Place::default(),
        )));
        // Two beats: the first claims and works, the immediate re-poll finds the script dry.
        trigger.drive(
            &ScriptRunner::proceeding(),
            &FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]),
            &StopToken::new(),
        );
        assert_eq!(script.finished().len(), 1, "the unit ran");
        assert_eq!(
            slot.pass("ops.develop"),
            Some(STRIDE),
            "the empty re-poll spent a turn, or the worked beat did not"
        );

        // A service that never claims spends nothing, whether its poll comes back empty or
        // its identity never resolves.
        for no_identity in [false, true] {
            let idle = QueueSlot::new("ops.媒体-heavy");
            let script = Script::shared();
            script.no_identity.store(no_identity, Ordering::SeqCst);
            let h = Harness::new(Arc::clone(&script));
            let trigger = h.trigger.with_queue(Some(Lane::new(
                Arc::clone(&idle),
                "ops.triage",
                Place::default(),
            )));
            trigger.drive(
                &ScriptRunner::proceeding(),
                &FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]),
                &StopToken::new(),
            );
            assert_eq!(
                idle.pass("ops.triage"),
                Some(0),
                "beats that claimed nothing spent turns (identity unresolved: {no_identity})"
            );
            assert_eq!(idle.held(), 0, "a given-back turn kept the lane");
        }
    }

    #[test]
    fn a_queued_beat_runs_through_both_layers_and_frees_the_lane() {
        // Both lane layers on one beat: the trigger takes the lane above the poll and the
        // `QueuedRunner` beneath it re-acquires on the SAME thread (`run_once_facts` is
        // called inline from the tick closure). That re-entry must be a granted no-op —
        // otherwise the beat deadlocks against itself — and the lane must be released
        // exactly once, when the beat's own guard drops.
        let slot = QueueSlot::new("heavy");
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let inner = Arc::new(ScriptRunner::proceeding());
        let runner = production_stack(Arc::clone(&inner) as Arc<_>, &slot);
        let done = Arc::new(AtomicBool::new(false));
        // The beat owns a stop the test can flip: on a self-deadlock the wedged party is
        // the *spawned* thread, and `thread::scope` joins it while unwinding, so a panic
        // raised inside the scope would hang there instead of failing. Flipping the stop
        // cuts the parked re-acquire (`QueuedRunner`'s is stop-aware), the join returns,
        // and the assertion below — taken on what was true *before* the flip — lands.
        let stop = StopToken::new();
        let finished = Arc::clone(&done);
        let mut completed = false;

        thread::scope(|scope| {
            scope.spawn(|| {
                trigger.drive(&runner, &FakeClock::interrupting([Tick::Elapsed]), &stop);
                finished.store(true, Ordering::SeqCst);
            });
            completed = settled(|| done.load(Ordering::SeqCst));
            stop.stop();
        });

        assert!(completed, "the beat deadlocked on its own lane");
        assert_eq!(inner.runs(), 1, "the unit ran through both layers");
        assert_eq!(script.finished().len(), 1);
        assert_eq!(script.finished()[0].1, UnitOutcome::Clean);
        // Released — and released once: the lane is free to a thread that never held it
        // (the beat ran on its own). The already-flipped stop keeps this bounded — a free
        // lane is taken even under a stopped token, a still-held one cuts the wait and
        // fails here — rather than parking the test thread forever.
        assert!(
            slot.acquire("", Place::default(), &stop).is_some(),
            "the beat never freed the lane"
        );
        assert_eq!(slot.waiting(), 0, "a ticket was left in the line");
    }

    #[test]
    fn a_blocked_beat_narrates_its_wait_once_on_stdout() {
        // The wait must not be silent: `drive_poll_loop` clears the countdown before the
        // tick and the block sits outside any run bracket, so nothing else marks it.
        // One line per wait — not one per `STOP_POLL` wake — on stdout, so a service
        // waiting its turn is not painted as faulting. The lane's name is its resolved
        // canonical spelling, which is what a packaged `queue ops.heavy` stamps.
        let slot = QueueSlot::new("ops.heavy");
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let runner = ScriptRunner::new([Signal::Proceed]);

        thread::scope(|scope| {
            // Closure-local guard: unwinding releases the lane before the join (see
            // `wait_until`).
            let held = slot.hold();
            scope.spawn(|| {
                trigger.drive(
                    &runner,
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
            });
            wait_until("the beat parks on the held lane before polling", || {
                slot.waiting() == 1
            });
            // Several `STOP_POLL` slices of waiting, so a per-wake line would show up.
            thread::sleep(Duration::from_millis(300));
            // The wait is `Queued` from the instant the beat blocks — before it has asked
            // the upstream for work — and the check does not leak into the park.
            assert_eq!(
                h.recorder.snapshot(),
                vec!["queued_to_poll:svc:ops.heavy".to_owned()],
                "the wait was not reported before the poll"
            );
            drop(held);
        });

        let waits: Vec<_> = h
            .capture
            .stream_texts()
            .into_iter()
            .filter(|(_, text)| text.contains("waiting for queue"))
            .collect();
        assert_eq!(
            waits,
            vec![(
                LogStream::Stdout,
                "afkd: waiting for queue ops.heavy\n".to_owned()
            )],
            "the whole capture was {:?}",
            h.capture.stream_texts()
        );
        // The reported half of the same wait: one `queued`, then the check window whose
        // open is that wait's close — the line and the state are two views of one park,
        // not two parks.
        assert_eq!(
            lane_edges(h.recorder.snapshot()),
            vec![
                "queued_to_poll:svc:ops.heavy".to_owned(),
                "checking:svc".to_owned(),
                "check_done:svc".to_owned(),
            ],
            "the narrated wait was reported as something else"
        );

        // …and a beat that never waits says nothing, over a fresh capture.
        let free = Script::shared();
        free.queue([ScriptUnit::new("acme/widgets", 7)]);
        let hf = Harness::new(Arc::clone(&free));
        let free_trigger = hf
            .trigger
            .with_queue(Some(Lane::from(QueueSlot::new("ops.heavy"))));
        free_trigger.drive(
            &ScriptRunner::new([Signal::Proceed]),
            &FakeClock::interrupting([Tick::Elapsed]),
            &StopToken::new(),
        );
        assert_eq!(free.finished().len(), 1, "the free-lane beat ran its unit");
        assert!(
            !hf.capture.saw("waiting for queue"),
            "an uncontended beat announced a wait: {:?}",
            hf.capture.texts()
        );
        assert!(
            hf.recorder
                .snapshot()
                .iter()
                .all(|e| !e.starts_with("queued:") && !e.starts_with("queued_to_poll:")),
            "an uncontended beat reported a lane edge: {:?}",
            hf.recorder.snapshot()
        );
        // …but it does report its check: the lane reporting is purely additive, so a free
        // lane announces nothing while the upstream window is bracketed exactly as it is
        // behind a contended one. That is what keeps an unqueued poller's row moving
        // `Idle → Checking → Busy` with no `Queued` anywhere.
        assert_eq!(
            lane_edges(hf.recorder.snapshot()),
            vec!["checking:svc".to_owned(), "check_done:svc".to_owned()],
            "an uncontended beat did not bracket its upstream window: {:?}",
            hf.recorder.snapshot()
        );
    }

    #[test]
    fn a_waiting_beat_closes_its_wait_before_the_run_starts() {
        // The claiming leg, over the real wired stack (`QueuedRunner { ReportingRunner }`)
        // and the harness's own recorder, so the beat's edges and the run's land in one
        // vector. Ordering is the whole point, twice over: the check that closes the wait
        // precedes `run_started` (so the run clock anchors at the run and not at the
        // wait), and the check's own close lands *after* `run_ok` — the guard spans the
        // run — which is exactly the ordering the host's compare-and-set has to absorb
        // without re-emitting `armed`.
        let slot = QueueSlot::new("heavy");
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_queue(Some(Lane::from(Arc::clone(&slot))));
        let runner = production_stack_with(
            Arc::new(ScriptRunner::proceeding()) as Arc<_>,
            &slot,
            h.recorder.handle("svc"),
        );

        thread::scope(|scope| {
            // Closure-local guard: unwinding releases the lane before the join (see
            // `wait_until`).
            let held = slot.hold();
            scope.spawn(|| {
                trigger.drive(
                    &runner,
                    &FakeClock::interrupting([Tick::Elapsed]),
                    &StopToken::new(),
                )
            });
            wait_until("the beat parks on the held lane before polling", || {
                slot.waiting() == 1
            });
            drop(held);
        });

        assert_eq!(script.finished().len(), 1, "the claimed unit never ran");
        assert_eq!(
            lane_edges(h.recorder.snapshot()),
            vec![
                "queued_to_poll:svc:heavy".to_owned(),
                "checking:svc".to_owned(),
                "run_started:svc".to_owned(),
                "run_ok:svc".to_owned(),
                "check_done:svc".to_owned(),
            ],
            "the wait's close did not land before the run began"
        );
    }

    // --- Keeping the claim alive for the life of the run ---

    /// One claimed unit as the renewal sees it: the marker's comment id and the
    /// identity it was claimed as — the two every production unit already carries.
    #[derive(Clone, Debug)]
    struct RenewUnit {
        location: String,
        number: u64,
        claim_id: String,
        owner: String,
    }

    /// The claimed unit the renewal acts on. A real 24-hex object-id-shaped marker id
    /// and a login with punctuation and non-ASCII in it: both ride into the
    /// marker body verbatim, and the id is what an edit-by-id addresses.
    fn renew_unit() -> RenewUnit {
        RenewUnit {
            location: "harbor/webapp".into(),
            number: 1048,
            claim_id: "6a7f118d0000000000000045".into(),
            owner: "björn-öst[bot]".into(),
        }
    }

    /// What the renewing double was asked for, shared between the test, the units half
    /// half and the scripted runner.
    #[derive(Default)]
    struct RenewLog {
        /// Every **successful** renewal, as `(claim_id, body, renewal)` — what an
        /// edit-by-id would carry onto the marker.
        renewals: Mutex<Vec<(String, String, u64)>>,
        /// How many times the hook was called at all, failures included, and the
        /// condvar the runner waits on for the first — so a test is sequenced on the
        /// renewal happening rather than on a sleep.
        calls: Mutex<u64>,
        renewed: Condvar,
        /// `renew_claim` reports a failure through `diag` and records nothing while
        /// set — the best-effort path.
        failing: AtomicBool,
        /// `renew_claim` panics while set: the units-half bug a scoped thread would
        /// otherwise re-raise at scope exit, past the run's own `catch_unwind`.
        panicking: AtomicBool,
        /// Every terminal lifecycle, in order — the claim's release is one of these,
        /// so "cleared exactly once" is a direct reading.
        finished: Mutex<Vec<String>>,
    }

    /// How long a test waits for the renewal thread before giving up. Bounded, so a
    /// spine that never renews fails on an assertion rather than hanging the suite.
    const RENEW_DEADLINE: Duration = Duration::from_secs(5);

    impl RenewLog {
        fn shared() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn renewals(&self) -> Vec<(String, String, u64)> {
            lock(&self.renewals).clone()
        }
        fn calls(&self) -> u64 {
            *lock(&self.calls)
        }
        fn finished(&self) -> Vec<String> {
            lock(&self.finished).clone()
        }
        /// Records one hook call and wakes whoever waits for the first.
        fn called(&self) {
            *lock(&self.calls) += 1;
            self.renewed.notify_all();
        }
        /// Blocks until the hook has been called at least once, or [`RENEW_DEADLINE`]
        /// passes. Returning on the deadline rather than panicking is deliberate: the
        /// caller is the *runner*, which runs inside `run_unit`'s `catch_unwind`, so a
        /// panic here would be swallowed into a diagnostic instead of failing the test.
        fn await_first_renewal(&self) {
            let deadline = Instant::now() + RENEW_DEADLINE;
            let mut calls = lock(&self.calls);
            while *calls == 0 {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return;
                }
                calls = self
                    .renewed
                    .wait_timeout(calls, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }

    /// A units half that **implements** the renewal hook — deliberately not a
    /// `ScriptUnits` override, so "a units half that does not implement it is untouched"
    /// stays a real assertion over the default. Only `run_unit` drives it, so the
    /// poll-side seams are `unreachable!()`.
    struct RenewUnits {
        log: Arc<RenewLog>,
    }

    impl UnitsHalf for RenewUnits {
        type Client = Arc<RenewLog>;
        type Config = ScriptCfg;
        type Identity = Me;
        type Unit = RenewUnit;
        type Error = String;

        const RUN_KIND: &'static str = "issue";
        const VENDOR: &'static str = "renewunits";

        fn new(client: Self::Client, _cfg: &Self::Config) -> Self {
            Self { log: client }
        }

        fn spine(cfg: &Self::Config) -> SpineSettings {
            SpineSettings {
                poll_interval: cfg.poll_interval,
                max_attempts: cfg.max_attempts,
                creds_env: BTreeMap::new(),
                watch_interval: cfg.watch_interval,
            }
        }

        fn resolve_me(&self) -> Result<Me, String> {
            unreachable!("the renewal double is driven through run_unit alone")
        }

        fn try_claim_next(
            &self,
            _me: &Me,
            _diag: &Diagnostics,
            _clock: &dyn Clock,
            _stop: &StopToken,
        ) -> Result<Option<RenewUnit>, ClaimFault<String>> {
            unreachable!("the renewal double is driven through run_unit alone")
        }

        fn release_stale(&self, _key: &str, _me: &Me, _diag: &Diagnostics) -> Option<bool> {
            unreachable!("the renewal double is driven through run_unit alone")
        }

        fn renew_claim(&self, unit: &RenewUnit, renewal: u64, diag: &Diagnostics) {
            // Counted first, so a failing or panicking renewal still releases the
            // runner blocked on the first one.
            self.log.called();
            assert!(
                !self.log.panicking.load(Ordering::SeqCst),
                "mock renewunits panic in renew_claim"
            );
            if self.log.failing.load(Ordering::SeqCst) {
                diag.err(&"renewunits edit comment: no response (mock failure)");
                return;
            }
            lock(&self.log.renewals).push((
                unit.claim_id.clone(),
                renewal_body(&unit.owner, renewal),
                renewal,
            ));
        }

        fn unit_key(&self, unit: &RenewUnit) -> String {
            format!("{}#{}", unit.location, unit.number)
        }

        fn unit_id(&self, unit: &RenewUnit) -> String {
            unit.number.to_string()
        }

        fn unit_env(&self, _unit: &RenewUnit) -> BTreeMap<String, String> {
            BTreeMap::new()
        }

        fn scratch_layout(&self, unit: &RenewUnit) -> Vec<(PathBuf, ScratchFile)> {
            vec![(
                PathBuf::from(TASK_FILE),
                ScratchFile::Text(format!("issue {}", unit.number)),
            )]
        }

        fn finish(
            &self,
            unit: &RenewUnit,
            _me: &Me,
            _outcome: UnitOutcome,
            _facts: &RunFacts,
            _diag: &Diagnostics,
        ) -> bool {
            lock(&self.log.finished).push(self.unit_key(unit));
            true
        }
    }

    /// A runner that **outlasts the renewal interval**: it blocks until the units half
    /// double has been asked for its first renewal, so the test is deterministic
    /// rather than timed, and gives up after [`RENEW_DEADLINE`] so a regression fails
    /// on an assertion instead of hanging.
    struct RenewingRunner {
        log: Arc<RenewLog>,
        /// Panics once that first renewal has landed — a run dying with a live
        /// renewal thread beside it, which is the case a scope must still join.
        panic_after: bool,
        seen: Mutex<Vec<PathBuf>>,
    }

    impl RenewingRunner {
        fn new(log: &Arc<RenewLog>, panic_after: bool) -> Self {
            Self {
                log: Arc::clone(log),
                panic_after,
                seen: Mutex::new(Vec::new()),
            }
        }
        /// The scratch dir of each attempt, in call order.
        fn attempts(&self) -> Vec<PathBuf> {
            lock(&self.seen).clone()
        }
    }

    impl StepsRunner for RenewingRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            lock(&self.seen).push(base.scratch_dir.clone());
            self.log.await_first_renewal();
            assert!(!self.panic_after, "boom mid-run, with a renewal in flight");
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    /// A trigger over the renewing double, with its diagnostics captured and its
    /// renewal period injected — no fake clock can shorten the stop token's own wait.
    struct RenewHarness {
        _tmp: TempDir,
        capture: Arc<RecordingSink>,
        trigger: UnitTrigger<RenewUnits>,
    }

    impl RenewHarness {
        fn new(log: &Arc<RenewLog>, interval: Duration) -> Self {
            let tmp = TempDir::new().unwrap();
            let capture = RecordingSink::shared();
            let trigger = UnitTrigger::<RenewUnits>::new(
                Arc::clone(log),
                &ScriptCfg::default(),
                tmp.path().join("work"),
                tmp.path().join("scratch"),
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_renew_interval(interval);
            Self {
                _tmp: tmp,
                capture,
                trigger,
            }
        }
    }

    /// A few milliseconds: the renewal period every test below injects, so a run
    /// that blocks for a moment provably outlives it.
    const FAST_RENEW: Duration = Duration::from_millis(5);

    /// A run whose runner outlasts the interval edits its marker at least
    /// once: by the claim's own comment id, with a body that still reads as a claim,
    /// under a counter that starts at 1 and only goes up — and never after the run.
    #[test]
    fn a_runner_outlasting_the_interval_renews_its_marker() {
        let log = RenewLog::shared();
        let h = RenewHarness::new(&log, FAST_RENEW);
        let runner = RenewingRunner::new(&log, false);
        let unit = renew_unit();

        let did_work = h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());

        assert!(did_work, "the run ran cleanly");
        let renewals = log.renewals();
        assert!(
            !renewals.is_empty(),
            "a run that outlived the renewal interval never re-asserted its claim"
        );
        for (i, (id, body, n)) in renewals.iter().enumerate() {
            // The verb edits **by id**, so a renewal has no way to mint a second
            // comment: the marker the claim was won on is the one that moves.
            assert_eq!(*id, unit.claim_id, "a renewal named another comment");
            assert!(
                is_claim(body),
                "a renewal stopped reading as a claim: {body:?}"
            );
            assert_eq!(*n, i as u64 + 1, "the counter starts at 1 and is monotonic");
            assert_eq!(
                body,
                &renewal_body(&unit.owner, *n),
                "the body must move each renewal, or the upstream may leave its stamp"
            );
        }
        // The renewal is the run's, not the service's: forty intervals' worth of quiet
        // after `run_unit` returns, and a thread the scope failed to stop and join would
        // have renewed many times over. The terminal lifecycle ran once.
        let settled = log.calls();
        thread::sleep(FAST_RENEW * 40);
        assert_eq!(log.calls(), settled, "the renewal outlived the run");
        assert_eq!(
            log.finished(),
            vec!["harbor/webapp#1048".to_owned()]
        );
    }

    /// A runner that winds the drive's stop down — a drain landing mid-run — and then
    /// waits for one more renewal, bounded by [`RENEW_DEADLINE`]. It records whether
    /// one landed after the wind-down rather than panicking, for the reason
    /// [`RenewLog::await_first_renewal`] gives.
    struct DrainingRunner {
        log: Arc<RenewLog>,
        stop: StopToken,
        renewed_after: AtomicBool,
    }

    impl StepsRunner for DrainingRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.stop.wind_down();
            let at = self.log.calls();
            let deadline = Instant::now() + RENEW_DEADLINE;
            while Instant::now() < deadline {
                if self.log.calls() > at {
                    self.renewed_after.store(true, Ordering::SeqCst);
                    break;
                }
                thread::sleep(FAST_RENEW);
            }
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    /// A drain lets the run in flight carry on to its end, so its claim must keep
    /// renewing through the drain rather than age out to a rival mid-run; the run
    /// still ends the renewal when it returns.
    #[test]
    fn the_claim_keeps_renewing_through_a_wind_down() {
        let log = RenewLog::shared();
        let h = RenewHarness::new(&log, FAST_RENEW);
        let stop = StopToken::new();
        let runner = DrainingRunner {
            log: Arc::clone(&log),
            stop: stop.clone(),
            renewed_after: AtomicBool::new(false),
        };

        let did_work = h.trigger.run_unit(&runner, &stop, &renew_unit(), &me());

        assert!(did_work, "the run ran cleanly");
        assert!(
            runner.renewed_after.load(Ordering::SeqCst),
            "the renewal stopped at the wind-down: {:?}",
            h.capture.texts()
        );
        let settled = log.calls();
        thread::sleep(FAST_RENEW * 40);
        assert_eq!(log.calls(), settled, "the renewal outlived the run");
    }

    /// **The spine half.** A renewal the units half could not deliver is best-effort:
    /// the attempt, the outcome and the terminal lifecycle are what they are without
    /// it. Asserted as a *parity* between the two runs rather than against a
    /// hand-written expectation — and deliberately not on the diagnostic, which the
    /// double writes itself.
    #[test]
    fn a_failing_renewal_does_not_touch_the_outcome() {
        let run = |failing: bool| {
            let log = RenewLog::shared();
            log.failing.store(failing, Ordering::SeqCst);
            let h = RenewHarness::new(&log, FAST_RENEW);
            let runner = RenewingRunner::new(&log, false);
            let did_work = h
                .trigger
                .run_unit(&runner, &StopToken::new(), &renew_unit(), &me());
            assert!(log.calls() >= 1, "the run never renewed at all");
            assert_eq!(
                log.renewals().is_empty(),
                failing,
                "the failing renewal recorded an edit, or the healthy one did not"
            );
            (did_work, log.finished(), runner.attempts().len())
        };

        assert_eq!(
            run(true),
            run(false),
            "a failing renewal changed the attempt or the run's outcome"
        );
    }

    /// A run that panics mid-run still stops and joins the renewal thread.
    /// The test completing at all is the "does not hang" half; the frozen call count
    /// after it returns is the "still stopped" one.
    #[test]
    fn a_panicking_run_stops_its_renewal() {
        let log = RenewLog::shared();
        let h = RenewHarness::new(&log, FAST_RENEW);
        // The runner panics only once a renewal has landed, so the thread is provably live at the
        // moment the run dies.
        let runner = RenewingRunner::new(&log, true);

        let did_work = h
            .trigger
            .run_unit(&runner, &StopToken::new(), &renew_unit(), &me());

        assert!(!did_work, "a caught panic is not work");
        assert!(h.capture.saw("panicked"), "{:?}", h.capture.texts());
        let settled = log.calls();
        assert!(settled >= 1, "the run panicked before it ever renewed");
        thread::sleep(FAST_RENEW * 40);
        assert_eq!(
            log.calls(),
            settled,
            "the renewal outlived the run that panicked"
        );
    }

    /// A units half whose renewal **panics** costs the claim its liveness and nothing
    /// else. A scoped thread's panic is re-raised at scope exit, which would fly past
    /// `run_unit`'s own `catch_unwind` and take the drive loop down with it — so the
    /// renewal catches its own.
    #[test]
    fn a_panicking_renewal_does_not_take_the_run_down() {
        let log = RenewLog::shared();
        log.panicking.store(true, Ordering::SeqCst);
        let h = RenewHarness::new(&log, FAST_RENEW);
        let runner = RenewingRunner::new(&log, false);

        let did_work = h
            .trigger
            .run_unit(&runner, &StopToken::new(), &renew_unit(), &me());

        assert!(
            did_work,
            "a panicking renewal failed the run it rode beside"
        );
        assert_eq!(
            log.finished(),
            vec!["harbor/webapp#1048".to_owned()],
            "the terminal lifecycle never ran"
        );
        assert!(
            h.capture.saw("renewunits panicked renewing a claim"),
            "{:?}",
            h.capture.texts()
        );
        // The loop ends at the panic rather than re-panicking every interval.
        assert_eq!(log.calls(), 1, "the renewal kept going after it panicked");
    }

    // --- `persist_runs false`: live scratch in temp, disposed of after `classify` ---

    /// Every entry name under `root`, sorted — what is left there.
    fn run_dirs(root: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_ephemeral_attempt_runs_under_the_temp_base_and_a_clean_one_is_gone_after() {
        let h = Harness::new(Script::shared()).ephemeral();
        let runner = ScriptRunner::new([Signal::Proceed]);

        let (outcome, _, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            1,
            &ClaimMemory::default(),
        );

        assert_eq!(outcome, UnitOutcome::Clean);
        let live = h.temp_root.join("260708-094000-issue-7-1");
        assert_eq!(
            runner.seen()[0].scratch_dir,
            live,
            "the agent's `$AFKD_SCRATCH_DIR` is under the temp base, not `scratch_root`",
        );
        assert!(!live.exists(), "a clean attempt's dir is deleted");
        assert!(
            run_dirs(&h.scratch_root).is_empty(),
            "and never lands on the persistent tree",
        );
        assert_eq!(
            lock(&h.disposed).clone(),
            vec![(live, Some(h.scratch_root.clone()), true)],
        );
    }

    #[test]
    fn a_parked_ephemeral_attempt_classifies_on_its_marker_then_moves_whole() {
        let h = Harness::new(Script::shared()).ephemeral();
        let runner = MarkerRunner::new();

        let (outcome, _, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            1,
            &ClaimMemory::default(),
        );

        assert_eq!(outcome, UnitOutcome::Park, "classify read the marker");
        let live = h.temp_root.join("260708-094000-issue-7-1");
        assert_eq!(
            lock(&h.script.classified).clone(),
            vec![live.clone()],
            "classify saw the live temp scratch, before it was moved",
        );
        let kept = h.scratch_root.join("260708-094000-issue-7-1");
        assert!(kept.join(PARK_MARKER).is_file(), "the marker moved with it");
        assert_eq!(
            std::fs::read_to_string(kept.join(NESTED_DIR).join(NESTED_FILE)).unwrap(),
            "7",
            "and so did the rest of the layout",
        );
        assert!(kept.join(TASK_FILE).is_file());
        assert!(!h.temp_root.exists(), "nothing is left in temp");
    }

    /// A runner standing in for a run that asks a person: it writes the `park` marker, then
    /// ends with `fail`, as the plugins' READMEs say.
    struct AskingRunner;
    impl StepsRunner for AskingRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            std::fs::write(base.scratch_dir.join(PARK_MARKER), b"").unwrap();
            Signal::Fault("parked: waiting for an answer on #7".into())
        }
        fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
            self.run_once(base)
        }
    }

    #[test]
    fn a_run_that_asked_and_failed_is_classified_once_and_reported_parked_not_failed() {
        let h = Harness::new(Script::shared());
        let runner = ReportingRunner::new(
            Arc::new(AskingRunner),
            h.recorder.handle("svc"),
            RecordingSink::shared() as Arc<dyn LogSink>,
            ControlHandle::noop(),
            "svc".to_owned(),
            None,
            TraceHandle::noop(),
            true,
        );

        let (outcome, facts, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            1,
            &ClaimMemory::default(),
        );

        assert_eq!(outcome, UnitOutcome::Park);
        assert!(facts.parked, "the bracket stamped the verdict on the facts");
        assert_eq!(lock(&h.script.classified).len(), 1, "classified once");
        assert_eq!(
            h.recorder.snapshot(),
            ["run_started:svc".to_owned(), "run_parked:svc".to_owned()],
            "reported parked and never failed"
        );
    }

    #[test]
    fn a_bracket_that_refused_the_run_is_still_classified_once() {
        let h = Harness::new(Script::shared());
        let latch = Arc::new(InFlight::new(ReportHandle::noop()));
        let runner = ReportingRunner::new(
            Arc::new(AskingRunner),
            h.recorder.handle("svc"),
            RecordingSink::shared() as Arc<dyn LogSink>,
            ControlHandle::noop(),
            "svc".to_owned(),
            None,
            TraceHandle::noop(),
            false,
        )
        .with_in_flight(Arc::clone(&latch));
        // A retired latch refuses every run.
        assert_eq!(latch.retire(&StopToken::new()), Retire::Now);

        let (outcome, _, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
            1,
            &ClaimMemory::default(),
        );

        // The refused run's facts are `RunFacts::none()`, so afkd's own verdict is clean.
        assert_eq!(outcome, UnitOutcome::Clean);
        assert_eq!(lock(&h.script.classified).len(), 1, "classified once");
        assert_eq!(h.recorder.snapshot(), [] as [String; 0], "nothing ran");
    }

    #[test]
    fn a_fail_then_clean_unit_keeps_the_failure_and_drops_the_success() {
        /// A runner that narrates into the attempt's `run.log` — through the tee, as a
        /// real run does — before it faults or proceeds.
        struct LoggingRunner {
            tee: Arc<RunFileTee>,
            inner: ScriptRunner,
        }
        impl StepsRunner for LoggingRunner {
            fn run_once(&self, base: &RunContext) -> Signal {
                self.tee.write_line(
                    LogStream::Stdout,
                    format!("試行 in {}\n", base.run_token.as_str()).as_bytes(),
                );
                self.inner.run_once(base)
            }
            fn run_body(&self, base: &RunContext, _body: &afkd_engine::step::Body) -> Signal {
                self.run_once(base)
            }
        }
        let h = Harness::with(
            Script::shared(),
            &ScriptCfg {
                max_attempts: 2,
                ..ScriptCfg::default()
            },
        )
        .ephemeral();
        let tee = Arc::new(RunFileTee::new(
            Arc::new(EpochLogClock),
            RecordingSink::shared(),
        ));
        let trigger = h.trigger.with_run_log(Some(Arc::clone(&tee)));
        let runner = LoggingRunner {
            tee,
            inner: ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]),
        };

        let (outcome, _) = trigger.run_attempts(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
        );

        assert_eq!(outcome, UnitOutcome::Clean);
        assert_eq!(
            run_dirs(&h.scratch_root),
            vec!["260708-094000-issue-7-1".to_owned()],
            "only the failed attempt is kept",
        );
        let log = std::fs::read_to_string(
            h.scratch_root
                .join("260708-094000-issue-7-1")
                .join(RUN_LOG_FILE),
        )
        .unwrap();
        assert!(
            log.contains("試行 in 260708-094000-issue-7-1"),
            "its `run.log` was closed complete before the move: {log:?}",
        );
        assert!(!h.temp_root.exists(), "the clean attempt is gone from temp");
        let calls: Vec<(String, bool)> = lock(&h.disposed)
            .iter()
            .map(|(dir, _, clean)| {
                (
                    dir.file_name().unwrap().to_string_lossy().into_owned(),
                    *clean,
                )
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                ("260708-094000-issue-7-1".to_owned(), false),
                ("260708-094000-issue-7-2".to_owned(), true),
            ],
            "each attempt is disposed of on its own",
        );
    }

    #[test]
    fn without_ephemeral_scratch_attempts_mint_under_scratch_root_and_stay() {
        let h = Harness::with(
            Script::shared(),
            &ScriptCfg {
                max_attempts: 2,
                ..ScriptCfg::default()
            },
        );
        let trigger = h.trigger.with_naming_clock(Arc::new(FixedClock));
        let runner = ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]);

        trigger.run_attempts(
            &runner,
            &StopToken::new(),
            &ScriptUnit::new("acme/widgets", 7),
        );

        assert_eq!(
            runner.seen()[0].scratch_dir.parent(),
            Some(&*h.scratch_root)
        );
        assert_eq!(
            run_dirs(&h.scratch_root),
            vec![
                "260708-094000-issue-7-1".to_owned(),
                "260708-094000-issue-7-2".to_owned(),
            ],
            "the failed and the clean attempt both stay whole",
        );
        assert!(!h.temp_root.exists());
    }

    // --- The free-space floor ---

    /// The free bytes a [`scripted_probe`] reports; `None` is a failed `statvfs`.
    type ProbeFree = Arc<Mutex<Option<u64>>>;

    /// A probe reporting whatever its [`ProbeFree`] holds — 1.5 GiB to start — and
    /// recording every path it was asked about.
    fn scripted_probe() -> (SpaceProbe, ProbeFree, Arc<Mutex<Vec<PathBuf>>>) {
        let free = Arc::new(Mutex::new(Some((1 << 30) + (1 << 29))));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let probe: SpaceProbe = {
            let (free, asked) = (Arc::clone(&free), Arc::clone(&asked));
            Arc::new(move |path| {
                lock(&asked).push(path.to_path_buf());
                lock(&free).ok_or_else(|| std::io::Error::other("statvfs: EIO"))
            })
        };
        (probe, free, asked)
    }

    /// How many low and how many recovery lines `capture` holds.
    fn floor_lines(capture: &RecordingSink) -> (usize, usize) {
        let texts = capture.texts();
        (
            texts
                .iter()
                .filter(|l| l.contains("below the 2 GiB floor"))
                .count(),
            texts
                .iter()
                .filter(|l| l.contains("back over the 2 GiB floor"))
                .count(),
        )
    }

    #[test]
    fn a_low_disk_claims_nothing_and_says_so_once() {
        let (tracker, journal) = journal();
        let (probe, free, asked) = scripted_probe();
        let script = Script::shared();
        script.queue([ScriptUnit::new("acme/widgets", 7)]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h
            .trigger
            .with_claim_journal(Some(tracker))
            .with_space_probe(Some(probe));
        let poll = || {
            trigger
                .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
                .expect("a low disk is not a fatal verdict")
        };

        for _ in 0..3 {
            assert!(poll().is_none(), "nothing is claimed under the floor");
        }
        assert!(
            lock(&script.polls).is_empty(),
            "the units half was never asked"
        );
        assert!(
            journal.in_flight("svc").is_empty(),
            "nothing was journalled"
        );
        assert_eq!(lock(&asked).clone(), vec![h.scratch_root.clone(); 3]);
        assert_eq!(floor_lines(&h.capture), (1, 0), "the drop is logged once");
        assert!(h.capture.saw(&format!(
            "afkd: 1.5 GiB free under {}, below the 2 GiB floor; claiming nothing until \
             there is room",
            h.scratch_root.display()
        )));
        // Only the floor's own: the scripted claim diagnoses a `service_error` of its own.
        let errors = |recorder: &RecordingReporter| {
            recorder
                .snapshot()
                .iter()
                .filter(|e| e.starts_with("service_error") && e.contains("GiB floor"))
                .count()
        };
        assert_eq!(errors(&h.recorder), 1, "one service_error for the drop");

        // The floor itself is room.
        *lock(&free) = Some(MIN_FREE_BYTES);
        assert!(poll().is_some(), "back over the floor, the unit is claimed");
        assert!(poll().is_none(), "an idle beat");
        assert_eq!(
            floor_lines(&h.capture),
            (1, 1),
            "the recovery is logged once"
        );
        assert!(h.capture.saw(&format!(
            "afkd: 2.0 GiB free under {}, back over the 2 GiB floor; claiming again",
            h.scratch_root.display()
        )));
        assert_eq!(
            errors(&h.recorder),
            1,
            "the recovery is narration, not an error"
        );
        assert_eq!(journal.in_flight("svc"), vec!["acme/widgets#7".to_owned()]);
    }

    #[test]
    fn a_probe_error_claims_as_normal() {
        let (probe, free, _) = scripted_probe();
        let script = Script::shared();
        script.queue([
            ScriptUnit::new("acme/widgets", 7),
            ScriptUnit::new("acme/widgets", 8),
        ]);
        let h = Harness::new(Arc::clone(&script));
        let trigger = h.trigger.with_space_probe(Some(probe));
        let poll = || {
            trigger
                .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
                .unwrap()
        };

        *lock(&free) = None;
        assert!(poll().is_some(), "a failed probe counts as room");
        assert_eq!(floor_lines(&h.capture), (0, 0), "and says nothing");

        // Under the floor, then a failed probe: it claims, but only a measurement can
        // say the disk recovered, so no recovery line yet.
        *lock(&free) = Some(1 << 30);
        assert!(poll().is_none());
        *lock(&free) = None;
        assert!(poll().is_some(), "a failed probe claims even while low");
        assert_eq!(floor_lines(&h.capture), (1, 0));
        *lock(&free) = Some(3 << 30);
        assert!(poll().is_none(), "the queue is drained");
        assert_eq!(
            floor_lines(&h.capture),
            (1, 1),
            "the measured recovery is logged"
        );
    }
}
