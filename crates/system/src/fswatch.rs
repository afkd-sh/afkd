//! The real [`FsWatch`] adapter: a raw filesystem-event source over a vendor
//! file-watch crate (ADR-0016 §6/§7).
//!
//! This is the **only** place in the system that names a file-watch library. The
//! engine defines the [`FsWatch`] port and owns *all* policy — the `watch` trigger's
//! glob/ignore/event filter and the trailing-debounce state machine
//! ([`afkd_engine::watch`]). This adapter is the **dumb source**: it watches the
//! fixed roots, turns the OS's finer event taxonomy into the engine's coarse
//! [`PathEvent`] (`create`/`modify`/`delete`), and applies **no** filtering. Roots
//! and recursion are fixed at construction; the engine only asks "what changed
//! next?" and this answers.
//!
//! The chosen library is **notify**: a maintained, cross-platform watcher
//! (inotify/kqueue/FSEvents/ReadDirectoryChanges) behind one API. It is named
//! nowhere else — `engine`/`config` carry the paths and event kinds as OS-free data.
//!
//! ## Rename-over-temp / atomic save (ADR-0016 §9)
//!
//! Editors save by writing a temp file and renaming it over the target. The OS
//! reports that as a rename whose *destination* is the watched file. If the adapter
//! surfaced it as a raw `create`+`delete` pair, a `watch` configured for `events
//! modify` would miss the save entirely. So the normalization here maps a rename's
//! **destination** path to a [`EventKind::Modify`] of the target (a rename's
//! *source* path — the temp that vanished — maps to `Delete`, which a default
//! "all events" filter still sees but a `modify`-only filter correctly ignores).
//! All other create/remove/data-modify events map to the obvious coarse kind.
//!
//! ## Stop at the source (ADR-0016 §6)
//!
//! [`SystemFsWatch::next_events`] blocks for the next batch on a channel the
//! watcher callback feeds, waking in short polls to honour the [`StopToken`]: a
//! flipped token returns [`WatchOutcome::Interrupted`] promptly so a watching
//! service drains under shutdown. Events that arrive while the engine is busy
//! running a fire are **buffered in the channel** and delivered on the next call,
//! so the synchronous drive loop never loses an event it did not get to read
//! (the single-slot rule, §4, builds on this).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::{ModifyKind, RenameMode};
use notify::{Config, Event, EventKind as NotifyKind, RecommendedWatcher, RecursiveMode, Watcher};

use afkd_engine::fswatch::{EventKind, FsWatch, PathEvent, WatchOutcome};
use afkd_engine::log::{stdio_sink, LogSink, LogStream};
use afkd_engine::sync::StopToken;

/// How long a blocked [`SystemFsWatch::next_events`] parks between stop checks, so a
/// flipped [`StopToken`] is honoured promptly without busy-spinning the CPU.
const STOP_POLL: Duration = Duration::from_millis(50);

/// A real [`FsWatch`] over the maintained `notify` crate: watches a fixed set of
/// roots recursively and yields raw, coarse [`PathEvent`]s, applying no filtering.
///
/// The watcher feeds a channel from its own callback thread; `next_events` drains
/// the channel (blocking on the receiver, waking to poll the stop token). The
/// [`RecommendedWatcher`] is held so dropping this struct stops the OS watch.
pub struct SystemFsWatch {
    /// Held to keep the OS watch alive for this source's lifetime (drop = unwatch).
    /// `notify`'s watcher is not `Sync`; the receiver side is the only thing read.
    _watcher: RecommendedWatcher,
    /// The receiving end of the watcher → engine event channel, behind a `Mutex` so
    /// the source is `Sync` (the supervisor holds the trigger across a scoped thread).
    rx: Mutex<Receiver<PathEvent>>,
}

