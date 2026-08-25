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
//! ## A root naming a file is watched through its directory
//!
//! An inotify watch on a *file* is a watch on that **inode**: the first atomic save
//! (write a temp, rename it over the target) unlinks it and the watch is dropped for
//! good — the service goes quiet with no diagnostic. So [`plan_watches`] classifies
//! each configured root at arm time: a **directory** is watched recursively as today,
//! and anything else (a regular file, a symlink) is watched through its **parent**
//! directory, non-recursively, so a rename-over survives. A symlink root watches the
//! **link**, not its target — name the target if that is what you mean.
//!
//! A file root inside a directory root that is *already* watched adds **no** watch:
//! `notify` re-inserts a re-watched path with the new recursion flag, so a
//! non-recursive watch over an already-recursive root would silently downgrade it and
//! new sub-directories would stop being picked up.
//!
//! **Watch scope is not filtering.** A parent-directory watch necessarily sees the
//! file root's *siblings*, which nothing asked for, so the forwarding callback drops
//! any event that is neither under a configured directory root nor equal to a
//! configured file root. That is the shape of the watch, not policy: no
//! `events`/`glob`/`ignore` is applied here, so ADR-0016 §6 stands. Dropping before
//! the channel also keeps `next_events`'s "a returned batch is never empty" invariant.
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

use notify::event::{ModifyKind, RenameMode};
use notify::{Config, Event, EventKind as NotifyKind, RecommendedWatcher, RecursiveMode, Watcher};

use afkd_engine::fswatch::{EventKind, FsWatch, PathEvent, WatchOutcome};
use afkd_engine::sync::{lock, StopToken, STOP_POLL};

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
    /// Watch `roots`, yielding raw coarse [`PathEvent`]s for them. A directory root is
    /// watched recursively; a root naming a file is watched through its parent (see
    /// the module doc), and the callback keeps only the events the configured roots
    /// asked for. A root that cannot be watched (absent, or a permission fault) is
    /// reported as an error **naming that configured root** — never a parent — so the
    /// arm-time wiring can refuse a watch over a non-existent tree (ADR-0016 §9).
    /// Recursion is fixed here — depth is expressed by the engine's `glob`, never a
    /// `recursive` knob.
    pub fn new(roots: &[PathBuf]) -> Result<Self, FsWatchError> {
        // Plan first: the callback below needs the resulting scope, and the plan is
        // what makes "a file root inside a watched directory adds no watch" a fact
        // rather than an accident of loop order.
        let plan = plan_watches(roots)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = RecommendedWatcher::new(forward_to(tx, plan.scope), Config::default())
            .map_err(|e| FsWatchError::new(Path::new(""), e.to_string()))?;
        for planned in &plan.watches {
            watcher
                .watch(&planned.target, planned.mode)
                .map_err(|e| FsWatchError::new(&planned.root, e.to_string()))?;
        }
        Ok(Self {
            _watcher: watcher,
            rx: Mutex::new(rx),
        })
    }
}

/// One OS watch the arm-time plan decided to place: watch `target` with `mode`, on
/// behalf of the configured `root` (the two differ for a file root, whose parent is
/// watched — an error is still attributed to `root`).
#[derive(Debug, PartialEq, Eq)]
struct PlannedWatch {
    /// The path handed to the watcher, in [`observed_form`].
    target: PathBuf,
    /// Recursive for a directory root, non-recursive for a file root's parent.
    mode: RecursiveMode,
    /// The configured root this watch exists for, **as written**, for error attribution.
    root: PathBuf,
}

/// Which events the configured roots actually asked for, by root class: an event is
/// delivered iff it is under some `dirs` entry or **is** some `files` entry. Every
/// entry is in [`observed_form`], the form the watcher's events carry.
///
/// This is watch scope (a parent-directory watch sees more than was configured), never
/// `events`/`glob`/`ignore` policy — that stays in the engine (ADR-0016 §6).
#[derive(Debug, Default, PartialEq, Eq)]
struct WatchScope {
    /// Roots that are directories: everything beneath them is in scope.
    dirs: Vec<PathBuf>,
    /// Roots that name a file: only that exact path is in scope.
    files: Vec<PathBuf>,
}

