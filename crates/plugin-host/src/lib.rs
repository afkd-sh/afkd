//! The plugin host: the installed-plugin tier and the protocols afkd speaks to a plugin's
//! executable. The daemon, `validate` and `doctor` read the tier through it, and the
//! operator's install verbs are the only writer of it.
//!
//! The tier: what is installed ([`plugins`]), the config load against it ([`configload`])
//! and what a service reaches in a loaded config ([`reach`]). The install verbs
//! ([`install`]) with the fetch ([`fetch`]) and the index ([`pluginindex`]) behind them. The
//! protocols: the trigger ([`plugintrigger`]), the worker ([`pluginworker`]), the
//! one-call child ([`plugincall`]) and the action typing they share ([`pluginaction`]).

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]

pub mod configload;
pub mod fetch;
pub mod install;
mod jailed;
pub mod pluginaction;
pub mod plugincall;
pub mod pluginindex;
pub mod plugins;
pub mod plugintrigger;
pub mod pluginworker;
pub mod reach;

// The manifest and config-tree fixtures the plugin host's and the daemon's tests share; the
// `testutil` feature lets a consumer reach them from its `[dev-dependencies]`.
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;
