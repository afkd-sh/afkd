//! The real [`FsWatch`] adapter over the `notify` crate, the only place afkd names a
//! file-watch library. A dumb source: it watches the fixed roots and folds the OS's events
//! into the engine's coarse [`PathEvent`]s, applying no `events`/`glob`/`ignore` policy.
//!
//! An inotify watch on a file follows its inode, which the first atomic save unlinks, so
//! a root naming a file is watched through its parent directory, non-recursively, and the
//! callback drops the siblings that parent watch also sees. A file root inside a watched
//! directory root adds no watch, since `notify` would re-insert the path non-recursively
//! and stop picking up new sub-directories. An editor's rename-over-temp save surfaces as
//! a `modify` of the target, so a `modify`-only watch still sees it.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};

use notify::event::{ModifyKind, RenameMode};
use notify::{Config, Event, EventKind as NotifyKind, RecommendedWatcher, RecursiveMode, Watcher};

use afkd_engine::fswatch::{EventKind, FsWatch, PathEvent, WatchOutcome};
use afkd_engine::sync::{lock, StopToken, STOP_POLL};

/// A real [`FsWatch`] over `notify`: a fixed set of roots, raw coarse events, no
/// filtering. The watcher's callback feeds a channel this drains; dropping the struct
/// stops the OS watch.
#[derive(Debug)]
pub struct SystemFsWatch {
    /// Held to keep the OS watch alive; `notify`'s watcher is not `Sync`, but only the
    /// receiver is read.
    _watcher: RecommendedWatcher,
    /// The receiving end of the event channel, behind a `Mutex` so the source is `Sync`.
    rx: Mutex<Receiver<PathEvent>>,
}

impl SystemFsWatch {
    /// Watches `roots`: a directory recursively, a file through its parent. Depth is the
    /// engine's `glob` to express; there is no `recursive` knob.
    ///
    /// # Errors
    ///
    /// A root that cannot be watched is an error naming that root as configured, never its parent,
    /// so the arm-time wiring can refuse a watch over an absent tree.
    pub fn new(roots: &[PathBuf]) -> Result<Self, FsWatchError> {
        // Plan first: the callback needs the scope, and planning makes "a file root inside a
        // watched directory adds no watch" a fact rather than an accident of loop order.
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

/// One OS watch the plan decided to place, on behalf of the configured `root`, which
/// differs from `target` for a file root and is what an error is attributed to.
#[derive(Debug, PartialEq, Eq)]
struct PlannedWatch {
    /// The path handed to the watcher, in [`observed_form`].
    target: PathBuf,
    /// Recursive for a directory root, non-recursive for a file root's parent.
    mode: RecursiveMode,
    /// The configured root, as written.
    root: PathBuf,
}

/// Which events the configured roots asked for: under a `dirs` entry or equal to a
/// `files` entry, all in [`observed_form`]. Watch scope, never filter policy.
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

/// The form `notify` reports a root's events in: absolute as written, or relative joined
/// onto `cwd`, interior `.` dropped. Not canonicalised, since the engine's filter anchors
/// its globs on the uncanonicalised roots and could not strip a resolved one.
fn observed_form(cwd: &Path, root: &Path) -> PathBuf {
    let joined = if root.is_absolute() {
        root.to_path_buf()
    } else {
        cwd.join(root)
    };
    joined.components().collect()
}

/// Classifies each configured root and decides the OS watches, before the watcher is built
/// since its callback needs the scope. A root that cannot be stat'd is the arm-time
/// absent-root refusal. Directory roots are classified first, whatever the `paths`
/// order, and two file roots in one directory share one watch.
fn plan_watches(roots: &[PathBuf]) -> Result<WatchPlan, FsWatchError> {
    // A cwd that cannot be read is a watcher-setup failure, not one root's fault.
    let cwd =
        std::env::current_dir().map_err(|e| FsWatchError::new(Path::new(""), e.to_string()))?;

    let mut scope = WatchScope::default();
    let mut watches: Vec<PlannedWatch> = Vec::new();
    // Split by class first, so a file root inside a directory root is recognised
    // whatever order the two were written in.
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
        // A recursive watch above already delivers this file's events.
        if scope.dirs.iter().any(|dir| observed.starts_with(dir)) {
            continue;
        }
        // The observed form is absolute, so only the origin, a directory, has no parent.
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

/// A [`FsWatch`] that builds its [`SystemFsWatch`] on the first `next_events`, when the
/// trigger arms. This is where the absent-root check lives: `validate` shares the build
/// with `run` but must not touch the filesystem, so a config whose roots are absent on the
/// validating host still validates. A root absent at arm is a [`WatchOutcome::Failed`],
/// which parks the service `Crashed` rather than leave it looking armed.
#[derive(Debug)]
pub struct LazyFsWatch {
    /// The roots to watch, captured at construction (FS-free).
    roots: Vec<PathBuf>,
    /// The built source, made on the first `next_events`. A failed build is not cached, so a
    /// restart retries; an `Arc`, so the blocking read happens outside the build lock.
    inner: Mutex<Option<Arc<SystemFsWatch>>>,
}

impl LazyFsWatch {
    /// A lazy watcher over `roots`; nothing is watched until the first `next_events`.
    #[must_use]
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            inner: Mutex::new(None),
        }
    }

    /// Builds (once) and returns the source clone, or the build failure. Takes the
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
        // A failed build ends the drive and faults the service.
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
            // Wake every STOP_POLL to re-check stop.
            match rx.recv_timeout(STOP_POLL) {
                Ok(first) => {
                    // Drain what is buffered, so a burst is one batch; never empty.
                    let mut batch = vec![first];
                    while let Ok(next) = rx.try_recv() {
                        batch.push(next);
                    }
                    return WatchOutcome::Events(batch);
                }
                Err(RecvTimeoutError::Timeout) => {}
                // The watcher dropped its sender: drain like a stop.
                Err(RecvTimeoutError::Disconnected) => return WatchOutcome::Interrupted,
            }
        }
    }
}