impl SystemFsWatch {
    /// Watch `roots` recursively, yielding raw coarse [`PathEvent`]s. Each root is
    /// added to one shared watcher; a root that cannot be watched (absent, or a
    /// permission fault) is reported as an error so the arm-time wiring can refuse a
    /// watch over a non-existent tree (ADR-0016 §9). Recursion is fixed here — depth
    /// is expressed by the engine's `glob`, never a `recursive` knob.
    pub fn new(roots: &[PathBuf]) -> Result<Self, FsWatchError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = RecommendedWatcher::new(forward_to(tx), Config::default())
            .map_err(|e| FsWatchError::new(Path::new(""), e.to_string()))?;
        for root in roots {
            watcher
                .watch(root, RecursiveMode::Recursive)
                .map_err(|e| FsWatchError::new(root, e.to_string()))?;
        }
        Ok(Self {
            _watcher: watcher,
            rx: Mutex::new(rx),
        })
    }
}

/// A [`FsWatch`] that defers building its [`SystemFsWatch`] until the first
/// `next_events` call — i.e. until the service's trigger **arms** under the
/// supervisor's drive loop (ADR-0016 §9).
///
/// This is the home of the **arm-time absent-root check**. The hermetic config
/// `validate` (ADR-0010) must not touch the filesystem, and `run`/`validate` share
/// the one `build_services` construction, so the watched-root existence check
/// cannot live in the trigger factory (it would break offline validate and reject a
/// config whose roots are simply absent on the validating host). Deferring the real
/// watcher's construction to arm time — reached only by `run`, never by `validate`
/// — puts the check exactly where it belongs: a service whose root is absent at arm
/// reports the fault once and drains (no fire), while validate stays FS-free.
///
/// Note: the **lazy/arm-time placement** of the absent-root check
/// (and reporting it via `eprintln!` at arm, matching the supervisor's
/// init/cleanup-failure reporting) is a design choice for the open question in
/// ADR-0016 §9 ("missing `watch` root: load-time error vs arm-time"). It is lean —
/// no new public error path through `drive`, which returns `()`.
pub struct LazyFsWatch {
    /// The roots to watch, captured at construction (FS-free).
    roots: Vec<PathBuf>,
    /// The built source, made on first `next_events`. `None` = not yet built;
    /// `Some(Some)` = watching; `Some(None)` = the arm-time build failed (drain).
    /// Held as an `Arc` so a clone is taken out from under the lock before the
    /// (blocking) read, keeping the build mutex free during the wait.
    inner: Mutex<Option<Option<std::sync::Arc<SystemFsWatch>>>>,
    /// Where the arm-time "cannot arm the file watcher" diagnostic goes (ADR-0027).
    /// This fires at run time on a worker thread, inside the supervisor's drive loop —
    /// which in interactive mode runs inside `ratatui`'s alternate screen, so a raw
    /// `eprintln!` here would corrupt the frame. Routing it through the per-service
    /// [`LogSink`] sends it to that service's scrollback under a capturing sink; the
    /// default [`StdioSink`](afkd_engine::log::StdioSink) writes it to the console
    /// byte-for-byte (the old `eprintln!` line + trailing newline) under headless `run`.
    sink: Arc<dyn LogSink>,
}

impl LazyFsWatch {
    /// A lazy watcher over `roots` whose arm-time diagnostic prints to the console via
    /// the default [`StdioSink`](afkd_engine::log::StdioSink); the OS watch is built
    /// on the first `next_events` (arm time), not now (so config `validate` stays
    /// FS-free). Used by headless callers and tests that do not capture output.
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self::with_sink(roots, stdio_sink())
    }

    /// A lazy watcher over `roots` routing its arm-time diagnostic through `sink`
    /// (ADR-0027): the interactive front-end passes a capturing sink so the
    /// "cannot arm" line lands in the service's scrollback rather than the alternate
    /// screen; headless `run` passes the default console sink.
    pub fn with_sink(roots: Vec<PathBuf>, sink: Arc<dyn LogSink>) -> Self {
        Self {
            roots,
            inner: Mutex::new(None),
            sink,
        }
    }

    /// Build (once) and return the source clone, or `None` if the arm-time build
    /// failed (an absent root, §9 — reported once through the sink). Takes the build
    /// lock only for the build/clone, never across the blocking read.
    fn armed(&self) -> Option<std::sync::Arc<SystemFsWatch>> {
        let mut held = lock(&self.inner);
        if held.is_none() {
            *held = Some(match SystemFsWatch::new(&self.roots) {
                Ok(source) => Some(std::sync::Arc::new(source)),
                Err(e) => {
                    // Routed through the sink (ADR-0027): byte-for-byte the old
                    // `eprintln!` under the default StdioSink, captured off the
                    // alternate screen under an interactive sink. NEVER a raw
                    // terminal write.
                    self.sink.write_line(
                        LogStream::Stderr,
                        format!(
                            "watch: cannot arm the file watcher, this service will not fire: {e}\n"
                        )
                        .as_bytes(),
                    );
                    None
                }
            });
        }
        held.as_ref().and_then(|o| o.clone())
    }
}

