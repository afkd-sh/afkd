//! The `watch` filesystem trigger: pure glob/ignore/event filtering plus the
//! trailing-debounce state machine, all engine-side and fakeable (ADR-0016 §3/§6).
//!
//! The [`FsWatch`] adapter is a **dumb source** of raw
//! `(path, kind)` events; this module owns *all* policy:
//!
//! - [`WatchFilter`] matches each raw [`PathEvent`] against the configured `events`
//!   (which [`EventKind`]s), `glob` (path filter, default everything at any depth),
//!   and `ignore` (exclusions) — a pure function of the event and the config.
//! - The [`WatchTrigger`]'s drive loop runs the **trailing-debounce** rule: each
//!   *matching* event opens (or re-arms) a quiet window, and the service runs
//!   **once** after `debounce` of quiet (a burst of saves collapses to one run).
//!   The quiet timer is the existing monotonic [`Clock`] —
//!   never the `WallClock` — so determinism and stop-responsiveness carry over.
//!
//! **The run is passed what changed.** Every event that passes the filter in the window
//! that fires a run is collected, and the run's context carries the paths as its
//! [`Payload::Changes`], so a v2 `on_run(run, changes)` reads them (lang-v2 §13.5): each
//! relative to the service's work dir when under it, else absolute, de-duplicated and
//! sorted. An operator forced run is passed none, and leaves an open window's paths for
//! that window's run.
//!
//! A source that cannot **start** ([`WatchOutcome::Failed`] — an absent or
//! unwatchable root at arm) ends the drive with [`DriveOutcome::Faulted`], so the
//! supervisor parks the service `Crashed` with the reason. The `Trigger::drive`
//! contract requires it: draining instead would leave the service looking armed and
//! healthy while it can never run.
//!
//! **No real filesystem is needed to test any of this.** A fake `FsWatch` emitting
//! scripted [`PathEvent`]s plus a `FakeClock` driving
//! the debounce wait exercise the whole filter + debounce + single-slot path,
//! exactly as `FakeClock` drives the interval trigger.
//!
//! ## How the debounce window is timed without a second seam
//!
//! [`FsWatch::next_events`] blocks until the
//! next batch (or a stop), with no timeout in the ADR-fixed signature. To bound that
//! block to the quiet window, the loop — while armed — watches `next_events` under a
//! **debounce-scoped child** of the run's [`StopToken`] (`stop.child()`) and arms a
//! one-shot `DebounceTimer` that waits `debounce` on the monotonic [`Clock`] and
//! then flips that child. A `next_events` returning `Interrupted` is disambiguated by
//! the real `stop`: a real-stop flip drains the loop; a child-only flip is the quiet
//! window elapsing, which runs. Each matching batch re-arms a fresh timer (resets
//! the window). The timer drives its wait on the **same injected `Clock`** the
//! interval trigger uses, so the whole thing stays deterministic under `FakeClock`
//! and a graceful shutdown cancels it promptly.
//!
//! ## §4 single-slot, no overlap — by construction, no cross-thread slot
//!
//! The drive loop is **single-threaded and synchronous**: `next_events → filter →
//! debounce → run_once → next_events`. Events that arrive *during* a synchronous
//! `run_once` are **buffered by the adapter's channel** and delivered on the next
//! `next_events`, where they are drained, debounced, and collapsed to **one**
//! follow-up run ([`RunSlot`]). Because the run is synchronous, no second run can
//! start while one is in flight, and no mark can be lost: the buffered events are
//! still there to read after the run returns. The [`RunSlot`] records the single
//! pending run honestly — it is the coalescing *state shape*; the no-overlap
//! *guarantee* comes from the synchronous loop, not from the slot being atomic
//! (it is not shared across threads here).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use afkd_config::glob_matches;