/// Builds the `notify` callback: coarsens each event, drops the ones outside `scope`, and
/// sends the rest. A watcher error is dropped; a fatal one surfaces as a disconnected
/// channel. Dropping before the channel keeps a returned batch never empty.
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
                // A gone receiver ends forwarding silently.
                if tx.send(pe).is_err() {
                    return;
                }
            }
        }
    }
}

/// Translates one `notify` [`Event`] into coarse [`PathEvent`]s, one per path it touches.
/// A rename's destination is a `Modify` of the target, so an atomic save reads as a
/// change, and its source a `Delete`; a `Both` event carries `[from, to]`.
fn coarsen(event: &Event) -> Vec<PathEvent> {
    let kind = match event.kind {
        NotifyKind::Create(_) => EventKind::Create,
        NotifyKind::Remove(_) | NotifyKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            EventKind::Delete
        }
        NotifyKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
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
        // Any other modify, a rename's destination included, is a content change.
        NotifyKind::Modify(_) => EventKind::Modify,
        _ => return Vec::new(),
    };
    event
        .paths
        .iter()
        .map(|p| PathEvent::new(p.clone(), kind))
        .collect()
}

/// A failure to begin watching a root, surfaced so the arm-time wiring can refuse a watch
/// over an absent tree.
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
    use notify::event::{CreateKind, DataChange, EventAttributes, RemoveKind};

    /// Builds a `notify` event of `kind` over `paths` for the coarsen tests.
    fn ev(kind: NotifyKind, paths: &[&str]) -> Event {
        Event {
            kind,
            paths: paths.iter().map(PathBuf::from).collect(),
            attrs: EventAttributes::default(),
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
            // target, so an `events Modify` filter still fires, and its source a delete.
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
        let source = Arc::new(source_from(rx));
        let stop = StopToken::new();
        let gate = Arc::new(std::sync::Barrier::new(2));
        let waiter = {
            let s = Arc::clone(&source);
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
                dirs: dirs.iter().map(|d| (*d).clone()).collect(),
                files: files.iter().map(|f| (*f).clone()).collect(),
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