impl FsWatch for LazyFsWatch {
    fn next_events(&self, stop: &StopToken) -> WatchOutcome {
        // Build on the first call — the arm point, reached only by `run` (never by
        // hermetic `validate`). A failed build drains every call with no fire.
        match self.armed() {
            Some(source) => source.next_events(stop),
            None => WatchOutcome::Interrupted,
        }
    }
}

impl FsWatch for SystemFsWatch {
    fn next_events(&self, stop: &StopToken) -> WatchOutcome {
        let rx = lock(&self.rx);
        loop {
            if stop.is_stopped() {
                return WatchOutcome::Interrupted;
            }
            // Block until the next event, waking every STOP_POLL to re-check stop.
            match rx.recv_timeout(STOP_POLL) {
                Ok(first) => {
                    // Drain whatever else is already buffered so the engine sees a
                    // whole burst as one batch (it still debounces); never empty.
                    let mut batch = vec![first];
                    while let Ok(next) = rx.try_recv() {
                        batch.push(next);
                    }
                    return WatchOutcome::Events(batch);
                }
                // No event this window: loop and re-check the stop token.
                Err(RecvTimeoutError::Timeout) => continue,
                // The watcher dropped its sender (watch ended): drain like a stop.
                Err(RecvTimeoutError::Disconnected) => return WatchOutcome::Interrupted,
            }
        }
    }
}

/// Build the `notify` event callback: translate each OK event into zero or more
/// coarse [`PathEvent`]s and push them onto `tx`. A watcher-side error is dropped
/// (the source is best-effort; a fatal watch failure surfaces as a disconnected
/// channel, which `next_events` treats as a drain).
fn forward_to(tx: Sender<PathEvent>) -> impl Fn(notify::Result<Event>) + Send + 'static {
    move |res| {
        if let Ok(event) = res {
            for pe in coarsen(&event) {
                // A receiver gone (the source dropped) ends forwarding silently.
                if tx.send(pe).is_err() {
                    return;
                }
            }
        }
    }
}

/// Translate one `notify` [`Event`] into the engine's coarse [`PathEvent`]s — the
/// sole event-taxonomy normalization (ADR-0016 §6/§9). One OS event may touch
/// several paths (e.g. a rename carries both ends), so this yields a small `Vec`.
///
/// The rename-over-temp normalization lives here: a rename's **destination**
/// ([`RenameMode::To`]) becomes a [`EventKind::Modify`] of the target (an atomic
/// editor save surfaces as a `modify`, not a `create`); a rename's **source**
/// ([`RenameMode::From`]) becomes a [`EventKind::Delete`]. A [`RenameMode::Both`]
/// event carries `[from, to]` in order, so the first path is the delete and the
/// second the modify.
fn coarsen(event: &Event) -> Vec<PathEvent> {
    let kinds: Vec<EventKind> = match event.kind {
        NotifyKind::Create(_) => return one(&event.paths, EventKind::Create),
        NotifyKind::Remove(_) => return one(&event.paths, EventKind::Delete),
        NotifyKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            return one(&event.paths, EventKind::Modify)
        }
        NotifyKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            return one(&event.paths, EventKind::Delete)
        }
        NotifyKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            // `[from, to]`: the temp vanished (delete), the target changed (modify).
            event
                .paths
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    if i == 0 {
                        EventKind::Delete
                    } else {
                        EventKind::Modify
                    }
                })
                .collect()
        }
        // Any other modify (data write, metadata, an unspecified rename) is a
        // content change of the touched path(s).
        NotifyKind::Modify(_) => return one(&event.paths, EventKind::Modify),
        // Access / Other / Any: not a create/modify/delete the engine fires on.
        _ => return Vec::new(),
    };
    event
        .paths
        .iter()
        .zip(kinds)
        .map(|(p, k)| PathEvent::new(p.clone(), k))
        .collect()
}