use crate::clock::{Clock, WaitOutcome};
use crate::context::RunContext;
use crate::fswatch::{EventKind, FsWatch, PathEvent, WatchOutcome};
use crate::payload::Payload;
use crate::run::{RunGate, RunSlot};
use crate::step::StepsRunner;
use crate::sync::StopToken;
use crate::trigger::DriveOutcome;

/// A validated `watch` filter: which event kinds run, which path globs match, and
/// which globs are ignored (ADR-0016 §3). All matching is pure and host-independent.
///
/// Defaults follow the DSL: `events` empty ⇒ every kind; `globs` empty ⇒ everything
/// at any depth; `ignores` empty ⇒ nothing excluded. A raw event **passes** when its
/// kind is allowed, its path matches some `glob`, and its path matches no `ignore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchFilter {
    /// Allowed event kinds (empty ⇒ all of create/modify/delete).
    events: Vec<EventKind>,
    /// Path globs that admit an event (empty ⇒ match everything, any depth).
    globs: Vec<String>,
    /// Path globs that exclude an event even if a `glob` admitted it.
    ignores: Vec<String>,
    /// The watched roots the relative `glob`/`ignore` patterns are anchored at: an
    /// event path is matched against the patterns after stripping the **longest**
    /// of these roots that is a prefix of it, so a `*.md` pattern means "top-level
    /// under the watched root" regardless of the absolute prefix the adapter
    /// reports. These are the resolved `paths` entries the adapter itself watches.
    ///
    /// A root may name a **file**, in which case the event path *is* the root and
    /// stripping leaves nothing; that event anchors on the root's own file name
    /// instead, so `paths "docs" "README.md"` + `glob "**/*.md"` matches both halves.
    roots: Vec<std::path::PathBuf>,
}

impl WatchFilter {
    /// Build a filter from the allowed kinds, the admitting globs, the ignore
    /// globs, and the watched `roots` the relative patterns are anchored at. Empty
    /// `events` means every kind; empty `globs` means everything at any depth.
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

    /// Whether a raw [`PathEvent`] passes the filter: its kind is allowed, its path
    /// matches some admitting `glob` (or there are none, ⇒ everything), and its path
    /// matches no `ignore`.
    pub fn passes(&self, event: &PathEvent) -> bool {
        self.kind_allowed(event.kind)
            && self.path_admitted(&event.path)
            && !self.path_ignored(&event.path)
    }

    /// Whether `kind` is in the allowed set (empty set ⇒ every kind).
    fn kind_allowed(&self, kind: EventKind) -> bool {
        self.events.is_empty() || self.events.contains(&kind)
    }

    /// Whether the path matches an admitting glob (none configured ⇒ everything).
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

    /// The event path made relative to the most specific watched root (so `*.md`
    /// anchors at the watched root, not the filesystem origin). Among `self.roots`,
    /// the **longest** one that is a prefix of `path` is stripped, so an event under
    /// a nested watched root (`/a/b` alongside `/a`) anchors at `/a/b`. A path
    /// outside every watched root is matched by its own string form unchanged.
    ///
    /// An event **on** a watched root strips to the empty path, which matches no
    /// pattern — the shape a root naming a *file* produces for every event about it.
    /// Such an event anchors on the root's own `file_name()` instead (and on the
    /// root's whole string form where it has none — `/`, or a root ending in `..`),
    /// so a file root reads exactly as that file would under its directory root.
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

/// Runs a service on filesystem change: *block on the source → filter → debounce a
/// burst to one run → run once → re-evaluate* (ADR-0016 §3/§6).
///
/// Owns the [`FsWatch`] source and the pure [`WatchFilter`], plus the monotonic
/// [`Clock`] used for the debounce quiet-window timer (an `Arc` so the one-shot
/// timer thread can share it — the same clock the interval trigger waits on). The
/// drive loop is single-threaded and synchronous, so runs never overlap and the
/// adapter's buffer makes the single-slot rule (§4) hold without a cross-thread slot.
pub struct WatchTrigger {
    source: Box<dyn FsWatch + Send + Sync>,
    filter: WatchFilter,
    debounce: Duration,
    /// The monotonic clock the debounce timer waits on.
    clock: Arc<dyn Clock + Send + Sync>,
    base: RunContext,
    /// The operator run-now gate (`[t]`): a `request` wakes an idle watch to run
    /// once, disambiguated from a real stop by the run-scoped child token.
    gate: RunGate,
}

impl WatchTrigger {
    /// The default quiet window when the config names none.
    pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(500);

