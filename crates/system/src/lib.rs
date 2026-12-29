//! afkd's generic system adapters: the real facilities behind the engine's seams that
//! touch the outside world without naming a vendor, such as processes, the filesystem,
//! `git`, the clock and signals. The dependency arrow points one way, so the engine stays
//! testable with no real effects and the vendor crates build on these rather than
//! re-implementing them.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
pub use clock::SystemClock;
pub use fs::RealFileSystem;
pub use fswatch::LazyFsWatch;
pub use host::SystemHost;
pub use http::UreqHttp;
pub use logclock::SystemLogClock;
pub use piped::{ChildInput, ChildPipe, PipedChild, DRAIN_GRACE};
pub use prefix::{drain_capturing, source_prefix, Capture, LinePrefix};
pub use random::SystemRandom;
pub use readiness::{memory_finding, probe_host, ProbeFinding, ProbeOutcome, ReadinessReport};
pub use service::{ServiceDef, ServiceRunner};
pub use signals::{SignalListener, SignalObserver};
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
pub mod host;
pub mod hostload;
pub mod http;
pub mod jail;
pub mod jailchannel;
pub mod logclock;
pub mod piped;
pub mod prefix;
pub mod random;
pub mod readiness;
pub mod service;
pub mod signals;
pub mod subprocess;
pub mod tools;
pub mod wallclock;
pub mod webhook;
pub mod worktree;