/// One coarse [`PathEvent`] of `kind` per path in `paths` (most OS events touch a
/// single path; a few carry more).
fn one(paths: &[PathBuf], kind: EventKind) -> Vec<PathEvent> {
    paths
        .iter()
        .map(|p| PathEvent::new(p.clone(), kind))
        .collect()
}

/// Lock a mutex, recovering the guard if a previous holder panicked. The receiver
/// behind it carries no torn invariant, so recovering is correct.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A failure to begin watching a root (absent path, permission, or watcher setup) —
/// surfaced so the arm-time wiring can refuse a `watch` over a non-existent tree
/// (ADR-0016 §9), since the hermetic config `validate` cannot touch the filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsWatchError {
    /// The root that could not be watched (empty for a watcher-setup failure).
    pub root: PathBuf,
    /// A human-readable description of why.
    pub problem: String,
}

impl FsWatchError {
    /// An error watching `root`, described by `problem`.
    fn new(root: &Path, problem: impl Into<String>) -> Self {
        Self {
            root: root.to_path_buf(),
            problem: problem.into(),
        }
    }
}

impl std::fmt::Display for FsWatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.root.as_os_str().is_empty() {
            write!(f, "cannot start the file watcher: {}", self.problem)
        } else {
            write!(
                f,
                "cannot watch `{}`: {}",
                self.root.display(),
                self.problem
            )
        }
    }
}

