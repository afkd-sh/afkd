//! afkd agentic engine: the pure control flow of the runtime plus the concept seams the
//! effectful adapters implement (ADR-0005).
//!
//! This crate has no `std::process`, no real filesystem/git and no signal handling:
//! everything that touches the outside world is a trait in a seam module ([`command`],
//! [`filesystem`], [`worktree`], [`clock`], [`interrupt`], [`process`], [`step`], [`tools`]),
//! and everything timing-related goes through a [`clock::Clock`] the tests fake. The
//! dependency arrow points *into* this crate, so effectful code cannot leak back in.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
pub mod action;
pub mod active_runs;
pub mod claimjournal;
pub mod clock;
pub mod command;
pub mod context;
pub mod control;
pub mod daemoncall;
pub mod duejournal;
pub mod eval;
pub mod filesystem;
pub mod fswatch;
pub mod host;
pub mod http;
pub mod inbox;
pub mod interrupt;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "nothing routes a scope through a jail yet; only tests do"
    )
)]
pub(crate) mod jail;
pub mod jitter;
pub mod log;
pub mod logclock;
pub mod logtext;
pub mod mcp;
pub mod narrate;
pub mod payload;
pub mod process;
pub mod queue;
pub mod quit;
pub mod random;
pub mod readiness;
pub mod recover;
pub mod report;
pub mod run;
pub mod run_id;
pub mod run_ref;
pub mod sandbox;
pub mod schedule;
pub mod secret;
pub mod signal;
pub mod skills;
pub mod step;
pub mod supervisor;
pub mod sync;
pub mod tools;
pub mod trace;
pub mod trigger;
pub mod wallclock;
pub mod watch;
pub mod webhook;
pub mod webhooksource;
pub mod worker;
pub mod worktree;

// The workspace's shared test doubles; the `testutil` feature lets a consumer reach them
// from `[dev-dependencies]` while a release build never compiles this module.
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;
