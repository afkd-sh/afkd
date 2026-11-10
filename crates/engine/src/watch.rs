//! The `watch` filesystem trigger: pure glob/ignore/event filtering plus a
//! trailing-debounce state machine over a dumb [`FsWatch`] source. A burst of matching
//! events collapses to one run after `debounce` of quiet, and the run is passed the
//! changed paths as [`Payload::Changes`].
//!
//! [`FsWatch::next_events`] has no timeout, so while a window is open the loop blocks
//! under a debounce-scoped child of the run's [`StopToken`] that a one-shot timer flips
//! at the open window's deadline, `debounce` after its last matching batch, on the
//! monotonic [`Clock`]; the real `stop` tells a quiet window from a shutdown, and a timer
//! that cannot start faults the drive. The loop is synchronous, so events arriving mid-run
//! buffer in the adapter and collapse into one follow-up run, with no overlap and nothing
//! lost.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use afkd_lang::glob_matches;

use crate::clock::{Clock, WaitOutcome};
use crate::context::RunContext;
use crate::fswatch::{EventKind, FsWatch, PathEvent, WatchOutcome};
use crate::payload::Payload;
use crate::run::RunGate;
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::trigger::DriveOutcome;

/// A validated `watch` filter. A raw event passes when its kind is allowed, its path
/// matches some `glob`, and it matches no `ignore`; empty `events` or `globs` allow
/// everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchFilter {
    /// Allowed event kinds; empty allows all of them.
    events: Vec<EventKind>,
    /// Path globs that admit an event; empty matches everything at any depth.
    globs: Vec<String>,
    /// Path globs that exclude an event even if a `glob` admitted it.
    ignores: Vec<String>,
    /// The watched roots the relative patterns are anchored at: the longest root prefixing
    /// an event path is stripped, so `*.md` means top level under the root. An event on a
    /// file root anchors on that file's name, so a file root reads as it would under its
    /// directory.
    roots: Vec<std::path::PathBuf>,
}

impl WatchFilter {
    /// Builds a filter from the allowed kinds, the admitting and ignore globs, and the
    /// watched `roots` the patterns are anchored at.
    pub fn new(
        events: Vec<EventKind>,
        globs: Vec<String>,
        ignores: Vec<String>,
        roots: impl IntoIterator<Item = impl Into<std::path::PathBuf>>,
    ) -> Self {
        Self {
            events,
            globs,
            ignores,
            roots: roots.into_iter().map(Into::into).collect(),
        }
    }

    /// Whether a raw [`PathEvent`] passes the filter.
    #[must_use]
    pub fn passes(&self, event: &PathEvent) -> bool {
        self.kind_allowed(event.kind)
            && self.path_admitted(&event.path)
            && !self.path_ignored(&event.path)
    }

    /// Whether `kind` is in the allowed set.
    fn kind_allowed(&self, kind: EventKind) -> bool {
        self.events.is_empty() || self.events.contains(&kind)
    }

    /// Whether the path matches an admitting glob.
    fn path_admitted(&self, path: &std::path::Path) -> bool {
        if self.globs.is_empty() {
            return true;
        }
        let rel = self.relative(path);
        self.globs.iter().any(|g| glob_matches(g, &rel))
    }

    /// Whether the path matches an ignore glob.
    fn path_ignored(&self, path: &std::path::Path) -> bool {
        let rel = self.relative(path);
        self.ignores.iter().any(|g| glob_matches(g, &rel))
    }

    /// The event path relative to the longest watched root prefixing it, or its own string
    /// form outside every root. An event on a root strips to empty and matches nothing, so
    /// it anchors on the root's file name, or the root's whole form where it has none.
    fn relative(&self, path: &std::path::Path) -> String {
        self.roots
            .iter()
            .filter_map(|r| {
                path.strip_prefix(r)
                    .ok()
                    .map(|rel| (r.as_os_str().len(), r, rel))
            })
            .max_by_key(|(len, _, _)| *len)
            .map_or_else(
                || path.to_string_lossy().into_owned(),
                |(_, root, rel)| {
                    if rel.as_os_str().is_empty() {
                        root.file_name()
                            .unwrap_or_else(|| root.as_os_str())
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        rel.to_string_lossy().into_owned()
                    }
                },
            )
    }
}

