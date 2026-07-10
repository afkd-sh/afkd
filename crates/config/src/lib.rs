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
//! let config = ConfigLoader::builder()
//!     .loader(loader)
//!     .root("afkd.conf")
//!     .load()
//!     .expect("valid config");
//! assert_eq!(config.workflows.len(), 1);
//! ```

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod consts;
mod cursor;
mod error;
mod grammar;
mod lexer;
mod loader;
mod model;
mod raw;
mod report;
mod resolve;
mod semantic;
mod settings;
mod suggest;
mod triggers;
mod validate;
mod warning;

pub use error::{ConfigError, GuardLead};
pub use loader::{normalize, resolve_include, FsLoader, MemoryLoader, SourceLoader};
pub use model::{
    variant_name, Agent, AgentOverride, Config, EnvBinding, Guard, LifecycleAction,
    LifecycleTarget, Prompt, Sandbox, Service, SparklineStyleSetting, Step, Trigger, Workflow,
};
pub use report::{Finding, LoadOutcome};
pub use resolve::{ConfigLoader, ConfigLoaderBuilder};
pub use semantic::{semantically_eq, StripSpans};
pub use settings::{SettingsEntry, SettingsError, SettingsTree, SettingsValue};
pub use suggest::nearest as nearest_keyword;
pub use triggers::{
    daily_config, hourly_config, monthly_config, none_config, watch_config, webhook_config,
    DailyConfig, EventKindToken, HourlyConfig, MonthlyConfig, OrdinalDayToken, OrdinalToken,
    WatchConfig, WebhookConfig,
};
pub use warning::{ConfigWarning, WideningAxis, WideningFs, WideningNetwork};
