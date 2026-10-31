//! afkd's Claude worker provider: validates each agent's generic settings into `claude`
//! flags and runs the CLI in a tracked process group, classifying its result into a
//! [`afkd_engine::worker::RunOutcome`]. The one Claude-aware crate: only the wiring crate
//! reaches it, behind the worker seam, and the engine owns the per-run deadline.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
#![allow(
    clippy::items_after_statements,
    clippy::manual_let_else,
    clippy::match_bool,
    clippy::redundant_closure_for_method_calls,
    clippy::similar_names,
    clippy::used_underscore_binding,
    reason = "cleared by the next change"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use afkd_lang::{Agent, ConfigWarning, SettingsError};
use afkd_system::ChildProcessGroups;

pub use settings::{ClaudeAgentConfig, DURATION_KEYS};
pub use worker::ClaudeWorker;

pub mod args;
pub mod plugin;
pub(crate) mod pump;
pub mod session;
pub mod settings;
pub mod stream;
pub mod worker;

/// The worker-kind token this provider serves, and the wiring layer's default; the core
/// never spells it.
pub const WORKER_KIND: &str = "claude";

/// The subdirectory, beneath the run's scratch, where afkd stages this provider's skills
/// as a plugin the CLI is pointed at with `--plugin-dir`: never `.claude/`, never the
/// working tree. The one vendor-specific input skill staging needs, read by the wiring as
/// data; the plugin layout itself lives in [`args`] and [`plugin`].
pub(crate) const SKILL_STAGING_SUBDIR: &str = "claude-plugin";

/// The claude provider's skill-staging subdir, which the wiring reads at construction for
/// its `kind → staging-subdir` map.
#[must_use]
pub fn skill_staging_subdir() -> &'static std::path::Path {
    std::path::Path::new(SKILL_STAGING_SUBDIR)
}

/// Validates every agent's settings and builds a [`ClaudeWorker`] over them, spawning into
/// the shared `process_groups`. An invalid setting short-circuits as a [`SettingsError`];
/// the non-fatal [`ConfigWarning`]s come back beside the worker, their `file` for the
/// wiring to stamp.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first agent setting that does not validate.
pub fn build_worker(
    agents: &[&Agent],
    process_groups: Arc<ChildProcessGroups>,
) -> Result<(ClaudeWorker, Vec<ConfigWarning>), SettingsError> {
    let mut configs = BTreeMap::new();
    let mut warnings = Vec::new();
    for agent in agents {
        let (config, mut agent_warnings) = settings::validate(agent)?;
        configs.insert(agent.name.clone(), config);
        warnings.append(&mut agent_warnings);
    }
    Ok((
        ClaudeWorker::with_program("claude", process_groups, configs),
        warnings,
    ))
}