impl std::error::Error for FsWatchError {}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, RemoveKind};

    /// Build a `notify` event of `kind` over `paths` for the coarsen tests.
    fn ev(kind: NotifyKind, paths: &[&str]) -> Event {
        Event {
            kind,
            paths: paths.iter().map(PathBuf::from).collect(),
            attrs: Default::default(),
        }
    }

    #[test]
    fn create_remove_and_data_modify_map_to_coarse_kinds() {
        let c = coarsen(&ev(NotifyKind::Create(CreateKind::File), &["/w/a"]));
        assert_eq!(c, vec![PathEvent::new("/w/a", EventKind::Create)]);

        let r = coarsen(&ev(NotifyKind::Remove(RemoveKind::File), &["/w/a"]));
        assert_eq!(r, vec![PathEvent::new("/w/a", EventKind::Delete)]);

        let m = coarsen(&ev(
            NotifyKind::Modify(ModifyKind::Data(DataChange::Content)),
            &["/w/a"],
        ));
        assert_eq!(m, vec![PathEvent::new("/w/a", EventKind::Modify)]);
    }

    #[test]
    fn rename_to_is_a_modify_of_the_target() {
        // The atomic-save normalization: a rename's destination surfaces as a
        // `modify` of the target, so an `events modify` filter still fires.
        let c = coarsen(&ev(
            NotifyKind::Modify(ModifyKind::Name(RenameMode::To)),
            &["/w/save.txt"],
        ));
        assert_eq!(c, vec![PathEvent::new("/w/save.txt", EventKind::Modify)]);
    }

    #[test]
    fn rename_from_is_a_delete_of_the_source() {
        let c = coarsen(&ev(
            NotifyKind::Modify(ModifyKind::Name(RenameMode::From)),
            &["/w/.tmp123"],
        ));
        assert_eq!(c, vec![PathEvent::new("/w/.tmp123", EventKind::Delete)]);
    }

    #[test]
    fn rename_both_splits_into_delete_then_modify() {
        // A `Both` event carries `[from, to]`: the temp delete, then the target
        // modify — the same normalization split across one OS event.
        let c = coarsen(&ev(
            NotifyKind::Modify(ModifyKind::Name(RenameMode::Both)),
            &["/w/.tmp123", "/w/save.txt"],
        ));
        assert_eq!(
            c,
            vec![
                PathEvent::new("/w/.tmp123", EventKind::Delete),
                PathEvent::new("/w/save.txt", EventKind::Modify),
            ]
        );
    }

    #[test]
    fn access_and_other_events_are_dropped() {
        // An access event is none of create/modify/delete: no PathEvent.
        let c = coarsen(&ev(
            NotifyKind::Access(notify::event::AccessKind::Read),
            &["/w/a"],
        ));
        assert!(c.is_empty());
        let o = coarsen(&ev(NotifyKind::Other, &["/w/a"]));
        assert!(o.is_empty());
    }

    #[test]
    fn forward_pushes_coarse_events_onto_the_channel() {
        // The callback translates and forwards; a created path arrives as a Create.
        let (tx, rx) = std::sync::mpsc::channel();
        let cb = forward_to(tx);
        cb(Ok(ev(NotifyKind::Create(CreateKind::File), &["/w/new"])));
        assert_eq!(
            rx.recv().unwrap(),
            PathEvent::new("/w/new", EventKind::Create)
        );
    }

    #[test]
    fn forward_drops_a_watcher_error() {
        // An Err from the watcher yields no event (best-effort source).
        let (tx, rx) = std::sync::mpsc::channel();
        let cb = forward_to(tx);
        cb(Err(notify::Error::generic("boom")));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn next_events_returns_a_buffered_batch() {
        // A source whose channel already holds events drains them as one batch.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(PathEvent::new("/w/a", EventKind::Create)).unwrap();
        tx.send(PathEvent::new("/w/b", EventKind::Modify)).unwrap();
        let source = source_from(rx);
        let stop = StopToken::new();
        let WatchOutcome::Events(batch) = source.next_events(&stop) else {
            unreachable!("a non-empty channel yields a batch")
        };
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0], PathEvent::new("/w/a", EventKind::Create));
        assert_eq!(batch[1], PathEvent::new("/w/b", EventKind::Modify));
    }

    #[test]
    fn next_events_returns_interrupted_when_already_stopped() {
        // The stop seam at the source: an already-flipped token returns Interrupted
        // without blocking on the (empty) channel.
        let (_tx, rx) = std::sync::mpsc::channel::<PathEvent>();
        let source = source_from(rx);
        let stop = StopToken::new();
        stop.stop();
        assert_eq!(source.next_events(&stop), WatchOutcome::Interrupted);
    }

    #[test]
    fn next_events_wakes_to_honour_a_mid_block_stop() {
        // Block on an empty channel, flip the stop from another thread: the poll
        // wakes and returns Interrupted promptly (drains under shutdown).
        let (tx, rx) = std::sync::mpsc::channel::<PathEvent>();
        let source = std::sync::Arc::new(source_from(rx));
        let stop = StopToken::new();
        let s = source.clone();
        let st = stop.clone();
        let waiter = std::thread::spawn(move || s.next_events(&st));
        std::thread::sleep(Duration::from_millis(30));
        stop.stop();
        assert_eq!(waiter.join().unwrap(), WatchOutcome::Interrupted);
        drop(tx);
    }

    #[test]
    fn disconnected_channel_drains_like_a_stop() {
        // The watcher dropping its sender (the OS watch ended) is a drain, not a hang.
        let (tx, rx) = std::sync::mpsc::channel::<PathEvent>();
        drop(tx);
        let source = source_from(rx);
        let stop = StopToken::new();
        assert_eq!(source.next_events(&stop), WatchOutcome::Interrupted);
    }

    #[test]
    fn new_errors_on_an_absent_root() {
        // Arm-time existence guard (§9): watching a path that does not exist fails,
        // so the wiring can refuse a watch over a non-existent tree.
        let missing = PathBuf::from("/definitely/not/a/real/path/xyz123");
        let Err(err) = SystemFsWatch::new(std::slice::from_ref(&missing)) else {
            unreachable!("watching an absent root must fail")
        };
        assert_eq!(err.root, missing);
        assert!(format!("{err}").contains("cannot watch"), "{err}");
    }

    #[test]
    fn new_watches_a_real_dir_and_yields_a_create_event() {
        // End-to-end over the real watcher: create a file under a watched temp dir
        // and observe a coarse event for it (bounded: a few short poll windows).
        let dir = tempfile::tempdir().unwrap();
        let source = SystemFsWatch::new(&[dir.path().to_path_buf()]).unwrap();
        let stop = StopToken::new();
        // Give the watcher a beat to arm, then create a file.
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(dir.path().join("touched.txt"), b"hi").unwrap();
        // Poll a bounded number of windows for the event to surface.
        let saw = drain_for_create(|s| source.next_events(s), &stop, "touched.txt");
        // Stop draining and let the watcher drop.
        stop.stop();
        assert!(saw, "the real watcher must surface a create under the root");
    }

    #[test]
    fn lazy_watch_drains_when_a_root_is_absent() {
        // The arm-time absent-root check (§9): a lazy watcher over a non-existent
        // root builds on first `next_events`, fails, and drains every call — the
        // service does not fire, but the supervisor is not crashed.
        let lazy = LazyFsWatch::new(vec![PathBuf::from("/definitely/not/a/real/path/xyz123")]);
        let stop = StopToken::new();
        assert_eq!(lazy.next_events(&stop), WatchOutcome::Interrupted);
        // A second call also drains (the failed build is cached, not retried).
        assert_eq!(lazy.next_events(&stop), WatchOutcome::Interrupted);
    }

    #[test]
    fn arm_failure_routes_through_the_sink_not_raw_stderr() {
        // ADR-0027 CRITICAL invariant: the arm-time "cannot arm" diagnostic must route
        // through the per-service LogSink (so in interactive mode it lands in the
        // service's scrollback, never the alternate screen) — not a raw `eprintln!`.
        // A capturing sink over an absent root proves the line reaches the sink. It
        // records each line's stream + decoded text (no nested tuple type to trip the
        // type-complexity lint).
        #[derive(Default)]
        struct Capture {
            streams: Mutex<Vec<LogStream>>,
            lines: Mutex<Vec<String>>,
        }
        impl LogSink for Capture {
            fn write_line(&self, stream: LogStream, line: &[u8]) {
                self.streams
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(stream);
                self.lines
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(String::from_utf8_lossy(line).into_owned());
            }
        }
        let capture = Arc::new(Capture::default());
        let lazy = LazyFsWatch::with_sink(
            vec![PathBuf::from("/definitely/not/a/real/path/xyz123")],
            Arc::clone(&capture) as Arc<dyn LogSink>,
        );
        let stop = StopToken::new();
        assert_eq!(lazy.next_events(&stop), WatchOutcome::Interrupted);
        // Exactly one diagnostic, on stderr, naming the failure — and it ends in a
        // newline (byte-for-byte the old `eprintln!`).
        let lines = capture.lines.lock().unwrap_or_else(|p| p.into_inner());
        let streams = capture.streams.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(lines.len(), 1);
        assert_eq!(streams[0], LogStream::Stderr);
        assert!(
            lines[0].contains("cannot arm the file watcher"),
            "{:?}",
            lines[0]
        );
        assert!(lines[0].ends_with('\n'), "{:?}", lines[0]);
        // A second call does NOT re-emit (the failed build is cached).
        drop(lines);
        drop(streams);
        assert_eq!(lazy.next_events(&stop), WatchOutcome::Interrupted);
        assert_eq!(
            capture
                .lines
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len(),
            1
        );
    }

    #[test]
    fn lazy_watch_arms_a_real_dir_and_surfaces_a_create() {
        // The happy arm path: a lazy watcher over a real dir builds on first call
        // and then yields events, exactly like the eager `SystemFsWatch`.
        let dir = tempfile::tempdir().unwrap();
        let lazy = std::sync::Arc::new(LazyFsWatch::new(vec![dir.path().to_path_buf()]));
        let stop = StopToken::new();
        // Arm the watcher on a background thread (the first call builds it and
        // blocks for events), give it a beat, then create a file under the root.
        let create = {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                std::fs::write(dir.join("touched.txt"), b"hi").unwrap();
            })
        };
        let saw = drain_for_create(|s| lazy.next_events(s), &stop, "touched.txt");
        stop.stop();
        create.join().unwrap();
        assert!(saw, "the lazy watcher must arm and surface a create");
    }

    #[test]
    fn error_display_covers_both_root_shapes() {
        // A per-root failure names the root; a watcher-setup failure (empty root)
        // reads as a generic "cannot start the file watcher".
        let with_root = FsWatchError::new(Path::new("/w/docs"), "no such dir");
        assert!(format!("{with_root}").contains("cannot watch `/w/docs`"));
        let setup = FsWatchError::new(Path::new(""), "inotify init failed");
        let shown = format!("{setup}");
        assert!(shown.contains("cannot start the file watcher"), "{shown}");
        assert!(!shown.contains("cannot watch `"), "{shown}");
    }

    #[test]
    fn forward_stops_when_the_receiver_is_gone() {
        // A multi-path event whose receiver has dropped: the send-failure branch
        // returns early without panicking (the source was dropped mid-burst).
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        let cb = forward_to(tx);
        cb(Ok(ev(
            NotifyKind::Modify(ModifyKind::Name(RenameMode::Both)),
            &["/w/.tmp", "/w/save.txt"],
        )));
        // No panic, nothing to assert beyond surviving the dropped receiver.
    }

    /// A test-only [`SystemFsWatch`] over a ready receiver, with no real OS watcher,
    /// so the channel-draining and stop-poll logic is exercised deterministically.
    fn source_from(rx: Receiver<PathEvent>) -> SystemFsWatch {
        // A disarmed watcher over no roots: it never feeds the channel itself, so
        // the test controls every event through `rx`'s sender.
        let watcher = RecommendedWatcher::new(|_res: notify::Result<Event>| {}, Config::default())
            .expect("a watcher with no roots");
        SystemFsWatch {
            _watcher: watcher,
            rx: Mutex::new(rx),
        }
    }

    /// The bounded poll loop shared by the eager/lazy real-watcher tests: drain a
    /// source for up to 40 short windows looking for a create of `name`, returning
    /// whether it surfaced. Centralizes the loop's arms (event-match, `Interrupted`,
    /// mid-drain stop) so each is exercised from one place rather than duplicated.
    fn drain_for_create<F>(mut next: F, stop: &StopToken, name: &str) -> bool
    where
        F: FnMut(&StopToken) -> WatchOutcome,
    {
        for _ in 0..40 {
            match next(stop) {
                WatchOutcome::Events(batch) => {
                    if batch.iter().any(|e| e.path.ends_with(name)) {
                        return true;
                    }
                }
                WatchOutcome::Interrupted => return false,
            }
            if stop.is_stopped() {
                return false;
            }
        }
        false
    }

    #[test]
    fn drain_for_create_stops_on_an_interrupted_outcome() {
        // A disconnected source drains to Interrupted, so the loop returns false at
        // the `Interrupted` arm without spinning the full window count.
        let stop = StopToken::new();
        let mut calls = 0;
        let saw = drain_for_create(
            |_s| {
                calls += 1;
                WatchOutcome::Interrupted
            },
            &stop,
            "touched.txt",
        );
        assert!(!saw);
        assert_eq!(calls, 1, "the Interrupted arm returns immediately");
    }

    #[test]
    fn drain_for_create_honours_a_mid_drain_stop_after_a_non_match() {
        // A non-matching event followed by a flipped stop: the loop falls through the
        // event arm, sees `stop.is_stopped()`, and returns false (the mid-drain stop
        // arm) rather than polling again.
        let stop = StopToken::new();
        stop.stop();
        let mut calls = 0;
        let saw = drain_for_create(
            |_s| {
                calls += 1;
                WatchOutcome::Events(vec![PathEvent::new("/w/other", EventKind::Create)])
            },
            &stop,
            "touched.txt",
        );
        assert!(!saw);
        assert_eq!(
            calls, 1,
            "the mid-drain stop arm returns after one non-match"
        );
    }
}