impl WatchScope {
    /// Whether an observed `path` is one the configured roots asked for.
    fn admits(&self, path: &Path) -> bool {
        self.dirs.iter().any(|d| path.starts_with(d)) || self.files.iter().any(|f| path == f)
    }
}

/// The arm-time watch plan: the OS watches to place, and the scope to filter their
/// events down to.
#[derive(Debug, PartialEq, Eq)]
struct WatchPlan {
    watches: Vec<PlannedWatch>,
    scope: WatchScope,
}

/// The form `notify` reports a root's events in: an absolute path as written, a
/// relative one joined onto `cwd` — literally what the watcher does with the path it
/// is handed. Interior `.` components are dropped, so two spellings of one directory
/// compare (and dedupe) equal, exactly as `Path::starts_with` already treats them.
///
/// Nothing is **canonicalised**: a symlink stays the link and `..` is left alone.
/// Canonicalising here would resolve a root to somewhere the engine's `WatchFilter` —
/// which anchors its globs on the uncanonicalised roots the factory built — could no
/// longer strip.
fn observed_form(cwd: &Path, root: &Path) -> PathBuf {
    let joined = if root.is_absolute() {
        root.to_path_buf()
    } else {
        cwd.join(root)
    };
    joined.components().collect()
}

/// A configured root paired with the form the watcher will report its events in.
struct ClassifiedRoot<'a> {
    /// The `paths` entry **as written** — what a watch error names.
    entry: &'a Path,
    /// Its [`observed_form`] — what the plan and the scope reason about.
    observed: PathBuf,
}

/// Classify each configured root and decide the OS watches to place (see the module
/// doc). Runs **before** the watcher is built, since its callback needs the scope.
///
/// A root that cannot be stat'd (absent, unreadable) is the arm-time absent-root
/// refusal (ADR-0016 §9), reported against that configured root. Directory roots are
/// classified first so a file root inside one is recognised whatever the `paths` order,
/// and parent watches are deduped, so two file roots in one directory add one watch.
fn plan_watches(roots: &[PathBuf]) -> Result<WatchPlan, FsWatchError> {
    // Read the current directory once: every root is compared against the events in
    // the watcher's own cwd-joined form, and a cwd that cannot be read is a
    // watcher-setup failure, not a fault of any one root.
    let cwd =
        std::env::current_dir().map_err(|e| FsWatchError::new(Path::new(""), e.to_string()))?;

    let mut scope = WatchScope::default();
    // Split by class in one pass, so a file root inside a directory root is recognised
    // below whatever order the two were written in.
    let mut dirs: Vec<ClassifiedRoot> = Vec::new();
    let mut files: Vec<ClassifiedRoot> = Vec::new();
    for root in roots {
        let meta =
            std::fs::symlink_metadata(root).map_err(|e| FsWatchError::new(root, e.to_string()))?;
        let observed = observed_form(&cwd, root);
        let classified = ClassifiedRoot {
            entry: root,
            observed: observed.clone(),
        };
        if meta.is_dir() {
            scope.dirs.push(observed);
            dirs.push(classified);
        } else {
            scope.files.push(observed);
            files.push(classified);
        }
    }

    let mut watches: Vec<PlannedWatch> = dirs
        .into_iter()
        .map(|dir| PlannedWatch {
            target: dir.observed,
            mode: RecursiveMode::Recursive,
            root: dir.entry.to_path_buf(),
        })
        .collect();
    for file in files {
        // A recursive watch above it already delivers this file's events; adding a
        // non-recursive watch on the parent would re-insert that path with the
        // non-recursive flag and stop new sub-directories being picked up.
        if scope.dirs.iter().any(|dir| file.observed.starts_with(dir)) {
            continue;
        }
        // The observed form is absolute, so only the origin itself has no parent — and
        // the origin is a directory, so it never reaches here.
        let Some(parent) = file.observed.parent().map(Path::to_path_buf) else {
            continue;
        };
        if watches.iter().any(|w| w.target == parent) {
            continue;
        }
        watches.push(PlannedWatch {
            target: parent,
            mode: RecursiveMode::NonRecursive,
            root: file.entry.to_path_buf(),
        });
    }
    Ok(WatchPlan { watches, scope })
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
/// fails its own arm (no fire), while validate stays FS-free.
///
/// Note: the **lazy/arm-time placement** of the absent-root check is a
/// design choice for the open question in ADR-0016 §9 ("missing `watch` root:
/// load-time error vs arm-time"). The placement stands; what the failure *does*
/// changed: it is a [`WatchOutcome::Failed`], so the trigger faults and the
/// supervisor parks the service `Crashed` with the reason, instead of draining behind
/// one line while the service looks armed and healthy forever.
pub struct LazyFsWatch {
    /// The roots to watch, captured at construction (FS-free).
    roots: Vec<PathBuf>,
    /// The built source, made on first `next_events`; `None` until then. A failed
    /// build is **not** cached — the failure ends the drive, so a `[r]` restart
    /// re-arms and retries rather than replaying a stale verdict. Held as an `Arc` so
    /// a clone is taken out from under the lock before the (blocking) read, keeping
    /// the build mutex free during the wait.
    inner: Mutex<Option<Arc<SystemFsWatch>>>,
}

impl LazyFsWatch {
    /// A lazy watcher over `roots`: the OS watch is built on the first `next_events`
    /// (arm time), not now, so config `validate` stays FS-free.
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            inner: Mutex::new(None),
        }
    }

    /// Build (once) and return the source clone, or the build failure. Takes the
    /// build lock only for the build/clone, never across the blocking read.
    fn armed(&self) -> Result<Arc<SystemFsWatch>, FsWatchError> {
        let mut held = lock(&self.inner);
        if let Some(source) = held.as_ref() {
            return Ok(Arc::clone(source));
        }
        let source = Arc::new(SystemFsWatch::new(&self.roots)?);
        *held = Some(Arc::clone(&source));
        Ok(source)
    }
}

