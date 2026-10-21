//! afkd **Claude** worker provider (ADR-0006 §3).
//!
//! The real [`afkd_engine::worker::Worker`]: it parses/validates each agent's
//! generic settings into `claude` flags ([`settings`]/[`args`]) and spawns
//! `claude` without a shell into a tracked process group (via
//! [`afkd_system::ChildProcessGroups`]), classifying the JSON result envelope into a
//! [`afkd_engine::worker::RunOutcome`] ([`worker`]). This is the single
//! Claude-aware crate — the engine and config never name it; only the wiring
//! crate ([`afkd-app`]) reaches it, behind the worker seam.
//!
//! [`afkd-app`]: https://docs.rs/afkd-app
//!
//! The crate DAG points one way (`config ◀ engine ◀ system ◀ claude`): it
//! implements the engine's worker seam and uses the system child process-group
//! adapter to spawn into a tracked group. The per-run deadline is **not** owned here —
//! the engine guarantees it (ADR-0006 OQ1) and kills this worker's group on
//! expiry; the worker only registers the group so that kill can reach it.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod args;
pub mod plugin;
pub(crate) mod pump;
pub mod session;
pub mod settings;
pub mod stream;
pub mod worker;

use std::collections::BTreeMap;
use std::sync::Arc;

use afkd_lang::{Agent, ConfigWarning, SettingsError};
use afkd_system::ChildProcessGroups;

pub use settings::{settings_keys, ClaudeAgentConfig, DURATION_KEYS};
pub use worker::ClaudeWorker;

/// The worker-kind token this provider serves, and the wiring layer's default
/// worker kind (`afkd-app` sources its `DEFAULT_WORKER_KIND` from here).
///
/// Defined in the vendor crate, not the core: the config root stores only an
/// opaque `worker_kind` string and never spells this literal (ADR-0006 §3/§8.3,
/// superseding ADR-0004 §7).
pub const WORKER_KIND: &str = "claude";

/// The relative subdirectory, beneath the **run's scratch**, where afkd stages
/// this provider's skills as an in-place plugin (ADR-0017 Revision §1/§2,
/// ADR-0019 §2/§5): the engine stages each resolved skill flat into
/// `<scratch>/<this>/skills/<flat-name>`, and the provider points the `claude` CLI
/// at `<scratch>/<this>` with `--plugin-dir` (see [`args`]). Under scratch, never
/// `.claude/`, never the working tree.
///
/// This is the **one vendor-specific input** the skill resolve → stage → grant step
/// needs, declared here (the vendor crate) following the ADR-0014
/// standalone-declaration pattern: the wiring reads it at construction via
/// [`skill_staging_subdir`] and hands it to the engine as an **opaque relative
/// path** — the engine names no plugin literal. A worker kind with no skills concept
/// declares nothing, so skill staging is a no-op for its agents.
///
/// The value is a plain, vendor-blind directory name (it is *not* `.claude`): the
/// vendor plugin layout (`.claude-plugin`, `plugin.json`, `--plugin-dir`) lives in
/// [`args`]/[`plugin`], not in the path the engine stages under.
///
/// `SKILL_STAGING_SUBDIR` / [`skill_staging_subdir`] are a data-only declaration (a
/// `&'static str` the wiring reads at construction, the ADR-0014 pattern), NOT a
/// run-time seam or downcast.
pub(crate) const SKILL_STAGING_SUBDIR: &str = "claude-plugin";

/// The claude provider's skill-staging subdir declaration (ADR-0017 Revision §2):
/// the relative path, beneath the run's scratch, where afkd stages this worker's
/// skills as an in-place plugin. The wiring reads this at construction to assemble
/// its `kind → staging-subdir` map; the engine consumes the returned path opaquely
/// (it stages `skills/<flat>` beneath it) and hands the full staged dir back on the
/// task for the spawn to point `--plugin-dir` at.
///
/// A standalone, data-only declaration (the ADR-0014 pattern): it performs no I/O
/// and is not reached through the `Worker` seam.
pub fn skill_staging_subdir() -> &'static std::path::Path {
    std::path::Path::new(SKILL_STAGING_SUBDIR)
}

/// Validate every agent's settings and build a [`ClaudeWorker`] over them.
///
/// The provider registry's worker factory calls this: each agent's settings are
/// validated into a [`ClaudeAgentConfig`] (an invalid one short-circuits as a
/// [`SettingsError`] the wiring layer renders as a configuration fault), and the
/// resulting per-agent map backs the returned worker. `process_groups` is the
/// shared child process-group adapter the worker spawns into.
///
/// Returns the non-fatal [`ConfigWarning`]s the settings raised alongside the worker
/// (today only an unrecognized `model`, ADR-0006 §3), accumulated across every agent.
/// Each carries an **empty** `file`; the wiring seam that owns the root config path
/// stamps it (`ConfigWarning::with_source_file`).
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn skill_staging_subdir_is_a_relative_scratch_plugin_path() {
        // The one vendor token for skill staging (ADR-0017 Revision §2): a RELATIVE
        // path the wiring joins beneath the run's SCRATCH (not the working dir, never
        // `.claude/`). The engine stages `skills/<flat>` beneath it.
        let subdir = skill_staging_subdir();
        assert_eq!(subdir, Path::new(SKILL_STAGING_SUBDIR));
        assert!(subdir.is_relative(), "the staging subdir must be relative");
        // It is a plain vendor-blind dir name, NOT the project's `.claude` tree.
        assert_ne!(subdir, Path::new(".claude/skills"));
        assert!(!SKILL_STAGING_SUBDIR.contains(".claude"));
    }
}
