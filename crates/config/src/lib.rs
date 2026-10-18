//! afkd configuration: the runtime model types, the lowering of a checked config
//! language v2 program onto them, and the load that drives both.
//!
//! [`lower()`] maps a checked program (`afkd_lang::ir`) onto the model, its code carried
//! as [`Step::Code`], and [`load_v2`] drives the whole v2 pipeline (load, resolve, check,
//! build, lower) into the [`LoadOutcome`] every surface renders: the config when nothing
//! is wrong, and every finding in the §18.1 shape. [`load_top`] reads the client's
//! `top.afkd` the same way.
//!
//! The crate performs no model calls and no process concerns: the one I/O is the load's
//! reading of the config files.
//!
//! ```
//! use afkd_config::{load_v2, V2Options};
//! use afkd_lang::{PluginSchema, Schemas};
//!
//! struct NoPlugins;
//! impl Schemas for NoPlugins {
//!     fn plugin(&self, _: &str) -> Option<&PluginSchema> {
//!         None
//!     }
//!     fn has_skill(&self, _: &str) -> bool {
//!         true
//!     }
//! }
//!
//! let dir = tempfile::tempdir().unwrap();
//! let entry = dir.path().join("daemon.afkd");
//! std::fs::write(&entry, r#"import "core"; import "core:manual"
//!
//! hello :: service(manual) {
//!   on_run(run: core.Run) {
//!     $ echo hello
//!   }
//! }
//! "#).unwrap();
//! let env = |_: &str| None;
//! let outcome = load_v2(&entry, &V2Options { installed: &[], schemas: &NoPlugins, env: &env });
//! assert!(outcome.errors.is_empty());
//! assert_eq!(outcome.config.unwrap().services.len(), 1);
//! ```

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

/// Repo-wide proptest sample count: every `proptest!` block in this crate draws this
/// many cases, four times proptest's stock 256. `PROPTEST_CASES` overrides it — the
/// `proptest!` macro passes its config expression through
/// [`proptest::test_runner::contextualize_config`], which reads the environment last —
/// so a deep-fuzz CI job can dial it up without touching the source.
#[cfg(test)]
pub(crate) const DEFAULT_PROPTEST_CASES: u32 = 1024;

mod canon;
mod duration;
mod env;
mod error;
mod glob;
mod keymap;
mod lower;
mod model;
mod namespace;
mod report;
mod semantic;
mod settings;
mod suggest;
#[cfg(test)]
mod testload;
mod triggers;
mod v2;
mod warning;

pub use canon::{canonicalize_durations, canonicalize_tree, SettingsSchema};
pub use duration::DurationSpec;
pub use env::{bind_run_context, has_context_ref, CONTEXT_KEYS, ENV_SCRATCH_DIR};
pub use error::ConfigError;
pub use glob::glob_matches;
pub use keymap::{KeyChord, KeyToken, Keymap, NamedKey, Scope};
pub use lower::{lower, v2_trigger_key, LowerError};
pub use model::{
    instance_base, instance_family, instance_name, instance_split, variant_name, Agent,
    AgentOverride, BindSetting, Companion, Config, EnvBinding, Guard, LifecycleAction,
    LifecycleTarget, PluginBlock, PoolSpec, Prompt, Queue, QueuePriority, QueueRef, RunsDirSetting,
    Sandbox, Service, Step, TopSetting, Trigger, TriggerHook, Workflow, ENV_INSTANCE, HOOK_SLOTS,
    MAX_INSTANCES, MAX_QUEUE_PARALLELISM,
};
pub use namespace::{fold_name, name_segment};
pub use report::{Finding, ImportEdge, LoadOutcome};
pub use semantic::{semantically_eq, StripSpans};
pub use settings::{SettingsEntry, SettingsError, SettingsTree, SettingsValue};
pub use suggest::nearest as nearest_keyword;
pub use triggers::{
    daily_config, fswatch_config, hourly_config, interval_config, manual_config, monthly_config,
    webhook_config, DailyConfig, DayTargetToken, EventKindToken, HourlyConfig, MonthlyConfig,
    OrdinalDayToken, OrdinalToken, WatchConfig, WebhookConfig, FSWATCH_DURATION_KEYS,
    INTERVAL_DURATION_KEYS,
};
pub use v2::{load_top, load_v2, TopConf, V2Options};
pub use warning::{ConfigWarning, SkillOrigin};