impl FsWatch for LazyFsWatch {
    fn next_events(&self, stop: &StopToken) -> WatchOutcome {
        // Build on the first call — the arm point, reached only by `run` (never by
        // hermetic `validate`).
        match self.armed() {
            Ok(source) => source.next_events(stop),
            Err(e) => WatchOutcome::Failed(e.to_string()),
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
/// coarse [`PathEvent`]s, drop the ones outside `scope` (a file root's parent watch
/// necessarily sees its siblings — watch scope, not policy), and push the rest onto
/// `tx`. A watcher-side error is dropped (the source is best-effort; a fatal watch
/// failure surfaces as a disconnected channel, which `next_events` treats as a drain).
///
/// Dropping **here**, before the channel, is what keeps `next_events`'s "a returned
/// batch is never empty" invariant: an all-out-of-scope burst sends nothing and the
/// blocked reader simply keeps waiting.
fn forward_to(
    tx: Sender<PathEvent>,
    scope: WatchScope,
) -> impl Fn(notify::Result<Event>) + Send + 'static {
    move |res| {
        if let Ok(event) = res {
            for pe in coarsen(&event) {
                if !scope.admits(&pe.path) {
                    continue;
                }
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

    /// The scope the synthetic forwarding tests run under: one directory root `/w`,
    /// which every `/w/…` event below is in scope for.
    fn scope_w() -> WatchScope {
        WatchScope {
            dirs: vec![PathBuf::from("/w")],
            files: Vec::new(),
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
        let cb = forward_to(tx, scope_w());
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
        let cb = forward_to(tx, scope_w());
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
        // wakes and returns Interrupted promptly (drains under shutdown) rather than
        // parking on the receiver forever. A two-party barrier — not a sleep —
        // sequences the flip after the waiter has reached the call site; the
        // interleaving where the stop lands *before* entry is separately covered by
        // `next_events_returns_interrupted_when_already_stopped`, so a regression to
        // a plain blocking `recv()` hangs this test either way.
        let (tx, rx) = std::sync::mpsc::channel::<PathEvent>();
        let source = std::sync::Arc::new(source_from(rx));
        let stop = StopToken::new();
        let gate = Arc::new(std::sync::Barrier::new(2));
        let waiter = {
            let s = source.clone();
            let st = stop.clone();
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                gate.wait();
                s.next_events(&st)
            })
        };
        gate.wait();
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
    fn lazy_watch_fails_when_a_root_is_absent() {
        // The arm-time absent-root check (§9): a lazy watcher over a non-existent
        // root builds on first `next_events`, fails, and reports `Failed` with a
        // reason naming the CONFIGURED root — the trigger turns that into a
        // `Faulted` drive, so the service parks Crashed instead of looking healthy.
        let missing = PathBuf::from("/definitely/not/a/real/path/xyz123");
        let lazy = LazyFsWatch::new(vec![missing.clone()]);
        let stop = StopToken::new();
        let WatchOutcome::Failed(reason) = lazy.next_events(&stop) else {
            unreachable!("an absent root must fail the source, not drain it")
        };
        assert!(
            reason.contains(&missing.display().to_string()),
            "the reason must name the configured root: {reason}"
        );
        assert!(reason.contains("cannot watch"), "{reason}");
    }

    #[test]
    fn a_failed_arm_is_not_cached_so_a_re_arm_retries() {
        // The failure is NOT remembered — the drive ended on it, so the next arm
        // (what a `[r]` restart drives) rebuilds. Over a root that does not exist yet:
        // the first call fails; once the directory appears, the next call ARMS (the
        // already-stopped token is the established arm-only idiom — `notify`'s
        // `watch()` returns only once the OS watch is registered, so the write below
        // cannot be missed), and a third call surfaces the event.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-yet");
        let lazy = LazyFsWatch::new(vec![root.clone()]);
        let stop = StopToken::new();
        assert!(
            matches!(lazy.next_events(&stop), WatchOutcome::Failed(_)),
            "an absent root fails the first arm"
        );

        std::fs::create_dir(&root).unwrap();
        let arm_only = StopToken::new();
        arm_only.stop();
        assert_eq!(
            lazy.next_events(&arm_only),
            WatchOutcome::Interrupted,
            "the retry must ARM (a cached failure would report Failed again)"
        );

        std::fs::write(root.join("appeared.txt"), b"hi").unwrap();
        let WatchOutcome::Events(batch) = lazy.next_events(&stop) else {
            unreachable!("the re-armed watcher must surface the write")
        };
        assert!(
            batch.iter().any(|e| e.path.ends_with("appeared.txt")),
            "{batch:?}"
        );
        stop.stop();
    }

    #[test]
    fn plan_watches_watches_a_directory_root_recursively() {
        // A directory root is watched as itself, recursively — unchanged behaviour.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let plan = plan_watches(std::slice::from_ref(&root)).unwrap();
        assert_eq!(
            plan.watches,
            vec![PlannedWatch {
                target: root.clone(),
                mode: RecursiveMode::Recursive,
                root: root.clone(),
            }]
        );
        assert_eq!(plan.scope.dirs, vec![root]);
        assert!(plan.scope.files.is_empty());
    }

    #[test]
    fn plan_watches_watches_a_file_root_through_its_parent() {
        // A root naming a file is watched through its containing directory,
        // NON-recursively — the inode watch an editor's rename-over would kill is
        // never placed — and the file itself is the only thing in scope for it.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("afkd.conf");
        std::fs::write(&file, b"# hi\n").unwrap();
        let plan = plan_watches(std::slice::from_ref(&file)).unwrap();
        assert_eq!(
            plan.watches,
            vec![PlannedWatch {
                target: dir.path().to_path_buf(),
                mode: RecursiveMode::NonRecursive,
                root: file.clone(),
            }]
        );
        assert!(plan.scope.dirs.is_empty());
        assert_eq!(plan.scope.files, vec![file]);
    }

    #[test]
    fn plan_watches_adds_no_second_watch_for_a_file_inside_a_watched_dir() {
        // `paths "<dir>" "<dir>/…"` — the recursive watch already delivers the
        // file's events, and re-watching any directory it covers non-recursively would
        // DOWNGRADE that entry in `notify`, so new sub-directories under it would stop
        // being picked up. Both depths: a direct child, and a NESTED file whose parent
        // is a sub-directory the recursive walk already registered — the second is the
        // one a bare parent-dedup would miss.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let readme = root.join("README.md");
        std::fs::write(&readme, b"# hi\n").unwrap();
        let sub = root.join("djup 😀");
        std::fs::create_dir(&sub).unwrap();
        let nested = sub.join("älg.md");
        std::fs::write(&nested, b"# nested\n").unwrap();

        let only = vec![PlannedWatch {
            target: root.clone(),
            mode: RecursiveMode::Recursive,
            root: root.clone(),
        }];
        // Order reversed on purpose: the file entries are listed FIRST, so the skip
        // cannot depend on having already seen the directory in `paths` order.
        for roots in [
            vec![readme.clone(), root.clone()],
            vec![nested.clone(), root.clone()],
            vec![readme.clone(), nested.clone(), root.clone()],
        ] {
            let plan = plan_watches(&roots).unwrap();
            assert_eq!(
                plan.watches, only,
                "a file inside a watched dir adds no second OS watch: {roots:?}"
            );
            assert_eq!(plan.scope.dirs, vec![root.clone()]);
        }
    }

    #[test]
    fn plan_watches_dedupes_two_file_roots_in_one_directory() {
        // Two file roots sharing a parent add ONE parent watch, not two.
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("bilaga — 😀.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let plan = plan_watches(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(plan.watches.len(), 1, "{:?}", plan.watches);
        assert_eq!(plan.watches[0].target, dir.path());
        assert_eq!(plan.watches[0].mode, RecursiveMode::NonRecursive);
        assert_eq!(plan.scope.files, vec![a, b]);
    }

    #[test]
    fn plan_watches_errors_on_an_absent_root_naming_the_configured_path() {
        // The absent-root refusal is unchanged (§9) and names the CONFIGURED entry —
        // never the parent the adapter would have watched on its behalf.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.conf");
        let Err(err) = plan_watches(std::slice::from_ref(&missing)) else {
            unreachable!("an absent root must fail the plan")
        };
        assert_eq!(err.root, missing);
    }

    #[test]
    fn plan_watches_treats_a_symlink_as_the_link_not_its_target() {
        // A symlink entry watches the LINK (through its own parent), not the tree it
        // points at: `symlink_metadata` does not follow it. Name the target if that
        // is what you mean.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let plan = plan_watches(std::slice::from_ref(&link)).unwrap();
        assert_eq!(plan.scope.files, vec![link.clone()], "watched as the link");
        assert!(plan.scope.dirs.is_empty(), "not followed to its directory");
        assert_eq!(plan.watches[0].target, dir.path());
        assert_eq!(plan.watches[0].mode, RecursiveMode::NonRecursive);
    }

    #[test]
    fn a_relative_root_is_scoped_in_the_form_the_watcher_reports() {
        // `notify` reports every event under the **cwd-joined** form of the path it was
        // handed — `/cwd/./watched/file.txt` for a `./watched` root — so a scope holding
        // the configured spelling would drop every event a relative `paths` entry earns.
        // That is the shape `paths "watched"` takes with the default `.` service root.
        let cwd = Path::new("/srv/données");
        for spelling in ["./watched", "watched", "./watched/"] {
            assert_eq!(
                observed_form(cwd, Path::new(spelling)),
                PathBuf::from("/srv/données/watched"),
                "{spelling}"
            );
        }
        // An absolute root is used as written; nothing is canonicalised, so `..` (and a
        // symlink) survive — resolving them would break the engine's glob anchoring.
        assert_eq!(
            observed_form(cwd, Path::new("/annat/./ställe")),
            PathBuf::from("/annat/ställe")
        );
        assert_eq!(
            observed_form(cwd, Path::new("../syskon")),
            PathBuf::from("/srv/données/../syskon")
        );

        let scope = WatchScope {
            dirs: vec![observed_form(cwd, Path::new("./watched"))],
            files: Vec::new(),
        };
        assert!(
            scope.admits(Path::new("/srv/données/./watched/file.txt")),
            "the watcher's own event form must be admitted"
        );
    }

    #[test]
    fn a_scope_admits_only_the_configured_roots() {
        // The scoping rule the parent-directory watch needs: everything under a
        // directory root, but only the EXACT path of a file root — a sibling in that
        // same directory was never asked for.
        let scope = WatchScope {
            dirs: vec![PathBuf::from("/w/docs")],
            files: vec![PathBuf::from("/w/README.md")],
        };
        assert!(scope.admits(Path::new("/w/docs/deep/a.md")));
        assert!(scope.admits(Path::new("/w/docs")));
        assert!(scope.admits(Path::new("/w/README.md")));
        assert!(!scope.admits(Path::new("/w/CHANGELOG.md")), "a sibling");
        assert!(
            !scope.admits(Path::new("/w/README.md.tmp")),
            "the save temp"
        );
        assert!(!scope.admits(Path::new("/elsewhere/a.md")));
    }

    #[test]
    fn forward_drops_an_event_outside_the_scope() {
        // The sibling a file root's parent watch necessarily sees is dropped BEFORE
        // the channel, so the reader's "a returned batch is never empty" invariant
        // holds: an all-out-of-scope burst sends nothing at all.
        let (tx, rx) = std::sync::mpsc::channel();
        let cb = forward_to(
            tx,
            WatchScope {
                dirs: Vec::new(),
                files: vec![PathBuf::from("/w/a.txt")],
            },
        );
        cb(Ok(ev(
            NotifyKind::Modify(ModifyKind::Data(DataChange::Content)),
            &["/w/b.txt"],
        )));
        assert!(rx.try_recv().is_err(), "a sibling never reaches the engine");
        cb(Ok(ev(
            NotifyKind::Modify(ModifyKind::Data(DataChange::Content)),
            &["/w/a.txt"],
        )));
        assert_eq!(
            rx.recv().unwrap(),
            PathEvent::new("/w/a.txt", EventKind::Modify)
        );
    }

    #[test]
    fn lazy_watch_arms_a_real_dir_and_surfaces_a_create() {
        // The happy arm path: a lazy watcher over a real dir builds its watcher on
        // the first `next_events` and then yields events, exactly like the eager
        // `SystemFsWatch`. Ordered without a sleep or a writer thread: the first
        // call carries an already-stopped token, so `armed()` builds the real
        // watcher (`notify`'s `watch()` returns only once the OS watch is
        // registered) and the inner source then returns `Interrupted` at its first
        // stop check. Only after that call returns is the file written, so the
        // create cannot be missed.
        let dir = tempfile::tempdir().unwrap();
        let lazy = LazyFsWatch::new(vec![dir.path().to_path_buf()]);
        let arm_only = StopToken::new();
        arm_only.stop();
        assert_eq!(lazy.next_events(&arm_only), WatchOutcome::Interrupted);

        std::fs::write(dir.path().join("touched.txt"), b"hi").unwrap();
        let stop = StopToken::new();
        let mut saw = false;
        for _ in 0..40 {
            match lazy.next_events(&stop) {
                WatchOutcome::Events(batch) => {
                    if batch
                        .iter()
                        .any(|e| e.path.ends_with("touched.txt") && e.kind == EventKind::Create)
                    {
                        saw = true;
                        break;
                    }
                }
                WatchOutcome::Interrupted => break,
                WatchOutcome::Failed(reason) => unreachable!("a real dir arms: {reason}"),
            }
        }
        stop.stop();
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
        let cb = forward_to(tx, scope_w());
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
}