    /// A watch trigger over `source`, filtering with `filter`, collapsing bursts
    /// over a `debounce` quiet window timed on `clock`, and building each run from
    /// `base`.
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
        }
    }

    /// Run the watch loop until `stop` is flipped (ADR-0016 §6). Each batch of raw
    /// events is filtered; a matching event opens (or re-arms) the debounce window;
    /// the service runs once the window is quiet, coalescing further mid-run events
    /// into the single [`RunSlot`].
    ///
    /// Returns [`DriveOutcome::Drained`] for every ordinary end, and
    /// [`DriveOutcome::Faulted`] when the source reports it could not start
    /// ([`WatchOutcome::Failed`]) — an unwatchable root is not something this loop can
    /// recover from, so the supervisor parks the service `Crashed` with the reason
    /// rather than leaving it armed and idle.
    fn run(&self, runner: &(dyn StepsRunner + Sync), stop: &StopToken) -> DriveOutcome {
        let mut slot = RunSlot::new();
        // `armed` is true while a debounce window is open: a matching event has
        // arrived and we are waiting for quiet.
        let mut armed = false;
        // The paths of the open window's matching events, the run's `changes`.
        let mut changes = BTreeSet::new();
        loop {
            if stop.is_stopped() {
                // A real stop drains a still-pending forced run — a shutdown is not a run.
                self.gate.take();
                return DriveOutcome::Drained;
            }
            // An operator `[t]` forced run (set between beats, in the UI-gate race, or
            // while a debounce window was open) runs once at the top of the beat and does
            // not disturb the (possibly still-armed) window.
            if self.gate.take() {
                let _ = runner.run_once(&self.run_context(Vec::new(), stop));
                continue;
            }
            if armed {
                let outcome = self.wait_armed(stop);
                if stop.is_stopped() {
                    // A real stop (propagated into the debounce child) drains the
                    // loop — a shutdown is not a quiet-window run.
                    self.gate.take();
                    return DriveOutcome::Drained;
                }
                match outcome {
                    // More events arrived before the window went quiet. A matching
                    // one resets the window (stay armed, re-arm a fresh timer) and joins
                    // its changes; a batch with no match leaves the window open (also
                    // stay armed).
                    WatchOutcome::Events(events) => {
                        self.collect(&events, &mut changes);
                    }
                    // The quiet timer elapsed with no new event: run once.
                    WatchOutcome::Interrupted => {
                        armed = false;
                        slot.mark();
                        let changes = std::mem::take(&mut changes).into_iter().collect();
                        if slot.take() {
                            let _ = runner.run_once(&self.run_context(changes, stop));
                        }
                    }
                    // The source died mid-window: end the drive with the fault, and
                    // do NOT treat the open window as quiet (a watcher that stopped
                    // watching is not evidence the tree settled).
                    WatchOutcome::Failed(reason) => {
                        self.gate.take();
                        return DriveOutcome::Faulted(reason);
                    }
                }
            } else {
                // Idle: block on the source under the gate's wake child so an operator
                // run wakes it at once (the child is flipped by `request`), while a real
                // stop still cascades in and drains.
                let wake = self.gate.begin_wait(stop);
                let outcome = self.source.next_events(&wake);
                self.gate.end_wait();
                match outcome {
                    WatchOutcome::Events(events) => {
                        if self.collect(&events, &mut changes) {
                            armed = true;
                        }
                        // A batch with no matching event leaves us idle (no window
                        // opened): loop back and block again.
                    }
                    WatchOutcome::Interrupted => {
                        // Distinguish a forced run (the wake child flipped, but not the
                        // real stop) from a real stop / the source draining: a run loops
                        // back so the top-of-loop `take` runs it; anything else ends the
                        // loop.
                        let forced = wake.is_stopped() && !stop.is_stopped();
                        if !forced {
                            self.gate.take();
                            return DriveOutcome::Drained;
                        }
                    }
                    // The source could not arm at all (an absent root, §9): fault the
                    // service rather than looping on a source that will never speak.
                    WatchOutcome::Failed(reason) => {
                        self.gate.take();
                        return DriveOutcome::Faulted(reason);
                    }
                }
            }
        }
    }

    /// Adds the path of each event in `batch` that passes the filter to `changes`, as
    /// the run is passed it: relative to the service's work dir when under it, else as
    /// the source reported it. Whether any passed.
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

    /// Block on the source under a debounce-scoped child stop a one-shot timer flips
    /// after `debounce` on the monotonic clock. Returns the source outcome; the
    /// timer is joined before returning. A real-stop flip propagates into the child,
    /// so the source returns `Interrupted` for *both* the quiet-timer and real-stop
    /// cases — the caller disambiguates by reading the real `stop`.
    fn wait_armed(&self, stop: &StopToken) -> WatchOutcome {
        let child = stop.child();
        let timer = DebounceTimer::arm(Arc::clone(&self.clock), self.debounce, child.clone());
        let outcome = self.source.next_events(&child);
        // Flip the child so a timer still waiting wakes and exits, then join it.
        child.stop();
        drop(timer);
        outcome
    }
}

