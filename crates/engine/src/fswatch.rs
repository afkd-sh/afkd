//! The filesystem-watch seam: the engine's only file-change source. The adapter is a dumb
//! source of raw `(path, kind)` events with no filtering; the engine owns all policy in
//! [`watch`](crate::watch), so a fake source makes it testable with no real filesystem.

use std::path::PathBuf;

use crate::sync::StopToken;

/// The coarse kind of a filesystem change, the `events` vocabulary. The adapter folds the
/// OS's finer taxonomy, and an editor's rename-over-temp save, into these three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    /// A path appeared.
    Create,
    /// A path's contents changed.
    Modify,
    /// A path was removed.
    Delete,
}

/// One raw filesystem event: the path the adapter observed, typically absolute under a
/// configured root, and the kind of change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEvent {
    /// The path that changed.
    pub path: PathBuf,
    /// What kind of change it was.
    pub kind: EventKind,
}

impl PathEvent {
    /// A `PathEvent` for `path` with `kind`.
    pub fn new(path: impl Into<PathBuf>, kind: EventKind) -> Self {
        Self {
            path: path.into(),
            kind,
        }
    }
}

/// How a [`FsWatch::next_events`] call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOutcome {
    /// A batch of raw path events, never empty.
    Events(Vec<PathEvent>),
    /// The stop token was flipped before any event arrived: the watcher drains.
    Interrupted,
    /// The source could not start, an absent or unwatchable root at arm, with the reason.
    /// Not a drain: the trigger faults its service rather than leave it armed and idle.
    Failed(String),
}

/// A fakeable filesystem-event source over a set of roots fixed at construction.
pub trait FsWatch {
    /// Blocks for the next batch, returns `Interrupted` when `stop` flips, or `Failed` when the
    /// source cannot start. Events during a run are buffered by the adapter, so none is lost.
    fn next_events(&self, stop: &StopToken) -> WatchOutcome;
}
