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
#![allow(
    clippy::assert_is_empty,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::default_trait_access,
    clippy::implicit_clone,
    clippy::items_after_statements,
    clippy::map_unwrap_or,
    clippy::match_bool,
    clippy::needless_continue,
    clippy::needless_pass_by_value,
    clippy::needless_raw_string_hashes,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::similar_names,
    clippy::single_match_else,
    clippy::trivially_copy_pass_by_ref,
    clippy::unreadable_literal,
    clippy::unused_self,
    reason = "cleared by the next change"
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
