//! afkd's Codex worker provider: validates each agent's generic settings into
//! `codex exec` flags and runs the CLI in a tracked process group, decoding its `--json`
//! stream into a [`afkd_engine::worker::RunOutcome`]. The one Codex-aware crate.
//!
//! Two things differ from the claude provider because the CLI does: codex mints its own
//! conversation ids, so a `session` key maps to a remembered thread id ([`store`]), and it
//! discovers skills from its config home, so each run gets a throwaway `CODEX_HOME`
//! ([`home`]). A keyed conversation keeps its rollouts under the store's `codex-rollouts`.
//! The flags and event fields are read from the vendor's 0.154.0 docs and source, and each
//! sits in one pure function pinned by its tests, so a CLI change is a one-line fix.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use afkd_lang::{Agent, SettingsError};
use afkd_system::ChildProcessGroups;

pub use settings::{CodexAgentConfig, DURATION_KEYS};
pub use store::{SessionStore, ROLLOUTS_DIR};
pub use worker::CodexWorker;

pub mod args;
pub mod home;
pub mod settings;
pub mod store;
pub mod stream;
pub mod worker;

/// The worker-kind token this provider serves; the core never spells it, and it is not
/// the default kind.
pub const WORKER_KIND: &str = "codex";

/// The kind's declaration, its `afkd-plugin.toml`: what the language reads about the kind and
/// its `ai:codex` package, read by `afkd_lang::manifest::read_agent`.
pub const MANIFEST: &str = include_str!("../afkd-plugin.toml");

/// The subdirectory, beneath the run's scratch, where afkd stages this provider's skills,
/// and so the run's whole `CODEX_HOME`: the staged `skills/` is exactly the root codex
/// discovers skills from. Read by the wiring as data; the engine names no codex literal.
pub(crate) const SKILL_STAGING_SUBDIR: &str = "codex-home";

/// The codex provider's skill-staging subdir, which the wiring reads at construction.
#[must_use]
pub fn skill_staging_subdir() -> &'static std::path::Path {
    std::path::Path::new(SKILL_STAGING_SUBDIR)
}

/// Validates every agent's settings and builds a [`CodexWorker`] over them, spawning into
/// the shared `process_groups`. `store_path` is the afkd home's `codex-sessions.json`;
/// `None` makes every conversation cold-start. No warnings: codex keeps no model list.
///
/// # Errors
///
/// Returns the [`SettingsError`] of the first agent setting that does not validate.
pub fn build_worker(
    agents: &[&Agent],
    process_groups: Arc<ChildProcessGroups>,
    store_path: Option<PathBuf>,
) -> Result<CodexWorker, SettingsError> {
    let mut configs = BTreeMap::new();
    for agent in agents {
        configs.insert(agent.name.clone(), settings::validate(agent)?);
    }
    Ok(CodexWorker::with_program(
        "codex",
        process_groups,
        configs,
        SessionStore::at(store_path),
    ))
}
