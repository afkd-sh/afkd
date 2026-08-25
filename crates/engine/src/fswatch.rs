//! The filesystem-watch seam: the engine's only **file-change** source (ADR-0016 §6).
//!
//! Filesystem watching is effectful and OS-specific (inotify/kqueue/…), so — like
//! the monotonic [`Clock`](crate::clock::Clock) and the calendar
//! [`WallClock`](crate::wallclock::WallClock) — it sits behind a port defined here
//! (pure engine) and satisfied in the effectful adapter crate (`afkd-system`, over
//! a vendor file-watch crate), faked in tests. The split is deliberate: the adapter
//! is a **dumb source** that yields raw `(path, kind)` events and applies *no*
//! glob/ignore/event filtering, while the engine owns *all* policy — the
//! [`watch`](crate::watch) filter and the trailing-debounce state machine. A fake
//! `FsWatch` emitting scripted [`PathEvent`]s makes every bit of that policy
//! unit-testable with **no real filesystem**, exactly as `FakeClock` does for time.
//!
//! The seam names no OS API: a [`PathEvent`] is plain OS-free engine data (a path
//! plus a coarse [`EventKind`]). Stop is honoured **at the source**:
//! [`FsWatch::next_events`] returns [`WatchOutcome::Interrupted`] the moment the
//! [`StopToken`] is flipped, so a watching service drains promptly under shutdown
//! (ADR-0005 / ADR-0009).

use std::path::PathBuf;

use crate::sync::StopToken;

/// The coarse kind of a filesystem change, the only `events` vocabulary the
/// [`watch`](crate::watch) filter recognizes (ADR-0016 §3 `create modify delete`).
///
/// Coarse by design: the adapter normalizes the OS's finer event taxonomy (and an
/// editor's rename-over-temp atomic save) down to these three so the engine policy —
/// and the `events` flag-list a user writes — stays simple and host-independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    /// A path appeared.
    Create,
    /// A path's contents changed.
    Modify,
    /// A path was removed.
    Delete,
}

/// One raw filesystem event: a path plus the coarse [`EventKind`] that touched it.
///
/// This is the dumb data the adapter yields and the engine filters; it names no OS
/// API and carries no inotify/kqueue detail. The path is whatever the adapter
/// observed (typically absolute, under one of the configured roots); the engine's
/// `glob`/`ignore` filter matches against it.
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

/// How a [`FsWatch::next_events`] call ended (mirrors [`WaitOutcome`] for the
/// monotonic clock): a batch of raw events arrived, the stop was signalled while
/// blocked, or the source could not start at all.
///
/// [`WaitOutcome`]: crate::clock::WaitOutcome
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOutcome {
    /// A batch of raw path events (never empty — an empty batch is reported by the
    /// adapter blocking again, not by an `Events(vec![])`).
    Events(Vec<PathEvent>),
    /// The stop token was flipped before any event arrived: the watcher drains.
    Interrupted,
    /// The source could not **start** — an absent or unwatchable root at arm time
    /// (ADR-0016 §9) — carrying the operator-facing reason. Unlike `Interrupted`
    /// this is not a drain: the trigger faults its own service so the failure is
    /// visible where the operator already is, rather than leaving it armed and idle
    /// forever (the [`Trigger::drive`](crate::trigger::Trigger::drive) contract).
    Failed(String),
}

/// A fakeable filesystem-event source over a set of roots — the engine's only
/// fs-watch source (ADR-0016 §6).
///
/// Defined here, satisfied in the adapter (`afkd-system`, over a vendor watch
/// crate), faked in tests — the same SoC the monotonic [`Clock`](crate::clock::Clock)
/// and the calendar [`WallClock`](crate::wallclock::WallClock) draw. The roots and
/// their recursion are fixed at construction; the engine only asks "what changed
/// next?" and the adapter answers, applying no filtering.
pub trait FsWatch {
    /// Block for the next batch of raw path events, return
    /// [`WatchOutcome::Interrupted`] when `stop` is signalled, or
    /// [`WatchOutcome::Failed`] when the source cannot start at all. Roots/recursion
    /// are fixed at construction. Events that arrive while the engine is busy running
    /// a fire are **buffered by the adapter** and delivered on the next call, so the
    /// synchronous drive loop never loses an event it did not get to read.
    fn next_events(&self, stop: &StopToken) -> WatchOutcome;
}
