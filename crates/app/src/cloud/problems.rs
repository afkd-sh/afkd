//! What is wrong on a joined machine now: one list, held in memory, that the link sends whole to
//! the server on each open and each change, and `status.json` holds for `afkd cloud`. Each
//! source writes its own slot of it and clears it by its own rule: the
//! [`Machine`](super::Machine) the configurations whose config does not run, each until a save of
//! it loads; the [`Feed`](super::feed::Feed)'s reporter each failed or crashed run, until a run of
//! its instance ends ok or its service is no longer placed; the disk watch the disk holding the
//! runs once it is nearly full, until it has room; and the daemon log each error it records, until
//! the machine restarts. The machine words every problem here, so the server and `afkd cloud`
//! show them as they come.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::sync::StopToken;
use afkd_system::fs::DiskUse;
use afkd_wire::cloud::{Problem, ProblemKind};
use afkd_wire::status::now_ms;

use super::of_family;

/// The most lines a problem holds of a config's findings or a run's reason; past it a last line
/// says how many more there are.
const LINES_HELD: usize = 20;

/// The most daemon errors held; past it the oldest goes.
const DAEMON_ERRORS_HELD: usize = 20;

/// How often the disk holding the runs is measured.
const DISK_TICK: Duration = Duration::from_secs(60);

/// The share of a disk in use, in percent, from which it is nearly full.
const DISK_NEARLY_FULL_PERCENT: u64 = 90;

/// The test affordance that stands for the disk holding the runs, `"<free> <total>"` in bytes,
/// read only in debug builds so a release build has no seam.
#[cfg(debug_assertions)]
const TEST_DISK_USE_ENV: &str = "AFKD_TEST_DISK_USE";

/// Why a configuration's config does not run as it was sent, as the machine words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigurationProblem {
    /// A config that does not load or run, or a plugin it imports that cannot be installed.
    pub kind: ProblemKind,
    /// Each line that says why: each finding as `afkd validate` heads it, or each plugin's.
    pub lines: Vec<String>,
    /// Whether its last good config runs in its place.
    pub kept: bool,
}

/// How a run ended that is a problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// The run failed, the `n`th in a row.
    Failed(u32),
    /// Its service crashed.
    Crashed,
}

/// The list's slots, under its one lock, and how many times it changed.
#[derive(Debug, Default)]
struct Slots {
    version: u64,
    /// Each configuration whose config does not run, by its name.
    configurations: BTreeMap<String, Problem>,
    /// Each instance whose last run failed or whose service crashed, by its service's name on
    /// the machine.
    runs: BTreeMap<String, Problem>,
    disk: Option<Problem>,
    /// The daemon's errors, the oldest first.
    daemon: VecDeque<Problem>,
}

impl Slots {
    /// Every problem, newest first: by time, then by kind, then by what it is of.
    fn list(&self) -> Vec<Problem> {
        let mut list: Vec<Problem> = self
            .configurations
            .values()
            .chain(self.runs.values())
            .chain(&self.disk)
            // The newest error first, so two of one millisecond list newest first too.
            .chain(self.daemon.iter().rev())
            .cloned()
            .collect();
        list.sort_by(|a, b| {
            b.at_ms
                .cmp(&a.at_ms)
                .then(a.kind.cmp(&b.kind))
                .then_with(|| a.configuration.cmp(&b.configuration))
                .then_with(|| a.instance.cmp(&b.instance))
                .then_with(|| a.what.cmp(&b.what))
        });
        list
    }
}

/// What is wrong on a joined machine now, shared by every source that writes it and the link
/// that sends it. Each change is counted, so the link sends each one once, and told to the
/// daemon, so `status.json` follows.
pub(crate) struct Problems {
    slots: Mutex<Slots>,
    /// The time a problem is stamped with (epoch ms).
    now: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Called after each change, outside the lock.
    changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

// A problem holds a run's output; the count says enough.
impl std::fmt::Debug for Problems {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let slots = self.slots();
        f.debug_struct("Problems")
            .field("version", &slots.version)
            .field("configurations", &slots.configurations.len())
            .field("runs", &slots.runs.len())
            .field("disk", &slots.disk.is_some())
            .field("daemon", &slots.daemon.len())
            .finish_non_exhaustive()
    }
}