/// Runs a service on filesystem change: block on the source, filter, debounce a burst to
/// one run, run once (ADR-0016).
pub struct WatchTrigger {
    source: Box<dyn FsWatch + Send + Sync>,
    filter: WatchFilter,
    debounce: Duration,
    /// The monotonic clock the debounce timer thread waits on.
    clock: Arc<dyn Clock + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`).
    gate: RunGate,
    /// The seam that starts each debounce timer's thread.
    spawn_timer: SpawnTimer,
}

impl std::fmt::Debug for WatchTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchTrigger")
            .field("filter", &self.filter)
            .field("debounce", &self.debounce)
            .field("base", &self.base)
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

impl WatchTrigger {
    /// The default quiet window when the config names none.
    pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(500);

    /// A watch trigger over `source`, filtering with `filter`, collapsing bursts over a
    /// `debounce` window timed on `clock`, building each run from `base`.
    pub fn new(
        source: Box<dyn FsWatch + Send + Sync>,
        filter: WatchFilter,
        debounce: Duration,
        clock: Arc<dyn Clock + Send + Sync>,
        base: RunContext,
    ) -> Self {
        Self {
            source,
            filter,
            debounce,
            clock,
            base,
            gate: RunGate::new(),
            spawn_timer,
        }
    }

    /// This trigger with each debounce timer started by `spawn`, so a test can make the start
    /// fail.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_timer_spawner(mut self, spawn: SpawnTimer) -> Self {
        self.spawn_timer = spawn;
        self
    }

    /// Adds each passing event's path to `changes`, relative to the work dir when under it;
    /// whether any passed.
    fn collect(&self, batch: &[PathEvent], changes: &mut BTreeSet<String>) -> bool {
        let mut any = false;
        for event in batch.iter().filter(|e| self.filter.passes(e)) {
            let path = event
                .path
                .strip_prefix(&self.base.working_dir)
                .ok()
                .filter(|rel| !rel.as_os_str().is_empty())
                .unwrap_or(&event.path);
            changes.insert(path.to_string_lossy().into_owned());
            any = true;
        }
        any
    }

    /// The base context of a run passed `changes`, under `stop`.
    fn run_context(&self, changes: Vec<String>, stop: &StopToken) -> RunContext {
        self.base
            .clone()
            .with_payload(Payload::Changes(changes))
            .with_stop(stop.clone())
    }

    /// Runs the open window once, passed its `changes`, and empties them.
    fn run_window(
        &self,
        changes: &mut BTreeSet<String>,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
    ) {
        let changes = std::mem::take(changes).into_iter().collect();
        let _ = runner.run_once(&self.run_context(changes, stop));
    }

    /// Blocks on the source for at most `left` under a debounce-scoped child stop the timer
    /// flips. A real stop propagates into the child too, so the caller disambiguates by
    /// reading `stop`. A timer that cannot start returns [`WatchOutcome::Failed`] without
    /// reading the source, since a window with no timer would never close.
    fn wait_armed(&self, stop: &StopToken, left: Duration) -> WatchOutcome {
        let child = stop.child();
        let timer = match DebounceTimer::arm(
            self.spawn_timer,
            Arc::clone(&self.clock),
            left,
            child.clone(),
        ) {
            Ok(timer) => timer,
            Err(err) => {
                return WatchOutcome::Failed(format!("cannot start the debounce timer: {err}"));
            }
        };
        let outcome = self.source.next_events(&child);
        child.stop();
        drop(timer);
        outcome
    }
}

/// Starts a debounce timer's thread running `body`; the thread spawn's error when it cannot.
type SpawnTimer = fn(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>;

/// Starts `body` on a thread of its own, named for the debounce timer it runs.
fn spawn_timer(body: Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("afkd-watch-debounce".into())
        .spawn(body)
}

/// A one-shot debounce timer: a thread that waits out the window's time left then flips a
/// child [`StopToken`]. Joined on drop, so no thread leaks per window; flipping the child
/// early wakes it at once.
struct DebounceTimer {
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DebounceTimer {
    /// Arms a timer, started by `spawn`, that flips `child` after `left` on `clock`; an
    /// interrupted wait means the child was already flipped, so there is nothing to do.
    ///
    /// # Errors
    ///
    /// The spawn's error when the timer's thread cannot start.
    fn arm(
        spawn: SpawnTimer,
        clock: Arc<dyn Clock + Send + Sync>,
        left: Duration,
        child: StopToken,
    ) -> std::io::Result<Self> {
        let handle = spawn(Box::new(move || {
            if clock.wait(left, &child) == WaitOutcome::Elapsed {
                child.stop();
            }
        }))?;
        Ok(Self {
            handle: Some(handle),
        })
    }
}

impl Drop for DebounceTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl crate::trigger::Trigger for WatchTrigger {
    /// Runs the watch loop until `stop` is flipped. A source or a debounce timer that cannot
    /// start ends it [`DriveOutcome::Faulted`], since the service could otherwise look armed
    /// and never run.
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        _clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // The supervisor's `&dyn Clock` is unused: the timer thread needs the owned
        // `Send` clock, and the window is measured on the clock it waits on. `deadline` is
        // the open window's end, `None` while idle.
        let mut deadline: Option<Instant> = None;
        // The open window's matching paths, the run's `changes`.
        let mut changes = BTreeSet::new();
        loop {
            if stop.is_stopped() {
                // A shutdown is not a run: drain a pending forced run.
                self.gate.take();
                return DriveOutcome::Drained;
            }
            // A forced run runs at the top of the beat without disturbing an open window.
            if self.gate.take() {
                let _ = runner.run_once(&self.run_context(Vec::new(), stop));
                continue;
            }
            if let Some(due) = deadline {
                let left = due.saturating_duration_since(self.clock.now());
                if left.is_zero() {
                    // Ignored batches carried the clock past the deadline: the window was
                    // quiet, so it runs without another read.
                    deadline = None;
                    self.run_window(&mut changes, runner, stop);
                    continue;
                }
                let outcome = self.wait_armed(stop, left);
                if stop.is_stopped() {
                    // A real stop drains the loop; a shutdown is not a quiet-window run.
                    self.gate.take();
                    return DriveOutcome::Drained;
                }
                match outcome {
                    // More events before the window went quiet: a matching batch starts the
                    // window again, and one the filter drops keeps its deadline.
                    WatchOutcome::Events(events) => {
                        if self.collect(&events, &mut changes) {
                            deadline = Some(self.clock.now() + self.debounce);
                        }
                    }
                    WatchOutcome::Interrupted => {
                        deadline = None;
                        self.run_window(&mut changes, runner, stop);
                    }
                    // A watcher that stopped watching is not evidence the tree settled, nor is a
                    // window whose timer could not start, so the open window does not run.
                    WatchOutcome::Failed(reason) => {
                        self.gate.take();
                        return DriveOutcome::Faulted(reason);
                    }
                }
            } else {
                // Idle: block under the gate's wake child, so an operator run wakes it at once.
                let wake = self.gate.begin_wait(stop);
                let outcome = self.source.next_events(&wake);
                self.gate.end_wait();
                match outcome {
                    WatchOutcome::Events(events) => {
                        if self.collect(&events, &mut changes) {
                            deadline = Some(self.clock.now() + self.debounce);
                        }
                    }
                    WatchOutcome::Interrupted => {
                        // The wake child flipped without the real stop: a forced run, which the
                        // top of the loop takes.
                        let forced = wake.is_stopped() && !stop.is_stopped();
                        if !forced {
                            self.gate.take();
                            return DriveOutcome::Drained;
                        }
                    }
                    // A source that will never speak faults the service rather than looping.
                    WatchOutcome::Failed(reason) => {
                        self.gate.take();
                        return DriveOutcome::Faulted(reason);
                    }
                }
            }
        }
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::context::RunToken;
    use crate::testutil::{
        CountingRunner, FakeClock, FakeFsWatch, ScriptRunner, Tick, WatchScript,
    };
    use crate::trigger::Trigger;

    fn base() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    fn ev(path: &str, kind: EventKind) -> PathEvent {
        PathEvent::new(path, kind)
    }

    /// A filter rooted at `/work` with the given kinds/globs/ignores.
    fn filter(events: Vec<EventKind>, globs: &[&str], ignores: &[&str]) -> WatchFilter {
        WatchFilter::new(
            events,
            globs.iter().map(ToString::to_string).collect(),
            ignores.iter().map(ToString::to_string).collect(),
            vec!["/work"],
        )
    }

    /// Builds a watch trigger over the scripted source, with the given filter, a
    /// short debounce, and a `FakeClock` whose ticks time each debounce window.
    fn trigger_with(
        script: WatchScript,
        filter: WatchFilter,
        clock_ticks: impl IntoIterator<Item = Tick>,
    ) -> (WatchTrigger, CountingRunner, StopToken) {
        let stop = StopToken::new();
        let source = Box::new(FakeFsWatch::new(script, stop.clone()));
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(FakeClock::new(clock_ticks));
        let trigger = WatchTrigger::new(source, filter, Duration::from_millis(5), clock, base());
        (trigger, CountingRunner::new(), stop)
    }

    /// A [`FakeClock`] whose `now` moves on by the time a [`PacedFsWatch`] has let pass, so
    /// a window's time left is measured against scripted arrival times.
    #[derive(Debug)]
    struct PacedClock {
        ticks: FakeClock,
        elapsed: Arc<Mutex<Duration>>,
    }

    impl Clock for PacedClock {
        fn now(&self) -> Instant {
            self.ticks.now() + *self.elapsed.lock().unwrap()
        }

        fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
            self.ticks.wait(dur, stop)
        }
    }

    /// A [`FakeFsWatch`] whose every read lets the next scripted pace pass on the shared
    /// clock, so each batch arrives at a scripted time.
    #[derive(Debug)]
    struct PacedFsWatch {
        inner: FakeFsWatch,
        paces: Mutex<VecDeque<Duration>>,
        elapsed: Arc<Mutex<Duration>>,
    }

    impl FsWatch for PacedFsWatch {
        fn next_events(&self, stop: &StopToken) -> WatchOutcome {
            let outcome = self.inner.next_events(stop);
            let pace = self.paces.lock().unwrap().pop_front().unwrap_or_default();
            *self.elapsed.lock().unwrap() += pace;
            outcome
        }
    }

    // --- WatchFilter (pure) ------------------------------------------------

    /// One row per filter: (label, kinds, globs, ignores, roots) and the events it admits
    /// or rejects. A glob anchors at the event's watched root: the longest matching root
    /// when roots nest, the root's own file name for an event on a root that names a file
    /// (or a directory), the root's own string for a root with no file name, and the full
    /// path for an event outside every root.
    #[test]
    fn the_filter_anchors_each_event_at_its_watched_root() {
        use EventKind::{Create, Delete, Modify};
        type Events = &'static [(&'static str, EventKind, bool)];
        type Globs = &'static [&'static str];
        type Row = (
            &'static str,
            &'static [EventKind],
            Globs,
            Globs,
            Globs,
            Events,
        );
        let rows: &[Row] = &[
            (
                "empty filter",
                &[],
                &[],
                &[],
                &["/work"],
                &[
                    ("/work/anything.txt", Create, true),
                    ("/work/deep/nested/file", Delete, true),
                ],
            ),
            (
                "kind filter",
                &[Modify],
                &[],
                &[],
                &["/work"],
                &[
                    ("/work/a.md", Modify, true),
                    ("/work/a.md", Create, false),
                    ("/work/a.md", Delete, false),
                ],
            ),
            (
                "top-level glob",
                &[],
                &["*.md"],
                &[],
                &["/work"],
                &[
                    ("/work/readme.md", Modify, true),
                    ("/work/docs/readme.md", Modify, false),
                    ("/work/notes.rs", Modify, false),
                ],
            ),
            (
                "deep glob",
                &[],
                &["**/*.md"],
                &[],
                &["/work"],
                &[
                    ("/work/readme.md", Modify, true),
                    ("/work/docs/readme.md", Modify, true),
                ],
            ),
            (
                "ignore",
                &[],
                &["**/*"],
                &["**/node_modules/**", "*.tmp"],
                &["/work"],
                &[
                    ("/work/src/main.rs", Modify, true),
                    ("/work/node_modules/dep/index.js", Modify, false),
                    ("/work/build.tmp", Create, false),
                ],
            ),
            (
                "outside the root matches its own form",
                &[],
                &["/elsewhere/*.md"],
                &[],
                &["/work"],
                &[("/elsewhere/x.md", Modify, true)],
            ),
            // The self-update scenario: watch an absolute dir, `glob "afkd"`, and the
            // reinstalled binary (a direct child) must be admitted: the glob is anchored
            // at the watched root, not the service root.
            (
                "absolute watched root",
                &[],
                &["afkd"],
                &[],
                &["/home/marisa/.local/bin"],
                &[("/home/marisa/.local/bin/afkd", Modify, true)],
            ),
            (
                "multi roots",
                &[],
                &["x"],
                &[],
                &["/a", "/b"],
                &[
                    ("/a/x", Modify, true),
                    ("/b/x", Modify, true),
                    ("/a/sub/x", Modify, false),
                    ("/c/x", Modify, false),
                ],
            ),
            (
                "nested roots take the longest prefix",
                &[],
                &["x"],
                &[],
                &["/a", "/a/b"],
                &[
                    ("/a/b/x", Modify, true),
                    ("/a/x", Modify, true),
                    ("/a/c/x", Modify, false),
                ],
            ),
            // The shipped flagship pair under a unicode work dir: `paths "docs"
            // "README.md"` + `glob "**/*.md"` runs on the README half; an event on the
            // *directory* root anchors on its own name, which `**/*.md` rejects.
            (
                "a file root",
                &[],
                &["**/*.md"],
                &[],
                &["/srv/données/docs", "/srv/données/README.md"],
                &[
                    ("/srv/données/README.md", Modify, true),
                    ("/srv/données/docs/guide.md", Modify, true),
                    ("/srv/données/docs/sv/djup/älg.md", Create, true),
                    ("/srv/données/docs", Modify, false),
                ],
            ),
        ];
        for (label, kinds, globs, ignores, roots, events) in rows {
            let to_strings = |xs: &[&str]| xs.iter().map(ToString::to_string).collect();
            let f = WatchFilter::new(
                kinds.to_vec(),
                to_strings(globs),
                to_strings(ignores),
                roots.to_vec(),
            );
            for (path, kind, passes) in *events {
                assert_eq!(
                    f.passes(&ev(path, *kind)),
                    *passes,
                    "{label}: {path} {kind:?}"
                );
            }
        }

        // The anchors themselves, for a file root and for roots with no file name.
        let relative = |roots: Vec<&str>, path: &str| {
            WatchFilter::new(vec![], vec![], vec![], roots).relative(std::path::Path::new(path))
        };
        let readme = "/srv/données/README.md";
        assert_eq!(
            relative(vec!["/srv/données/docs", readme], readme),
            "README.md"
        );
        assert_eq!(relative(vec!["/", "/srv/données/.."], "/"), "/");
        assert_eq!(
            relative(vec!["/", "/srv/données/.."], "/srv/données/.."),
            "/srv/données/.."
        );
        assert_eq!(relative(vec!["/"], "/etc/hosts"), "etc/hosts");
        // Parity: naming a file as its own root beside its directory's root must not
        // change its anchor, or a config would mean two things depending on which entry
        // the longest-prefix rule picked.
        for path in [readme, "/srv/données/CHANGELOG.md"] {
            assert_eq!(
                relative(vec!["/srv/données"], path),
                relative(vec!["/srv/données", readme], path),
                "{path}"
            );
        }
    }

    // --- WatchTrigger drive (filter + debounce + single-slot) --------------

    #[test]
    fn a_burst_collapses_to_one_run() {
        // Three matching batches arrive back-to-back while armed (each a "reset"),
        // then the quiet timer elapses → exactly ONE run, then the source drains.
        // The first three armed waits are interrupted by a NEW batch (the timer's
        // clock wait is cut short → UntilStop ticks); the fourth window goes quiet
        // (an Elapsed tick) and runs.
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // idle → arm (no timer)
            .events(vec![ev("/work/b.md", EventKind::Modify)]) // reset #1 (armed wait)
            .events(vec![ev("/work/c.md", EventKind::Modify)]) // reset #2 (armed wait)
            .quiet() // armed wait whose window goes quiet → run
            .interrupted(); // drain
                            // One timer per *armed* wait (the idle arming read spawns none): the
                            // two resets' timers are cut short by the next batch flipping the child
                            // (UntilStop wakes on that flip, no run); the third armed wait's window
                            // elapses (Elapsed → the timer flips the child = "run").
        let (trigger, runner, stop) = trigger_with(
            script,
            filter(vec![], &["**/*.md"], &[]),
            [Tick::UntilStop, Tick::UntilStop, Tick::Elapsed],
        );
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1, "a burst collapses to exactly one run");
    }

    #[test]
    fn events_during_a_run_coalesce_to_one_follow_up_run() {
        // Single-slot no-overlap (§4): a first matching burst runs once; while that
        // run is "in flight" the adapter buffers more matching events, which the
        // next idle read drains and debounces into exactly ONE follow-up run. The
        // last run is never dropped. The fake delivers the buffered batch right
        // after the first run, then a quiet window, then drains.
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // arm
            .quiet() // run #1
            .events(vec![ev("/work/b.md", EventKind::Modify)]) // buffered-during-run → arm
            .quiet() // run #2 (the follow-up)
            .interrupted();
        let (trigger, runner, stop) = trigger_with(
            script,
            filter(vec![], &["**/*.md"], &[]),
            [Tick::Elapsed, Tick::Elapsed],
        );
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(
            runner.runs(),
            2,
            "events during a run produce exactly one follow-up; none dropped"
        );
    }

    #[test]
    fn a_non_matching_batch_while_armed_keeps_waiting() {
        // While armed, a batch with no matching event neither runs nor disarms; the
        // following quiet window runs once.
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // arm
            .events(vec![ev("/work/skip.txt", EventKind::Modify)]) // no match: stays armed
            .quiet() // run
            .interrupted();
        let (trigger, runner, stop) = trigger_with(
            script,
            filter(vec![], &["**/*.md"], &[]),
            [Tick::UntilStop, Tick::Elapsed],
        );
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn real_stop_while_armed_drains_without_running() {
        // While armed and waiting out the window, a real stop arrives: the loop must
        // drain and NOT run (a real shutdown is not a quiet-window run). The
        // scripted source flips the real stop then returns Interrupted.
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // arm
            .stop_then_interrupted(); // the armed wait sees a real stop
        let (trigger, runner, stop) =
            trigger_with(script, filter(vec![], &["**/*.md"], &[]), [Tick::UntilStop]);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 0, "a real stop while armed does not run");
    }

    /// An operator `[t]` forced run on an idle watch service runs once, whatever the
    /// filesystem does, then the exhausted source drains the loop. Leg 1: a run pending
    /// before the loop parks is taken at the top of the first beat, before any source
    /// read, unless a real stop drains it first. Leg 2: a run arriving while the watch is
    /// BLOCKED on an idle source read wakes it immediately (the gate flips the wait's
    /// child).
    #[test]
    fn a_forced_run_runs_once() {
        let (trigger, runner, stop) = trigger_with(
            WatchScript::new().interrupted(),
            filter(vec![], &[], &[]),
            [],
        );
        trigger.run_now(); // operator pressed `t` before the loop parks
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 1, "pending at arm: one run with no event");

        // A real stop drains a still-pending forced run: a shutdown is not a run.
        let (trigger, runner, stop) = trigger_with(
            WatchScript::new().interrupted(),
            filter(vec![], &[], &[]),
            [],
        );
        trigger.run_now();
        stop.stop();
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0, "a stop drains the pending run");

        // The idle read blocks on the wake child (`.quiet()`) until the run from this
        // thread flips it.
        let stop = StopToken::new();
        let source = Box::new(FakeFsWatch::new(WatchScript::new().quiet(), stop.clone()));
        let blocked = source.entered();
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(FakeClock::new([]));
        let trigger = Arc::new(WatchTrigger::new(
            source,
            filter(vec![], &[], &[]),
            Duration::from_millis(5),
            clock,
            base(),
        ));
        let runner = Arc::new(CountingRunner::new());

        let t = Arc::clone(&trigger);
        let r = Arc::clone(&runner);
        let s = stop.clone();
        let driver = std::thread::spawn(move || t.drive(r.as_ref(), &FakeClock::new([]), &s));
        // Block until the source read has provably parked, so the run below lands
        // *during* the idle block rather than merely after a guessed pause.
        blocked.wait();
        trigger.run_now();
        driver.join().unwrap();
        assert_eq!(runner.runs(), 1, "woke while blocked: one run");
    }

    /// A source that cannot **start** faults the service rather than draining it: the
    /// `Trigger::drive` contract's whole point ("must **not** simply return `Drained`:
    /// that leaves the service looking healthy while it does nothing"). The reason is
    /// carried through verbatim, so the supervisor's fault line names the real path.
    #[test]
    fn a_source_that_cannot_arm_faults_the_drive() {
        const REASON: &str =
            "cannot watch `/srv/données/docs`: No such file or directory (os error 2)";
        let (trigger, runner, stop) = trigger_with(
            WatchScript::new().failed(REASON),
            filter(vec![], &["**/*.md"], &[]),
            [],
        );
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Faulted(REASON.to_owned())
        );
        assert_eq!(runner.runs(), 0, "a source that never armed cannot run");
    }

    /// The same fault from an **armed** window: a watcher that dies mid-debounce must
    /// not be mistaken for the window going quiet (which would run a service whose
    /// watch is gone). It ends the drive as a fault, with no run.
    #[test]
    fn a_source_that_dies_mid_window_faults_without_running() {
        const REASON: &str =
            "cannot watch `/srv/données/README.md`: Permission denied (os error 13)";
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // arm the window
            .failed(REASON); // ...and the source dies inside it
        let (trigger, runner, stop) =
            trigger_with(script, filter(vec![], &["**/*.md"], &[]), [Tick::UntilStop]);
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Faulted(REASON.to_owned())
        );
        assert_eq!(runner.runs(), 0, "a dead watcher is not a quiet window");
    }

    /// A debounce timer that cannot start, a thread spawn refused at the process's or the
    /// cgroup's thread limit, faults the drive with the spawn's own error: the open window
    /// would otherwise wait with no timer to close it. The window does not run. The armed read
    /// returns at once, so a drive that swallowed the error runs the window and drains rather
    /// than hanging.
    #[test]
    fn a_debounce_timer_that_cannot_start_faults_without_running() {
        // Linux's `EAGAIN`, what a spawn past `RLIMIT_NPROC` or a cgroup's `pids.max` returns.
        const EAGAIN: i32 = 11;
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // arm the window
            .interrupted(); // the armed read, which a timer that cannot start never reaches
        let (trigger, runner, stop) = trigger_with(script, filter(vec![], &["**/*.md"], &[]), []);
        let trigger =
            trigger.with_timer_spawner(|_| Err(std::io::Error::from_raw_os_error(EAGAIN)));
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Faulted(format!(
                "cannot start the debounce timer: {}",
                std::io::Error::from_raw_os_error(EAGAIN)
            ))
        );
        assert_eq!(runner.runs(), 0, "a window with no timer does not run");
    }

    /// A batch the filter drops leaves the open window's deadline where it is, so the next
    /// armed wait is for the time left, while a matching batch moves it to a full `debounce`
    /// from its arrival. A steady writer under an ignored dir then cannot hold a pending run
    /// back. Ignored batches that carry the clock to the deadline end the window: it runs at
    /// once, with no further read.
    #[test]
    fn an_ignored_batch_keeps_the_open_windows_deadline() {
        let ms = Duration::from_millis;
        let script = WatchScript::new()
            .events(vec![ev("/work/a.md", EventKind::Modify)]) // t=0: arm, due 50
            .events(vec![ev("/work/target/x.log", EventKind::Modify)]) // t=10: glob drops it
            .events(vec![ev("/work/target/doc/out.md", EventKind::Create)]) // t=20: ignored
            .events(vec![ev("/work/docs/b.md", EventKind::Modify)]) // t=30: due 80
            .events(vec![ev("/work/target/x.log", EventKind::Modify)]) // t=40
            .quiet() // t=80: run #1
            .events(vec![ev("/work/c.md", EventKind::Create)]) // t=80: arm, due 130
            .events(vec![ev("/work/target/x.log", EventKind::Modify)]) // t=130: run #2
            .interrupted();
        let paces = [0, 10, 10, 10, 10, 40, 0, 50, 0].map(ms);
        let stop = StopToken::new();
        let elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let source = Box::new(PacedFsWatch {
            inner: FakeFsWatch::new(script, stop.clone()),
            paces: Mutex::new(paces.into()),
            elapsed: Arc::clone(&elapsed),
        });
        let clock = Arc::new(PacedClock {
            ticks: FakeClock::new([
                Tick::UntilStop,
                Tick::UntilStop,
                Tick::UntilStop,
                Tick::UntilStop,
                Tick::Elapsed,
                Tick::UntilStop,
            ]),
            elapsed,
        });
        let trigger = WatchTrigger::new(
            source,
            filter(vec![], &["**/*.md"], &["target/**"]),
            ms(50),
            Arc::clone(&clock) as Arc<dyn Clock + Send + Sync>,
            base(),
        );
        let runner = ScriptRunner::proceeding();
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(
            clock.ticks.waits(),
            [50, 40, 30, 50, 40, 50].map(ms),
            "each armed wait is for the open window's time left"
        );
        let passed: Vec<Option<Payload>> = runner.seen().into_iter().map(|c| c.payload).collect();
        assert_eq!(
            passed,
            [
                Some(Payload::Changes(vec!["a.md".into(), "docs/b.md".into()])),
                Some(Payload::Changes(vec!["c.md".into()])),
            ]
        );
    }

    /// The run is passed the paths that passed the filter in its window: relative to the
    /// work dir under it, absolute outside it, de-duplicated and sorted. A forced run is
    /// passed none, and leaves the open window's paths for that window's run.
    #[test]
    fn a_run_is_passed_the_windows_matching_changes() {
        let script = WatchScript::new()
            .events(vec![
                ev("/work/src/a b.rs", EventKind::Modify),
                ev("/work/target/debug/out", EventKind::Modify), // ignored
            ]) // idle → arm
            .events(vec![
                ev("/work/src/a b.rs", EventKind::Modify), // again: one entry
                ev("/work/docs/日本.md", EventKind::Create),
                ev("/elsewhere/x", EventKind::Delete),
            ]) // reset
            .quiet() // run #1
            .events(vec![ev("/work/src/it's.rs", EventKind::Modify)]) // arm
            .quiet() // run #2
            .interrupted();
        let stop = StopToken::new();
        let source = Box::new(FakeFsWatch::new(script, stop.clone()));
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(FakeClock::new([
            Tick::UntilStop,
            Tick::Elapsed,
            Tick::Elapsed,
        ]));
        let trigger = WatchTrigger::new(
            source,
            WatchFilter::new(
                vec![],
                vec![],
                vec!["target/**".into()],
                vec!["/work", "/elsewhere"],
            ),
            Duration::from_millis(5),
            clock,
            base(),
        );
        let runner = ScriptRunner::proceeding();
        trigger.run_now(); // a forced run first: passed nothing
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        let passed: Vec<Option<Payload>> = runner.seen().into_iter().map(|c| c.payload).collect();
        let changes = |paths: &[&str]| {
            Some(Payload::Changes(
                paths.iter().map(ToString::to_string).collect(),
            ))
        };
        assert_eq!(
            passed,
            [
                changes(&[]),
                changes(&["/elsewhere/x", "docs/日本.md", "src/a b.rs"]),
                changes(&["src/it's.rs"]),
            ]
        );
    }
}
