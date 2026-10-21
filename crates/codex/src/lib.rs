//! afkd **Codex** worker provider (ADR-0006 §3).
//!
//! The second [`afkd_engine::worker::Worker`]: it parses/validates each agent's
//! generic settings into `codex exec` flags ([`settings`]/[`args`]) and spawns
//! `codex` without a shell into a tracked process group (via
//! [`afkd_system::ChildProcessGroups`]), decoding its `--json` event stream and
//! classifying the terminal turn event into a
//! [`afkd_engine::worker::RunOutcome`] ([`worker`]). This is the single
//! Codex-aware crate — the engine and config never name it; only the wiring
//! crate ([`afkd-app`]) reaches it, behind the worker seam.
//!
//! [`afkd-app`]: https://docs.rs/afkd-app
//!
//! The crate DAG points one way (`config ◀ engine ◀ system ◀ codex`): it
//! implements the engine's worker seam and uses the system child process-group
//! adapter to spawn into a tracked group. The per-run deadline is **not** owned here —
//! the engine guarantees it (ADR-0006 OQ1) and kills this worker's group on
//! expiry; the worker only registers the group so that kill can reach it.
//!
//! Two things differ from the claude provider, both because the CLI differs:
//! codex mints its own conversation ids and cannot be told one, so an agent's
//! `session` key is mapped to a remembered thread id in the afkd home
//! ([`store`], the provider-owned map ADR-0067 anticipated); and codex discovers
//! skills from its **config home** rather than a `--plugin-dir`, so each run
//! runs under a throwaway `CODEX_HOME` beneath its scratch ([`home`]).
//!
//! The flags and the event field names below are read from the vendor's 0.147.0
//! documentation and source rather than from a live binary — a *live* `codex` run
//! is checked by hand, never CI — so each is confined to one pure
//! function pinned by an exact expectation ([`args::build_args`],
//! [`stream`]).

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod args;
pub mod home;
pub mod settings;
pub mod store;
pub mod stream;
pub mod worker;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use afkd_lang::{Agent, SettingsError};
use afkd_system::ChildProcessGroups;

pub use settings::{settings_keys, CodexAgentConfig, DURATION_KEYS};
pub use store::SessionStore;
pub use worker::CodexWorker;

/// The worker-kind token this provider serves.
///
/// Defined in the vendor crate, not the core: the config root stores only an
/// opaque `worker_kind` string and never spells this literal (ADR-0006 §3/§8.3,
/// superseding ADR-0004 §7). It is **not** the wiring layer's default — an agent
/// naming no worker still gets claude.
pub const WORKER_KIND: &str = "codex";

/// The relative subdirectory, beneath the **run's scratch**, where afkd stages
/// this provider's skills — and, for codex, the whole per-run config home
/// (ADR-0017 Revision §1/§2, ADR-0019 §2): the engine stages each resolved skill
/// flat into `<scratch>/<this>/skills/<flat-name>`, which is exactly the
/// `$CODEX_HOME/skills` root codex discovers skills from, so the provider points
/// `CODEX_HOME` at `<scratch>/<this>` (see [`home`]). Under scratch, never the
/// working tree.
///
/// This is the **one vendor-specific input** the skill resolve → stage → grant step
/// needs, declared here (the vendor crate) following the ADR-0014
/// standalone-declaration pattern: the wiring reads it at construction via
/// [`skill_staging_subdir`] and hands it to the engine as an **opaque relative
/// path** — the engine names no codex literal.
///
/// `SKILL_STAGING_SUBDIR` / [`skill_staging_subdir`] are a data-only declaration (a
/// `&'static str` the wiring reads at construction, the ADR-0014 pattern), NOT a
/// run-time seam or downcast.
pub(crate) const SKILL_STAGING_SUBDIR: &str = "codex-home";

/// The codex provider's skill-staging subdir declaration (ADR-0017 Revision §2):
/// the relative path, beneath the run's scratch, where afkd stages this worker's
/// skills — for codex, the run's whole config home. The wiring reads this at
/// construction to assemble its `kind → staging-subdir` map; the engine consumes the
/// returned path opaquely (it stages `skills/<flat>` beneath it) and hands the full
/// staged dir back on the task, where the provider turns it into `CODEX_HOME`.
///
/// A standalone, data-only declaration (the ADR-0014 pattern): it performs no I/O
/// and is not reached through the `Worker` seam.
pub fn skill_staging_subdir() -> &'static std::path::Path {
    std::path::Path::new(SKILL_STAGING_SUBDIR)
}

/// Validate every agent's settings and build a [`CodexWorker`] over them.
///
/// The provider registry's worker factory calls this: each agent's settings are
/// validated into a [`CodexAgentConfig`] (an invalid one short-circuits as a
/// [`SettingsError`] the wiring layer renders as a configuration fault), and the
/// resulting per-agent map backs the returned worker. `process_groups` is the
/// shared child process-group adapter the worker spawns into, and `store_path` is
/// the afkd home's `codex-sessions.json` — `None` on a home-less build, which
/// degrades to "every conversation cold-starts" (see [`store`]).
///
/// Unlike the claude provider this returns no [`afkd_lang::ConfigWarning`]s: the
/// only warning-class setting there is an unrecognized `model`, and codex forwards a
/// model name with no recognition list at all.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn skill_staging_subdir_is_the_relative_scratch_codex_home() {
        // The one vendor token for skill staging (ADR-0017 Revision §2): a RELATIVE
        // path the wiring joins beneath the run's SCRATCH (not the working dir, never
        // the operator's `~/.codex`). The engine stages `skills/<flat>` beneath it,
        // which is the `$CODEX_HOME/skills` root codex itself discovers.
        let subdir = skill_staging_subdir();
        assert_eq!(subdir, Path::new(SKILL_STAGING_SUBDIR));
        assert!(subdir.is_relative(), "the staging subdir must be relative");
        assert!(!SKILL_STAGING_SUBDIR.contains(".codex"));
    }
}
