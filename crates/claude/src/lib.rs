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
use std::collections::BTreeMap;
use std::sync::Arc;

use afkd_lang::{Agent, SettingsError};
use afkd_system::ChildProcessGroups;

pub use settings::{is_known_model, suggest_model, ClaudeAgentConfig, DURATION_KEYS};
pub use worker::ClaudeWorker;

pub mod args;
pub(crate) mod mcp_scope;
pub mod plugin;
pub(crate) mod projects;
pub(crate) mod pump;
pub mod session;
pub mod settings;
pub mod stream;
pub mod worker;

/// The worker-kind token this provider serves, and the wiring layer's default; the core
/// never spells it.
pub const WORKER_KIND: &str = "claude";

/// The kind's declaration, its `afkd-plugin.toml`: what the language reads about the kind and
/// its `ai:claude` package, read by `afkd_lang::manifest::read_agent`.
pub const MANIFEST: &str = include_str!("../afkd-plugin.toml");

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
/// the shared `process_groups`. An invalid setting short-circuits as a [`SettingsError`].
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first agent setting that does not validate.
pub fn build_worker(
    agents: &[&Agent],
    process_groups: Arc<ChildProcessGroups>,
) -> Result<ClaudeWorker, SettingsError> {
    let mut configs = BTreeMap::new();
    for agent in agents {
        configs.insert(agent.name.clone(), settings::validate(agent)?);
    }
    Ok(ClaudeWorker::with_program(
        "claude",
        process_groups,
        configs,
    ))
}
