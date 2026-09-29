//! afkd configuration: model value types and a strict load pipeline.
//!
//! Loading runs as four single-responsibility stages —
//! **lexer → grammar → resolve → validate**:
//! - `lexer` turns source text into a token stream (pure, never fails);
//! - `grammar` recognizes one file's tokens into definitions and deferred
//!   `include` targets (pure: no I/O, no cross-file state);
//! - `resolve` drives the include graph — the only caller of [`SourceLoader`] —
//!   splicing every file's definitions into one merged, unvalidated config;
//! - `validate` runs the semantic pass over that merged config (name
//!   uniqueness, "a service must have a trigger", unknown-property rejection).
//!
//! Beside the v1 pipeline, [`lower`] maps a checked config language v2 program
//! (`afkd_lang::ir`) onto the same model, its code carried as [`Step::Code`], and
//! [`load_v2`] drives the whole v2 pipeline into the collecting load's [`LoadOutcome`];
//! [`is_v2_source`] is the switch between the two languages (lang-v2 §21.3).
//!
//! The crate is pure and I/O-light: it performs no model calls and no process
//! concerns. File reads go through the [`SourceLoader`] seam so includes resolve
//! from the filesystem in production and from an in-memory map in tests.
//!
//! ```
//! use afkd_config::{ConfigLoader, MemoryLoader};
//!
//! let loader = MemoryLoader::new().with("afkd.conf", r#"
//!     workflow hello { run_cmd "true" }
//! "#);
//! let cfg = ConfigLoader::builder()
//!     .loader(loader)
//!     .root("afkd.conf")
//!     .load()
//!     .expect("valid config");
//! assert_eq!(cfg.workflows.len(), 1);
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
mod consts;
mod cursor;
mod duration;
mod env;
mod error;
mod glob;
mod grammar;
mod keymap;
mod lexer;
mod loader;
mod loops;
mod lower;
mod model;
mod namespace;
mod raw;
mod report;
mod resolve;
mod semantic;
mod settings;
mod suggest;
mod triggers;
mod v2;
mod validate;
mod vocab;
mod warning;

pub use canon::{canonicalize_durations, canonicalize_tree, SettingsSchema};
pub use duration::DurationSpec;
pub use env::{
    bind_run_context, has_context_ref, run_ref_keys, EnvLookup, ProcessEnv, CONTEXT_KEYS,
    ENV_SCRATCH_DIR,
};
pub use error::{ConfigError, GuardLead};
pub use glob::glob_matches;
pub use keymap::{KeyChord, KeyToken, Keymap, NamedKey, Scope};
pub use loader::{normalize, resolve_include, FsLoader, MemoryLoader, SourceLoader};
pub use lower::{lower, LowerError};
pub use model::{
    instance_base, instance_family, instance_name, instance_split, variant_name, Agent,
    AgentOverride, BindSetting, Config, EnvBinding, Guard, LifecycleAction, LifecycleTarget,
    PluginBlock, PoolSpec, Prompt, Queue, QueuePriority, QueueRef, RunsDirSetting, Sandbox,
    Service, Step, TopSetting, Trigger, TriggerHook, Workflow, ENV_INSTANCE, HOOK_SLOTS,
};
pub use namespace::{fold_name, name_segment};
pub use report::{Finding, IncludeEdge, LoadOutcome};
pub use resolve::{ConfigLoader, ConfigLoaderBuilder};
pub use semantic::{semantically_eq, StripSpans};
pub use settings::{SettingsEntry, SettingsError, SettingsTree, SettingsValue};
pub use suggest::nearest as nearest_keyword;
pub use triggers::{
    daily_config, fswatch_config, hourly_config, interval_config, monthly_config, none_config,
    webhook_config, DailyConfig, DayTargetToken, EventKindToken, HourlyConfig, MonthlyConfig,
    OrdinalDayToken, OrdinalToken, WatchConfig, WebhookConfig, FSWATCH_DURATION_KEYS,
    INTERVAL_DURATION_KEYS,
};
pub use v2::{is_v2_source, load_top, load_v2, TopConf, V2Options};
pub use validate::{MAX_INSTANCES, MAX_QUEUE_PARALLELISM};
pub use vocab::dsl_keywords;
pub use warning::{
    ConfigWarning, ReservedNamespace, SkillOrigin, WideningAxis, WideningFs, WideningNetwork,
};
