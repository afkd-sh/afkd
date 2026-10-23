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
//! running a run are **buffered in the channel** and delivered on the next call,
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
    let mut watches: Vec<PlannedWatch> = Vec::new();
    // Split by class in one pass — each `paths` entry as written (what a watch error
    // names) beside its [`observed_form`] (what the plan and the scope reason about) —
    // so a file root inside a directory root is recognised below whatever order the
    // two were written in.
    let mut files: Vec<(&Path, PathBuf)> = Vec::new();
    for root in roots {
        let meta =
            std::fs::symlink_metadata(root).map_err(|e| FsWatchError::new(root, e.to_string()))?;
        let observed = observed_form(&cwd, root);
        if meta.is_dir() {
            scope.dirs.push(observed.clone());
            watches.push(PlannedWatch {
                target: observed,
                mode: RecursiveMode::Recursive,
                root: root.clone(),
            });
        } else {
            scope.files.push(observed.clone());
            files.push((root.as_path(), observed));
        }
    }

    for (entry, observed) in files {
        // A recursive watch above it already delivers this file's events; adding a
        // non-recursive watch on the parent would re-insert that path with the
        // non-recursive flag and stop new sub-directories being picked up.
        if scope.dirs.iter().any(|dir| observed.starts_with(dir)) {
            continue;
        }
        // The observed form is absolute, so only the origin itself has no parent — and
        // the origin is a directory, so it never reaches here.
        let Some(parent) = observed.parent().map(Path::to_path_buf) else {
            continue;
        };
        if watches.iter().any(|w| w.target == parent) {
            continue;
        }
        watches.push(PlannedWatch {
            target: parent,
            mode: RecursiveMode::NonRecursive,
            root: entry.to_path_buf(),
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
/// fails its own arm (no run), while validate stays FS-free.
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
    let kind = match event.kind {
        NotifyKind::Create(_) => EventKind::Create,
        NotifyKind::Remove(_) | NotifyKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            EventKind::Delete
        }
        NotifyKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            // `[from, to]`: the temp vanished (delete), the target changed (modify).
            return event
                .paths
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let kind = if i == 0 {
                        EventKind::Delete
                    } else {
                        EventKind::Modify
                    };
                    PathEvent::new(p.clone(), kind)
                })
                .collect();
        }
        // A rename's destination, and any other modify (data write, metadata, an
        // unspecified rename), is a content change of the touched path(s).
        NotifyKind::Modify(_) => EventKind::Modify,
        // Access / Other / Any: not a create/modify/delete the engine runs on.
        _ => return Vec::new(),
    };
    // One coarse event per path (most OS events touch a single path; a few carry more).
    event
        .paths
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
    fn coarsen_maps_each_notify_kind() {
        use notify::event::AccessKind;
        let rename = |mode| NotifyKind::Modify(ModifyKind::Name(mode));
        let cases = [
            (
                NotifyKind::Create(CreateKind::File),
                vec!["/w/a"],
                vec![PathEvent::new("/w/a", EventKind::Create)],
            ),
            (
                NotifyKind::Remove(RemoveKind::File),
                vec!["/w/a"],
                vec![PathEvent::new("/w/a", EventKind::Delete)],
            ),
            (
                NotifyKind::Modify(ModifyKind::Data(DataChange::Content)),
                vec!["/w/a"],
                vec![PathEvent::new("/w/a", EventKind::Modify)],
            ),
            // The atomic-save normalization: a rename's destination is a `modify` of the
            // target, so an `events modify` filter still fires, and its source a delete.
            (
                rename(RenameMode::To),
                vec!["/w/save.txt"],
                vec![PathEvent::new("/w/save.txt", EventKind::Modify)],
            ),
            (
                rename(RenameMode::From),
                vec!["/w/.tmp123"],
                vec![PathEvent::new("/w/.tmp123", EventKind::Delete)],
            ),
            // `Both` carries `[from, to]`: the same split across one OS event.
            (
                rename(RenameMode::Both),
                vec!["/w/.tmp123", "/w/save.txt"],
                vec![
                    PathEvent::new("/w/.tmp123", EventKind::Delete),
                    PathEvent::new("/w/save.txt", EventKind::Modify),
                ],
            ),
            // None of create/modify/delete: nothing the engine runs on.
            (NotifyKind::Access(AccessKind::Read), vec!["/w/a"], vec![]),
            (NotifyKind::Other, vec!["/w/a"], vec![]),
        ];
        for (kind, paths, expected) in cases {
            assert_eq!(coarsen(&ev(kind, &paths)), expected, "{kind:?}");
        }
    }

    #[test]
    fn forward_sends_only_in_scope_coarse_events() {
        // A watcher error yields nothing (a best-effort source), and the sibling a file
        // root's parent watch necessarily sees is dropped BEFORE the channel, so the
        // reader's "a returned batch is never empty" invariant holds.
        let modify = |path| {
            ev(
                NotifyKind::Modify(ModifyKind::Data(DataChange::Content)),
                &[path],
            )
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let scope = WatchScope {
            dirs: Vec::new(),
            files: vec![PathBuf::from("/w/a.txt")],
        };
        let cb = forward_to(tx, scope);
        cb(Err(notify::Error::generic("boom")));
        cb(Ok(modify("/w/b.txt")));
        assert!(rx.try_recv().is_err(), "neither reaches the engine");
        cb(Ok(modify("/w/a.txt")));
        assert_eq!(
            rx.recv().unwrap(),
            PathEvent::new("/w/a.txt", EventKind::Modify)
        );
        // The source dropped mid-burst: the send failure ends forwarding, no panic.
        drop(rx);
        let cb = forward_to(std::sync::mpsc::channel().0, scope_w());
        cb(Ok(ev(
            NotifyKind::Modify(ModifyKind::Name(RenameMode::Both)),
            &["/w/.tmp", "/w/save.txt"],
        )));
    }

    #[test]
    fn next_events_returns_a_batch_a_stop_or_a_drain() {
        let a = PathEvent::new("/w/a", EventKind::Create);
        let b = PathEvent::new("/w/b", EventKind::Modify);
        // (already buffered, the stop already flipped, the sender dropped — the OS
        // watch ended — and what the read returns). A burst drains as one batch; a stop
        // returns without blocking on the empty channel; a drop drains, never hangs.
        let cases = [
            (
                vec![a.clone(), b.clone()],
                false,
                false,
                WatchOutcome::Events(vec![a, b]),
            ),
            (vec![], true, false, WatchOutcome::Interrupted),
            (vec![], false, true, WatchOutcome::Interrupted),
        ];
        for (buffered, stopped, dropped, expected) in cases {
            let (tx, rx) = std::sync::mpsc::channel();
            for event in buffered {
                tx.send(event).unwrap();
            }
            if dropped {
                drop(tx);
            }
            let stop = StopToken::new();
            if stopped {
                stop.stop();
            }
            assert_eq!(source_from(rx).next_events(&stop), expected);
        }
    }

    #[test]
    fn next_events_wakes_to_honour_a_mid_block_stop() {
        // Block on an empty channel, flip the stop from another thread: the poll
        // wakes and returns Interrupted promptly (drains under shutdown) rather than
        // parking on the receiver forever. A two-party barrier — not a sleep —
        // sequences the flip after the waiter has reached the call site; the
        // interleaving where the stop lands *before* entry is separately covered by
        // `next_events_returns_a_batch_a_stop_or_a_drain`, so a regression to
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
        // The arm-time absent-root check (§9): the reason names the CONFIGURED root, and
        // the trigger turns it into a `Faulted` drive, so the service parks Crashed
        // instead of looking healthy.
        let WatchOutcome::Failed(reason) = lazy.next_events(&stop) else {
            unreachable!("an absent root must fail the source, not drain it")
        };
        assert!(
            reason.contains(&format!("cannot watch `{}`", root.display())),
            "{reason}"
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
    fn plan_watches_per_root_shape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let readme = root.join("README.md");
        std::fs::write(&readme, b"# hi\n").unwrap();
        let sub = root.join("djup 😀");
        std::fs::create_dir(&sub).unwrap();
        let nested = sub.join("älg.md");
        std::fs::write(&nested, b"# nested\n").unwrap();
        let a = root.join("a.txt");
        let b = root.join("bilaga — 😀.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&sub, &link).unwrap();

        let recursive = || {
            vec![PlannedWatch {
                target: root.clone(),
                mode: RecursiveMode::Recursive,
                root: root.clone(),
            }]
        };
        let through_parent = |file: &Path| {
            vec![PlannedWatch {
                target: root.clone(),
                mode: RecursiveMode::NonRecursive,
                root: file.to_path_buf(),
            }]
        };
        let plan = |watches, dirs: &[&PathBuf], files: &[&PathBuf]| WatchPlan {
            watches,
            scope: WatchScope {
                dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
                files: files.iter().map(|f| f.to_path_buf()).collect(),
            },
        };
        let cases = [
            // A directory is watched as itself, recursively.
            (vec![root.clone()], plan(recursive(), &[&root], &[])),
            // A file is watched through its directory, NON-recursively — the inode watch
            // an editor's rename-over would kill is never placed — and only the file
            // itself is in scope.
            (vec![a.clone()], plan(through_parent(&a), &[], &[&a])),
            // A file inside a watched dir adds no second OS watch: re-watching a covered
            // directory non-recursively would DOWNGRADE it in `notify`, so new
            // sub-directories would stop being picked up. Both depths, file entries
            // listed FIRST, so the skip cannot depend on `paths` order; the nested one is
            // what a bare parent-dedup would miss.
            (
                vec![readme.clone(), root.clone()],
                plan(recursive(), &[&root], &[&readme]),
            ),
            (
                vec![nested.clone(), root.clone()],
                plan(recursive(), &[&root], &[&nested]),
            ),
            (
                vec![readme.clone(), nested.clone(), root.clone()],
                plan(recursive(), &[&root], &[&readme, &nested]),
            ),
            // Two files sharing a parent add ONE parent watch.
            (
                vec![a.clone(), b.clone()],
                plan(through_parent(&a), &[], &[&a, &b]),
            ),
            // A symlink is the LINK, watched through its own parent, not followed to its
            // directory: name the target if that is what you mean.
            (
                vec![link.clone()],
                plan(through_parent(&link), &[], &[&link]),
            ),
        ];
        for (roots, expected) in cases {
            assert_eq!(plan_watches(&roots).unwrap(), expected, "{roots:?}");
        }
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
