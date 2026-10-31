//! afkd agentic engine: the pure control flow of the runtime plus the concept seams the
//! effectful adapters implement (ADR-0005).
//!
//! This crate has no `std::process`, no real filesystem/git and no signal handling:
//! everything that touches the outside world is a trait in a seam module ([`command`],
//! [`filesystem`], [`worktree`], [`clock`], [`interrupt`], [`process`], [`step`]), and
//! everything timing-related goes through a [`clock::Clock`] the tests fake. The
//! dependency arrow points *into* this crate, so effectful code cannot leak back in.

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
    clippy::duration_suboptimal_units,
    clippy::implicit_clone,
    clippy::items_after_statements,
    clippy::manual_midpoint,
    clippy::map_unwrap_or,
    clippy::match_bool,
    clippy::match_same_arms,
    clippy::missing_fields_in_debug,
    clippy::needless_pass_by_value,
    clippy::needless_raw_string_hashes,
    clippy::redundant_closure_for_method_calls,
    clippy::ref_option,
    clippy::semicolon_if_nothing_returned,
    clippy::similar_names,
    clippy::single_char_pattern,
    clippy::single_match_else,
    clippy::unchecked_time_subtraction,
    clippy::uninlined_format_args,
    clippy::unnecessary_wraps,
    clippy::unreadable_literal,
    clippy::unused_self,
    reason = "cleared by the next change"
)]

pub mod action;
pub mod active_runs;
pub mod claimjournal;
pub mod clock;
pub mod command;
pub mod context;
pub mod control;
pub mod duejournal;
pub mod eval;
pub mod filesystem;
pub mod fswatch;
pub mod inbox;
pub mod interrupt;
pub mod jitter;
pub mod log;
pub mod logclock;
pub mod logtext;
pub mod narrate;
pub mod payload;
pub mod process;
pub mod queue;
pub mod quit;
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
