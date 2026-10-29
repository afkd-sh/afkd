//! afkd's generic system adapters: the real facilities behind the engine's seams that
//! touch the outside world without naming a vendor, such as processes, the filesystem,
//! `git`, the clock and signals. The dependency arrow points one way, so the engine stays
//! testable with no real effects and the vendor crates build on these rather than
//! re-implementing them.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failing test panics, so an unwrap is its assertion"
    )
)]

pub use clock::SystemClock;
pub use fs::RealFileSystem;
pub use fswatch::LazyFsWatch;
pub use logclock::SystemLogClock;
pub use prefix::{drain_capturing, source_prefix, LinePrefix};
pub use readiness::{memory_finding, probe_host, ProbeFinding, ProbeOutcome, ReadinessReport};
pub use service::{ServiceDef, ServiceRunner};
pub use signals::{Reload, SignalListener, SignalObserver};
// Re-exported so a caller that holds the pgid `spawn_in_group` returns can name its type
// without depending on `nix`.
pub use subprocess::{ChildProcessGroups, Pid, SpawnSpec, SpawnStdio};
pub use wallclock::SystemWallClock;
pub use webhook::WebhookRegistry;
pub use worktree::GitWorktrees;

pub mod agent;
pub mod cgroup;
pub mod clock;
pub mod command;
pub mod fs;
pub mod fswatch;
pub mod hostload;
pub mod logclock;
pub mod prefix;
pub mod readiness;
pub mod service;
pub mod signals;
pub mod subprocess;
pub mod wallclock;
pub mod webhook;
pub mod worktree;