impl Problems {
    /// An empty list stamped by the system clock.
    pub(crate) fn new() -> Self {
        Self::stamped_by(now_ms)
    }

    /// An empty list stamped by `now`.
    pub(crate) fn stamped_by(now: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self {
            slots: Mutex::new(Slots::default()),
            now: Box::new(now),
            changed: OnceLock::new(),
        }
    }

    fn slots(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Calls `changed` after each change from now on. The first call holds for the list's life.
    pub(crate) fn on_change(&self, changed: impl Fn() + Send + Sync + 'static) {
        let _ = self.changed.set(Box::new(changed));
    }

    /// Every problem, newest first, and the count of changes it is as of, read together.
    pub(crate) fn report(&self) -> (u64, Vec<Problem>) {
        let slots = self.slots();
        (slots.version, slots.list())
    }

    /// Every problem, newest first.
    pub(crate) fn list(&self) -> Vec<Problem> {
        self.slots().list()
    }

    /// Changes the slots with `change`, which says whether it changed them, under the lock, then
    /// counts the change and says so.
    fn change(&self, change: impl FnOnce(&mut Slots, u64) -> bool) {
        let now = (self.now)();
        let changed = {
            let mut slots = self.slots();
            let changed = change(&mut slots, now);
            if changed {
                slots.version += 1;
            }
            changed
        };
        if changed {
            if let Some(notify) = self.changed.get() {
                notify();
            }
        }
    }

    /// Takes the machine's word on which configurations' configs do not run, and why: the
    /// whole of it. One whose word is unchanged keeps its time; one whose lines changed is
    /// dated now; one not named any more goes.
    pub(crate) fn set_configurations(
        &self,
        faults: impl IntoIterator<Item = (String, ConfigurationProblem)>,
    ) {
        let faults: Vec<(String, ConfigurationProblem)> = faults.into_iter().collect();
        self.change(|slots, now| {
            let next: BTreeMap<String, Problem> = faults
                .into_iter()
                .map(|(name, fault)| {
                    let mut problem = configuration_problem(&name, &fault, now);
                    if let Some(held) = slots.configurations.get(&name) {
                        if (held.kind, &held.lines) == (problem.kind, &problem.lines) {
                            problem.at_ms = held.at_ms;
                        }
                    }
                    (name, problem)
                })
                .collect();
            let changed = next != slots.configurations;
            slots.configurations = next;
            changed
        });
    }

    /// Records that a run of `service`, the instance `instance` of `configuration`, ended as
    /// `end` for `reason`, with `run` its run dir's name when it wrote one and `log` the end of
    /// its output: dated now, in place of the last one of the instance unless it says the same.
    pub(crate) fn run_failed(
        &self,
        service: &str,
        (configuration, instance): (String, String),
        run: Option<String>,
        end: RunEnd,
        reason: &str,
        log: Option<String>,
    ) {
        self.change(|slots, now| {
            let what = match end {
                RunEnd::Failed(1) => format!("{instance} failed"),
                RunEnd::Failed(2) => format!("{instance} failed twice"),
                RunEnd::Failed(n) => format!("{instance} failed {n} times"),
                RunEnd::Crashed => format!("{instance} crashed"),
            };
            let problem = Problem {
                kind: ProblemKind::Run,
                at_ms: now,
                what,
                lines: held_lines(reason.lines().filter(|line| !line.trim().is_empty())),
                service: Some(
                    afkd_lang::instance_base(&instance)
                        .unwrap_or(&instance)
                        .to_owned(),
                ),
                configuration: Some(configuration),
                instance: Some(instance),
                run,
                log,
            };
            let same = slots.runs.get(service).is_some_and(|held| {
                Problem {
                    at_ms: held.at_ms,
                    ..problem.clone()
                } == *held
            });
            if !same {
                slots.runs.insert(service.to_owned(), problem);
            }
            !same
        });
    }

    /// A run of `service` ended ok: its instance's problem goes.
    pub(crate) fn run_ok(&self, service: &str) {
        self.change(|slots, _| slots.runs.remove(service).is_some());
    }

    /// Keeps the run problems of the services the machine runs, `placed` and their copies, and
    /// drops the others.
    pub(crate) fn keep_placed(&self, placed: &BTreeSet<String>) {
        self.change(|slots, _| {
            let before = slots.runs.len();
            slots
                .runs
                .retain(|service, _| placed.iter().any(|kept| of_family(service, kept)));
            slots.runs.len() != before
        });
    }

    /// The machine left its organization, or joined one: no configuration's problem and no
    /// run's stands any more.
    pub(crate) fn forget_machine(&self) {
        self.change(|slots, _| {
            let changed = !slots.configurations.is_empty() || !slots.runs.is_empty();
            slots.configurations.clear();
            slots.runs.clear();
            changed
        });
    }

    /// Records an error the daemon logged, `text` as the log holds it, dated now. The same
    /// text again moves to now; past [`DAEMON_ERRORS_HELD`] the oldest goes. A panicking
    /// thread never waits on the list, so the panic hook's record cannot block on a lock its
    /// own thread holds: it is left to the log.
    pub(crate) fn daemon_error(&self, text: &str) {
        let now = (self.now)();
        let mut slots = if thread::panicking() {
            match self.slots.try_lock() {
                Ok(slots) => slots,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => return,
            }
        } else {
            self.slots()
        };
        slots
            .daemon
            .retain(|held| held.lines.first().map(String::as_str) != Some(text));
        slots.daemon.push_back(Problem {
            kind: ProblemKind::Daemon,
            at_ms: now,
            what: "The daemon logged an error".to_owned(),
            lines: vec![text.to_owned()],
            configuration: None,
            service: None,
            instance: None,
            run: None,
            log: None,
        });
        while slots.daemon.len() > DAEMON_ERRORS_HELD {
            slots.daemon.pop_front();
        }
        slots.version += 1;
        drop(slots);
        if let Some(notify) = self.changed.get() {
            notify();
        }
    }

    /// Takes a measure of the disk holding `dir`: nearly full while [`DISK_NEARLY_FULL_PERCENT`]
    /// of it is in use or less is free than the floor under which a trigger claims nothing,
    /// dated from when it became so, and gone once it has room.
    pub(crate) fn measure_disk(&self, dir: &Path, disk: DiskUse) {
        self.change(|slots, now| {
            let used = disk.total.saturating_sub(disk.free);
            let percent = if disk.total == 0 {
                0
            } else {
                u64::try_from(u128::from(used) * 100 / u128::from(disk.total)).unwrap_or(100)
            };
            let full = disk.total > 0
                && (percent >= DISK_NEARLY_FULL_PERCENT
                    || disk.free < afkd_drive::spine::MIN_FREE_BYTES);
            let next = full.then(|| Problem {
                kind: ProblemKind::Disk,
                at_ms: slots.disk.as_ref().map_or(now, |held| held.at_ms),
                what: format!("Disk is {percent} % full"),
                lines: vec![format!(
                    "{} has {} left. A build stops when it runs out.",
                    dir.display(),
                    gigabytes(disk.free)
                )],
                configuration: None,
                service: None,
                instance: None,
                run: None,
                log: None,
            });
            let changed = next != slots.disk;
            slots.disk = next;
            changed
        });
    }
}

/// The problem that says configuration `name` does not run for `fault`, dated `now`: at most
/// [`LINES_HELD`] of its lines, then, when its last good config runs in its place, that it does.
fn configuration_problem(name: &str, fault: &ConfigurationProblem, now: u64) -> Problem {
    let what = match fault.kind {
        ProblemKind::Plugin => format!("A plugin of {name} cannot be installed"),
        _ => format!("The config of {name} does not load"),
    };
    let mut lines = held_lines(fault.lines.iter().map(String::as_str));
    if fault.kept {
        lines.push("It keeps running the save before.".to_owned());
    }
    Problem {
        kind: fault.kind,
        at_ms: now,
        what,
        lines,
        configuration: Some(name.to_owned()),
        service: None,
        instance: None,
        run: None,
        log: None,
    }
}

/// The first [`LINES_HELD`] of `lines`, then `and N more` for the rest.
fn held_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let lines: Vec<&str> = lines.into_iter().collect();
    let mut held: Vec<String> = lines
        .iter()
        .take(LINES_HELD)
        .map(|line| (*line).to_owned())
        .collect();
    if lines.len() > LINES_HELD {
        held.push(format!("and {} more", lines.len() - LINES_HELD));
    }
    held
}