/// A one-shot debounce timer: a thread that waits `debounce` on the monotonic
/// [`Clock`] then flips a debounce-scoped child [`StopToken`], so a `next_events`
/// blocked on that child returns `Interrupted` when the quiet window elapses.
///
/// Joining on drop keeps the loop from leaking a thread per debounce window. The
/// wait reuses the interruptible [`Clock::wait`], so flipping the child early (a new
/// matching batch, or a real stop) wakes the timer at once instead of waiting out
/// the full window — and so a `FakeClock` script drives the window deterministically.
struct DebounceTimer {
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DebounceTimer {
    /// Arm a one-shot timer that flips `child` after `debounce`, timing the wait on
    /// the shared monotonic `clock`. A `Clock::wait` that elapses means the window
    /// went quiet ⇒ flip the child so the blocked `next_events` returns
    /// `Interrupted` = "run"; an interrupted wait means the child was already
    /// flipped (a new batch or a real stop), so there is nothing to do.
    fn arm(clock: Arc<dyn Clock + Send + Sync>, debounce: Duration, child: StopToken) -> Self {
        let handle = std::thread::Builder::new()
            .name("afkd-watch-debounce".into())
            .spawn(move || {
                if clock.wait(debounce, &child) == WaitOutcome::Elapsed {
                    child.stop();
                }
            })
            .ok();
        Self { handle }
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
    fn drive(
        &self,
        runner: &(dyn StepsRunner + Sync),
        _clock: &dyn Clock,
        stop: &StopToken,
    ) -> DriveOutcome {
        // `watch` waits on its own (owned) `Arc<Clock>` for the debounce timer
        // thread (which needs a `Send` clock), so the supervisor's `&dyn Clock` is
        // unused here. They are the same real `SystemClock` in production; tests wire
        // a deterministic `FakeClock` into the trigger directly.
        self.run(runner, stop)
    }

    fn run_now(&self) {
        self.gate.request();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunToken;
    use crate::testutil::{
        CountingRunner, FakeClock, FakeFsWatch, ScriptRunner, Tick, WatchScript,
    };
    use crate::trigger::Trigger;
    use std::path::PathBuf;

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
            globs.iter().map(|s| s.to_string()).collect(),
            ignores.iter().map(|s| s.to_string()).collect(),
            vec!["/work"],
        )
    }

    /// Build a watch trigger over the scripted source, with the given filter, a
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

    // --- WatchFilter (pure) ------------------------------------------------

    #[test]
    fn empty_filter_admits_every_event() {
        let f = filter(vec![], &[], &[]);
        assert!(f.passes(&ev("/work/anything.txt", EventKind::Create)));
        assert!(f.passes(&ev("/work/deep/nested/file", EventKind::Delete)));
    }

    #[test]
    fn event_kind_filter_excludes_other_kinds() {
        let f = filter(vec![EventKind::Modify], &[], &[]);
        assert!(f.passes(&ev("/work/a.md", EventKind::Modify)));
        assert!(!f.passes(&ev("/work/a.md", EventKind::Create)));
        assert!(!f.passes(&ev("/work/a.md", EventKind::Delete)));
    }

    #[test]
    fn glob_filter_anchors_at_the_root() {
        // `*.md` matches a top-level file, not a nested one; `**/*.md` matches both.
        let top = filter(vec![], &["*.md"], &[]);
        assert!(top.passes(&ev("/work/readme.md", EventKind::Modify)));
        assert!(!top.passes(&ev("/work/docs/readme.md", EventKind::Modify)));

        let deep = filter(vec![], &["**/*.md"], &[]);
        assert!(deep.passes(&ev("/work/readme.md", EventKind::Modify)));
        assert!(deep.passes(&ev("/work/docs/readme.md", EventKind::Modify)));
    }

    #[test]
    fn event_matching_no_glob_is_ignored() {
        let f = filter(vec![], &["**/*.rs"], &[]);
        assert!(f.passes(&ev("/work/src/main.rs", EventKind::Modify)));
        // A `.md` change matches no admitting glob: filtered out.
        assert!(!f.passes(&ev("/work/notes.md", EventKind::Modify)));
    }

    #[test]
    fn ignore_excludes_an_otherwise_admitted_event() {
        let f = filter(vec![], &["**/*"], &["**/node_modules/**", "*.tmp"]);
        assert!(f.passes(&ev("/work/src/main.rs", EventKind::Modify)));
        assert!(!f.passes(&ev("/work/node_modules/dep/index.js", EventKind::Modify)));
        assert!(!f.passes(&ev("/work/build.tmp", EventKind::Create)));
    }

    #[test]
    fn filter_relative_handles_a_path_outside_the_root() {
        // A path not under the root is matched by its own form (strip_prefix fails).
        let f = filter(vec![], &["/elsewhere/*.md"], &[]);
        assert!(f.passes(&ev("/elsewhere/x.md", EventKind::Modify)));
    }

    #[test]
    fn top_level_glob_admits_a_direct_child_of_an_absolute_watched_root() {
        // The self-update scenario: watch an absolute dir, `glob "afkd"`, and the
        // reinstalled binary (a direct child) must be admitted — the glob is anchored
        // at the watched root, not the service root. Before the fix the filter was
        // anchored at the service root (default `.`), so the absolute event path never
        // stripped and `afkd` matched the full absolute string = never.
        let f = WatchFilter::new(
            vec![],
            vec!["afkd".to_string()],
            vec![],
            vec!["/home/marisa/.local/bin"],
        );
        assert!(f.passes(&ev("/home/marisa/.local/bin/afkd", EventKind::Modify)));
    }

    #[test]
    fn multi_paths_anchor_at_their_own_root_with_a_full_path_fallback() {
        // Each watched root anchors its own events; an event under a sub-directory of
        // a root fails a top-level glob, and an event outside every root falls back to
        // its full-path string.
        let f = WatchFilter::new(vec![], vec!["x".to_string()], vec![], vec!["/a", "/b"]);
        assert!(f.passes(&ev("/a/x", EventKind::Modify)), "anchored at /a");
        assert!(f.passes(&ev("/b/x", EventKind::Modify)), "anchored at /b");
        assert!(
            !f.passes(&ev("/a/sub/x", EventKind::Modify)),
            "top-level glob does not reach a nested file"
        );
        assert!(
            !f.passes(&ev("/c/x", EventKind::Modify)),
            "outside every root ⇒ full path \"/c/x\" ≠ \"x\""
        );
    }

    #[test]
    fn nested_watched_roots_anchor_at_the_longest_matching_prefix() {
        // With both `/a` and `/a/b` watched, an event under `/a/b` anchors at the
        // most specific (longest) root, so a top-level glob matches its direct child.
        let f = WatchFilter::new(vec![], vec!["x".to_string()], vec![], vec!["/a", "/a/b"]);
        assert!(
            f.passes(&ev("/a/b/x", EventKind::Modify)),
            "longest prefix /a/b wins ⇒ rel \"x\""
        );
        // Under `/a` only, the same top-level glob reaches its direct child but not a
        // nested one (which would need `/a/b` to be the anchor).
        assert!(f.passes(&ev("/a/x", EventKind::Modify)));
        assert!(!f.passes(&ev("/a/c/x", EventKind::Modify)));
    }

    /// A watched root may name a **file**, and every event about it *is* that root —
    /// stripping leaves the empty string, which matches no pattern. Such an event
    /// anchors on the root's own file name instead, which is what makes
    /// `paths "docs" "README.md"` + `glob "**/*.md"` run on the README half.
    ///
    /// The roots are the shipped flagship pair, under a unicode work dir: the two
    /// entries have different shapes (a directory and a file) and a shared prefix.
    #[test]
    fn an_event_on_a_watched_root_anchors_on_that_roots_file_name() {
        let dir = "/srv/données/docs";
        let readme = "/srv/données/README.md";
        let f = WatchFilter::new(
            vec![],
            vec!["**/*.md".to_string()],
            vec![],
            vec![dir, readme],
        );
        assert_eq!(f.relative(std::path::Path::new(readme)), "README.md");
        assert!(
            f.passes(&ev(readme, EventKind::Modify)),
            "the file half of `paths \"docs\" \"README.md\"` must run"
        );
        // The directory half is unaffected, at any depth.
        assert!(f.passes(&ev("/srv/données/docs/guide.md", EventKind::Modify)));
        assert!(f.passes(&ev("/srv/données/docs/sv/djup/älg.md", EventKind::Create)));
        // An event on the *directory* root now anchors on its own name too, which a
        // `**/*.md` glob rightly rejects (a directory called `docs` is not markdown).
        assert!(!f.passes(&ev(dir, EventKind::Modify)));
    }

    /// **Parity**: a file root and its directory root fold the same event to the same
    /// anchor. Adding `README.md` beside `docs`' parent must not change what a change
    /// to `README.md` matches against — otherwise a config would mean two things
    /// depending on which entry the longest-prefix rule happened to pick.
    #[test]
    fn a_file_root_anchors_an_event_exactly_as_its_directory_root_would() {
        let work = "/srv/données";
        let readme = "/srv/données/README.md";
        let globs = vec!["**/*.md".to_string()];
        let by_dir = WatchFilter::new(vec![], globs.clone(), vec![], vec![work]);
        let by_file = WatchFilter::new(vec![], globs.clone(), vec![], vec![work, readme]);
        for path in [readme, "/srv/données/CHANGELOG.md"] {
            let p = std::path::Path::new(path);
            assert_eq!(
                by_dir.relative(p),
                by_file.relative(p),
                "naming {path} as its own root must not change its anchor"
            );
        }
        // ...and the same holds through the public surface the anchor feeds.
        assert_eq!(
            by_dir.passes(&ev(readme, EventKind::Modify)),
            by_file.passes(&ev(readme, EventKind::Modify))
        );
    }

    /// A root with no `file_name()` — the filesystem origin, or one ending in `..` —
    /// falls back to the root's own string form rather than the empty anchor.
    #[test]
    fn a_root_with_no_file_name_anchors_on_its_own_string() {
        let f = WatchFilter::new(vec![], vec![], vec![], vec!["/", "/srv/données/.."]);
        assert_eq!(f.relative(std::path::Path::new("/")), "/");
        assert_eq!(
            f.relative(std::path::Path::new("/srv/données/..")),
            "/srv/données/.."
        );
        // A path *under* the origin root still strips normally.
        assert_eq!(f.relative(std::path::Path::new("/etc/hosts")), "etc/hosts");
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
                            // One timer per *armed* wait (the idle arming read spawns none): the two
                            // resets' timers are cut short by the next batch flipping the child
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
    fn an_event_matching_no_glob_does_not_run() {
        // A `.txt` change matches the `**/*.md` glob's complement: it never arms,
        // and the next batch is the interrupt that ends the loop → zero runs.
        let script = WatchScript::new()
            .events(vec![ev("/work/notes.txt", EventKind::Modify)])
            .interrupted();
        let (trigger, runner, stop) =
            trigger_with(script, filter(vec![], &["**/*.md"], &[]), [Tick::Elapsed]);
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(runner.runs(), 0, "a non-matching event must not run");
    }

    #[test]
    fn stop_during_an_idle_block_drains_promptly() {
        // The source returns Interrupted immediately (the stop seam at the source):
        // the loop ends with no run.
        let script = WatchScript::new().interrupted();
        let (trigger, runner, stop) =
            trigger_with(script, filter(vec![], &[], &[]), [Tick::Elapsed]);
        stop.stop();
        // A drain is a drain, never a fault: this kind never fails its own service.
        assert_eq!(
            trigger.drive(&runner, &FakeClock::new([]), &stop),
            DriveOutcome::Drained
        );
        assert_eq!(runner.runs(), 0);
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

    #[test]
    fn a_pending_forced_run_runs_once_at_the_top_of_the_beat() {
        // An operator `[t]` forced run on an idle watch service runs once, whatever
        // the filesystem does. A pre-`run_now()` is taken at the top of the first beat (before
        // any source read); the exhausted source then drains the loop. Exactly one run.
        let (trigger, runner, stop) = trigger_with(
            WatchScript::new().interrupted(),
            filter(vec![], &[], &[]),
            [],
        );
        trigger.run_now(); // operator pressed `t` before the loop parks
        trigger.drive(&runner, &FakeClock::new([]), &stop);
        assert_eq!(
            runner.runs(),
            1,
            "a forced run executes once with no filesystem event"
        );
    }

    #[test]
    fn a_forced_run_while_idle_blocked_wakes_and_runs_once() {
        // A run that arrives while the watch is BLOCKED on an idle source
        // read wakes it immediately (the gate flips the wait's child), and it runs once —
        // then the exhausted source drains. The idle read blocks on the wake child
        // (`.quiet()`) until the run from the other thread flips it.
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

        assert_eq!(
            runner.runs(),
            1,
            "an idle-blocked watch wakes on `[t]` and runs once"
        );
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
            DriveOutcome::Faulted(REASON.to_string())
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
            DriveOutcome::Faulted(REASON.to_string())
        );
        assert_eq!(runner.runs(), 0, "a dead watcher is not a quiet window");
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
                paths.iter().map(|p| p.to_string()).collect(),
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

    #[test]
    fn path_event_new_builds_the_carrier() {
        let e = PathEvent::new(PathBuf::from("/work/a"), EventKind::Create);
        assert_eq!(e.path, PathBuf::from("/work/a"));
        assert_eq!(e.kind, EventKind::Create);
    }
}