/// `bytes` in GB of 10⁹ bytes: whole from 10 GB, to one decimal below.
fn gigabytes(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    if bytes >= 10 * GB {
        format!("{} GB", bytes / GB)
    } else {
        format!("{}.{} GB", bytes / GB, bytes % GB / (GB / 10))
    }
}

/// Measures the disk holding `dir` with `probe` into `problems` now, before it returns, so a link
/// opened after it reports a full disk at once, and then every [`DISK_TICK`] on `clock`, on a
/// thread of its own, until `stop`. A measure that fails changes nothing.
pub(crate) fn watch_disk(
    problems: Arc<Problems>,
    dir: PathBuf,
    probe: fn(&Path) -> io::Result<DiskUse>,
    clock: Arc<dyn Clock + Send + Sync>,
    stop: StopToken,
) -> JoinHandle<()> {
    let measure = move || {
        if let Ok(disk) = probe(&dir) {
            problems.measure_disk(&dir, disk);
        }
    };
    measure();
    thread::spawn(move || {
        while clock.wait(DISK_TICK, &stop) == WaitOutcome::Elapsed {
            measure();
        }
    })
}

/// How full the disk holding `dir` is: [`TEST_DISK_USE_ENV`]'s two numbers in a debug build
/// that sets it, else the filesystem's own word.
///
/// # Errors
///
/// Returns the [`io::Error`] of a measure that fails.
pub(crate) fn disk_use(dir: &Path) -> io::Result<DiskUse> {
    #[cfg(debug_assertions)]
    if let Some(stand_in) = std::env::var(TEST_DISK_USE_ENV)
        .ok()
        .and_then(|value| test_disk_use(&value))
    {
        return Ok(stand_in);
    }
    afkd_system::fs::disk_use(dir)
}

/// The disk [`TEST_DISK_USE_ENV`]'s `value` stands for: its free bytes, then its size.
#[cfg(debug_assertions)]
fn test_disk_use(value: &str) -> Option<DiskUse> {
    let (free, total) = value.split_once(' ')?;
    Some(DiskUse {
        free: free.trim().parse().ok()?,
        total: total.trim().parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::*;

    /// A list whose clock reads 1000, 2000, 3000 and on, one step for each stamp it takes, and
    /// how many changes it said.
    fn ticking() -> (Problems, Arc<AtomicUsize>) {
        let clock = AtomicU64::new(0);
        let problems = Problems::stamped_by(move || clock.fetch_add(1000, Ordering::SeqCst) + 1000);
        let told = Arc::new(AtomicUsize::new(0));
        {
            let told = Arc::clone(&told);
            problems.on_change(move || {
                told.fetch_add(1, Ordering::SeqCst);
            });
        }
        (problems, told)
    }

    /// Each problem's time and title, newest first.
    fn titles(problems: &Problems) -> Vec<(u64, String)> {
        problems
            .list()
            .into_iter()
            .map(|problem| (problem.at_ms, problem.what))
            .collect()
    }

    /// A config of `develop` whose two findings are heads as `afkd validate` writes them.
    fn findings(kept: bool) -> ConfigurationProblem {
        ConfigurationProblem {
            kind: ProblemKind::Config,
            lines: vec![
                "daemon.afk:4:3: error: unknown setting \"evrey\" for service(interval)".to_owned(),
                "jobs/ジョブ.afk:7:5: error: `sya` is not defined".to_owned(),
            ],
            kept,
        }
    }

    #[test]
    fn a_configurations_problem_keeps_its_time_while_its_lines_hold_and_goes_once_unnamed() {
        let (problems, told) = ticking();
        problems.set_configurations([("develop".to_owned(), findings(false))]);
        let [problem] = problems.list().try_into().unwrap();
        assert_eq!(
            problem,
            Problem {
                kind: ProblemKind::Config,
                at_ms: 1000,
                what: "The config of develop does not load".to_owned(),
                lines: findings(false).lines,
                configuration: Some("develop".to_owned()),
                service: None,
                instance: None,
                run: None,
                log: None,
            }
        );

        // The same word again changes nothing.
        problems.set_configurations([("develop".to_owned(), findings(false))]);
        assert_eq!(told.load(Ordering::SeqCst), 1, "no change, no word");
        assert_eq!(titles(&problems)[0].0, 1000);

        // Its last good config runs in its place: a line more, so it is dated anew.
        problems.set_configurations([("develop".to_owned(), findings(true))]);
        let [problem] = problems.list().try_into().unwrap();
        assert_eq!(problem.at_ms, 3000);
        assert_eq!(
            problem.lines.last().map(String::as_str),
            Some("It keeps running the save before.")
        );

        // A plugin of another configuration, beside it; then develop loads.
        let plugin = ConfigurationProblem {
            kind: ProblemKind::Plugin,
            lines: vec![
                "plugin `@acme/notes` could not be installed: no plugin named `@acme/notes` is \
                 listed in the index at https://afkd.sh/plugins.json"
                    .to_owned(),
            ],
            kept: false,
        };
        problems.set_configurations([
            ("develop".to_owned(), findings(true)),
            ("媒体-builds".to_owned(), plugin.clone()),
        ]);
        assert_eq!(
            titles(&problems),
            [
                (
                    4000,
                    "A plugin of 媒体-builds cannot be installed".to_owned()
                ),
                (3000, "The config of develop does not load".to_owned()),
            ]
        );
        problems.set_configurations([("媒体-builds".to_owned(), plugin)]);
        assert_eq!(
            titles(&problems),
            [(
                4000,
                "A plugin of 媒体-builds cannot be installed".to_owned()
            )]
        );
        assert_eq!(told.load(Ordering::SeqCst), 4);
        assert_eq!(problems.report().0, 4, "the version counts each change");
    }

    #[test]
    fn a_configuration_holds_its_first_twenty_lines_and_says_how_many_more() {
        let (problems, _) = ticking();
        let lines: Vec<String> = (1..=23)
            .map(|n| format!("daemon.afk:{n}:1: error: `x{n}` is not defined"))
            .collect();
        problems.set_configurations([(
            "develop".to_owned(),
            ConfigurationProblem {
                kind: ProblemKind::Config,
                lines,
                kept: false,
            },
        )]);
        let [problem] = problems.list().try_into().unwrap();
        assert_eq!(problem.lines.len(), 21);
        assert_eq!(
            problem.lines[19],
            "daemon.afk:20:1: error: `x20` is not defined"
        );
        assert_eq!(problem.lines[20], "and 3 more");
    }

    /// The place of `develop/builder.0`.
    fn builder() -> (String, String) {
        ("develop".to_owned(), "builder.0".to_owned())
    }

    #[test]
    fn a_failed_run_is_worded_by_its_count_and_a_crash_by_itself_and_an_ok_run_clears_it() {
        let (problems, told) = ticking();
        let log = "[builder.0] $ cargo test\n監視 failed".to_owned();
        problems.run_failed(
            "develop/builder.0",
            builder(),
            Some("260722-141802-card-IZBI0GeQ-1".to_owned()),
            RunEnd::Failed(1),
            "exit 1 in \"cargo test\"\n\n",
            Some(log.clone()),
        );
        let [problem] = problems.list().try_into().unwrap();
        assert_eq!(
            problem,
            Problem {
                kind: ProblemKind::Run,
                at_ms: 1000,
                what: "builder.0 failed".to_owned(),
                lines: vec!["exit 1 in \"cargo test\"".to_owned()],
                configuration: Some("develop".to_owned()),
                service: Some("builder".to_owned()),
                instance: Some("builder.0".to_owned()),
                run: Some("260722-141802-card-IZBI0GeQ-1".to_owned()),
                log: Some(log),
            }
        );
        let worded = |end: RunEnd| {
            problems.run_failed("develop/builder.0", builder(), None, end, "exit 1", None);
            problems.list()[0].what.clone()
        };
        assert_eq!(worded(RunEnd::Failed(2)), "builder.0 failed twice");
        assert_eq!(worded(RunEnd::Failed(3)), "builder.0 failed 3 times");
        assert_eq!(worded(RunEnd::Crashed), "builder.0 crashed");
        // The same crash said again, as the supervisor says it twice, changes nothing.
        let seen = told.load(Ordering::SeqCst);
        assert_eq!(worded(RunEnd::Crashed), "builder.0 crashed");
        assert_eq!(told.load(Ordering::SeqCst), seen);
        assert_eq!(problems.list().len(), 1, "one problem per instance");

        problems.run_ok("develop/triage");
        assert_eq!(told.load(Ordering::SeqCst), seen, "another's ok run");
        problems.run_ok("develop/builder.0");
        assert_eq!(problems.list(), Vec::<Problem>::new());
    }

    #[test]
    fn a_run_problem_of_a_service_no_longer_placed_goes() {
        let (problems, _) = ticking();
        for (service, instance) in [
            ("develop/builder.0", "builder.0"),
            ("develop/bosse.1", "bosse.1"),
            ("ops/deploy", "deploy"),
        ] {
            let (configuration, _) = service.split_once('/').unwrap();
            problems.run_failed(
                service,
                (configuration.to_owned(), instance.to_owned()),
                None,
                RunEnd::Crashed,
                "trigger loop faulted",
                None,
            );
        }
        problems.keep_placed(&BTreeSet::from([
            "develop/bosse".to_owned(),
            "develop/triage".to_owned(),
        ]));
        assert_eq!(
            titles(&problems),
            [(2000, "bosse.1 crashed".to_owned())],
            "a pool's copy stays with its pool"
        );
        problems.forget_machine();
        assert_eq!(problems.list(), Vec::<Problem>::new());
    }

    #[test]
    fn the_daemon_keeps_its_newest_twenty_errors_and_a_repeat_moves_to_its_new_time() {
        let (problems, _) = ticking();
        for n in 0..21 {
            problems.daemon_error(&format!("service develop/builder.{n}: abandoned"));
        }
        let listed = problems.list();
        assert_eq!(listed.len(), 20);
        assert_eq!(listed[0].what, "The daemon logged an error");
        assert_eq!(listed[0].lines, ["service develop/builder.20: abandoned"]);
        assert_eq!(listed[19].lines, ["service develop/builder.1: abandoned"]);

        problems.daemon_error("service develop/builder.5: abandoned");
        let listed = problems.list();
        assert_eq!(listed.len(), 20);
        assert_eq!(
            (listed[0].at_ms, listed[0].lines.as_slice()),
            (
                22_000,
                ["service develop/builder.5: abandoned".to_owned()].as_slice()
            )
        );
    }

    #[test]
    fn the_newest_comes_first_and_one_time_lists_by_kind_then_name() {
        let problems = Problems::stamped_by(|| 5000);
        problems.daemon_error("socket unavailable: Address in use");
        problems.measure_disk(
            Path::new("/srv/afkd/state"),
            DiskUse {
                free: 1_000_000_000,
                total: 20_000_000_000,
            },
        );
        problems.run_failed(
            "ops/deploy",
            ("ops".to_owned(), "deploy".to_owned()),
            Some("261117-152930-deploy-1".to_owned()),
            RunEnd::Failed(1),
            "exit 2",
            None,
        );
        problems.run_failed(
            "develop/builder.0",
            builder(),
            None,
            RunEnd::Failed(1),
            "exit 1",
            None,
        );
        problems.set_configurations([
            ("ops".to_owned(), findings(false)),
            (
                "develop".to_owned(),
                ConfigurationProblem {
                    kind: ProblemKind::Plugin,
                    lines: vec!["plugin `@acme/jobs` is not installed".to_owned()],
                    kept: true,
                },
            ),
        ]);
        // Only a failed run's problem names a run, and only when its run wrote a run dir.
        let order: Vec<(ProblemKind, Option<String>, Option<String>)> = problems
            .list()
            .into_iter()
            .map(|problem| (problem.kind, problem.configuration, problem.run))
            .collect();
        assert_eq!(
            order,
            [
                (ProblemKind::Config, Some("ops".to_owned()), None),
                (ProblemKind::Plugin, Some("develop".to_owned()), None),
                (ProblemKind::Run, Some("develop".to_owned()), None),
                (
                    ProblemKind::Run,
                    Some("ops".to_owned()),
                    Some("261117-152930-deploy-1".to_owned())
                ),
                (ProblemKind::Disk, None, None),
                (ProblemKind::Daemon, None, None),
            ]
        );
    }

    #[test]
    fn a_disk_is_nearly_full_from_ninety_percent_or_under_the_claim_floor_until_it_has_room() {
        let (problems, told) = ticking();
        let dir = Path::new("/srv/afkd/state");
        let gb = 1_000_000_000;
        problems.measure_disk(
            dir,
            DiskUse {
                free: 11 * gb,
                total: 200 * gb,
            },
        );
        let [problem] = problems.list().try_into().unwrap();
        assert_eq!(
            (
                problem.kind,
                problem.what.as_str(),
                problem.lines.as_slice()
            ),
            (
                ProblemKind::Disk,
                "Disk is 94 % full",
                ["/srv/afkd/state has 11 GB left. A build stops when it runs out.".to_owned()]
                    .as_slice()
            )
        );
        assert_eq!(problem.at_ms, 1000);

        // Fuller still: the words follow, the time stays when it became full.
        problems.measure_disk(
            dir,
            DiskUse {
                free: 9_500_000_000,
                total: 200 * gb,
            },
        );
        let [problem] = problems.list().try_into().unwrap();
        assert_eq!(
            (
                problem.what.as_str(),
                problem.lines[0].as_str(),
                problem.at_ms
            ),
            (
                "Disk is 95 % full",
                "/srv/afkd/state has 9.5 GB left. A build stops when it runs out.",
                1000
            )
        );

        // A small disk at a low percentage, under the floor a trigger claims by.
        problems.measure_disk(
            dir,
            DiskUse {
                free: 1_500_000_000,
                total: 4 * gb,
            },
        );
        assert_eq!(
            problems.list()[0].lines[0],
            "/srv/afkd/state has 1.5 GB left. A build stops when it runs out."
        );
        assert_eq!(problems.list()[0].what, "Disk is 62 % full");

        let seen = told.load(Ordering::SeqCst);
        problems.measure_disk(
            dir,
            DiskUse {
                free: 100 * gb,
                total: 200 * gb,
            },
        );
        assert_eq!(problems.list(), Vec::<Problem>::new(), "it has room");
        assert_eq!(told.load(Ordering::SeqCst), seen + 1);
        problems.measure_disk(
            dir,
            DiskUse {
                free: 100 * gb,
                total: 200 * gb,
            },
        );
        assert_eq!(told.load(Ordering::SeqCst), seen + 1, "still room: no word");
    }

    #[test]
    fn the_watch_measures_before_it_returns_and_stops_with_its_token() {
        let problems = Arc::new(Problems::new());
        let stop = StopToken::new();
        let watch = watch_disk(
            Arc::clone(&problems),
            PathBuf::from("/srv/afkd/state"),
            |_| {
                Ok(DiskUse {
                    free: 0,
                    total: 1_000_000_000,
                })
            },
            Arc::new(afkd_engine::testutil::FakeClock::new([])),
            stop.clone(),
        );
        assert_eq!(
            problems.list()[0].what,
            "Disk is 100 % full",
            "measured before the watch returned"
        );
        stop.stop();
        watch.join().expect("the watch ends");
    }

    #[test]
    fn the_test_seam_reads_free_then_total() {
        assert_eq!(
            test_disk_use("1000000000 20000000000"),
            Some(DiskUse {
                free: 1_000_000_000,
                total: 20_000_000_000
            })
        );
        assert_eq!(test_disk_use("1000000000"), None);
        assert_eq!(test_disk_use("lots 20"), None);
    }

    /// Set in the child process that
    /// [`a_panic_with_the_list_held_records_no_error_and_does_not_deadlock_its_hook`] re-runs
    /// itself as.
    const PANIC_HOOK_CHILD: &str = "AFKD_TEST_PROBLEMS_PANIC_HOOK_CHILD";

    #[test]
    fn a_panic_with_the_list_held_records_no_error_and_does_not_deadlock_its_hook() {
        if std::env::var_os(PANIC_HOOK_CHILD).is_some() {
            panic_hook_child();
            return;
        }
        // Re-run this test alone in a child process: a thread stuck inside a panic hook holds
        // std's hook lock, and libtest takes the hook once its tests are done, so a deadlock
        // would hang the whole test binary. The child is killed at the deadline instead.
        let name = concat!(
            module_path!(),
            "::a_panic_with_the_list_held_records_no_error_and_does_not_deadlock_its_hook"
        )
        .split_once("::")
        .unwrap()
        .1;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(PANIC_HOOK_CHILD, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let output = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            status.is_some_and(|status| status.success()),
            "the child failed or hung ({status:?}):\n{text}"
        );
        assert!(text.contains("1 passed"), "the child ran the test:\n{text}");
    }

    /// The child's half: a panic hook in the shape the daemon's log hands its errors on with,
    /// recording each panic among the problems, meets a panic of a thread that holds the list.
    fn panic_hook_child() {
        type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;
        const WORKER: &str = "problems-panic-hook";

        let problems = Arc::new(Problems::new());
        let previous: Arc<Hook> = Arc::new(std::panic::take_hook());
        let (hook_problems, hook_previous) = (Arc::clone(&problems), Arc::clone(&previous));
        std::panic::set_hook(Box::new(move |info| {
            if thread::current().name() == Some(WORKER) {
                hook_problems.daemon_error(&format!("panic: {info}"));
            } else {
                hook_previous(info);
            }
        }));

        let (tx, rx) = std::sync::mpsc::channel();
        let worker_problems = Arc::clone(&problems);
        let worker = thread::Builder::new()
            .name(WORKER.to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _held = worker_problems.slots();
                    panic!("a panic with the list held — 監視");
                }));
                let _ = tx.send(result.is_err());
            })
            .unwrap();

        // Fail before touching the hook again: while the worker is stuck inside the hook,
        // `take_hook` would never return.
        let caught = rx.recv_timeout(Duration::from_secs(10));
        assert_eq!(caught, Ok(true), "the panic hook deadlocked on the list");
        drop(std::panic::take_hook());
        std::panic::set_hook(
            Arc::into_inner(previous).expect("the test hook held the only other clone"),
        );
        worker.join().unwrap();

        // The panic is left to the log; the list, poisoned, still takes the next error.
        assert_eq!(problems.list(), Vec::<Problem>::new());
        problems.daemon_error("accept tcp: stopped (Too many open files)");
        assert_eq!(
            problems.list()[0].lines,
            ["accept tcp: stopped (Too many open files)"]
        );
    }
}
