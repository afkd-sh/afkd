//! The afkd language, a hybrid scripting language (`docs/lang-v2.md`, ADR-0083).
//!
//! Beside the language itself, the crate holds the runtime config model a checked program
//! lowers onto and the load that drives the whole pipeline; the app loads an entry file
//! whose name ends in `.afkd` through it (lang-v2 §21.3). The crate holds:
//! - [`lexer`] turns one file's text into tokens with byte spans (lang-v2 §2, §7.11),
//!   collecting every lexical error in the file rather than stopping at the first, and
//!   records where each comment is;
//! - [`parser`] turns the tokens into the syntax tree of [`ast`] (lang-v2 §3-§8,
//!   §21.1), recovering after each syntax error so one pass reports them all, and keeps
//!   the comments and blank lines on its nodes as [`Trivia`], for a printer;
//! - [`package`] loads a package tree from its entry file (lang-v2 §3, §16.6, §17):
//!   the entry file's directory as `main`, every file's imports followed by their path
//!   from the config root, one package per directory and per name, and the
//!   settings-only `top.afkd` and plugin config files;
//! - [`collection`] is the std collections, the packages a file imports as
//!   `import "core"`, `import "core:fs"` and `import "vendor:claude"` (lang-v2 §3.4,
//!   §14), and the lookups of their names the resolver and the checker share;
//! - [`naming`] checks that every declared name is written in its case (lang-v2 §2.4):
//!   `Ada_Case` types, `UPPER_SNAKE` constants, `lower_snake` everything else;
//! - [`resolve`](mod@resolve) resolves every name of the loaded packages (lang-v2 §3.5,
//!   §7.2, §7.3, §16.1, §16.2), and drives [`consts`], which evaluates the constants
//!   at load (lang-v2 §4.1, §19.2);
//! - [`check`](mod@check) type-checks every expression, call and statement against
//!   the [`types`] of lang-v2 §5 and the std signatures of §14 (the §18.2 "Types",
//!   "Procs", "Calls" and "Scopes" checks), and every settings body, the `daemon`
//!   block and each companion's and provider's config file against its [`schema`] (the
//!   "Settings", "Services", "Agents" and "Daemon and plugins" checks and the §18.3
//!   warnings);
//! - [`schema`] holds the settings schemas of lang-v2 §9-§17, compiled in or read
//!   from a plugin's manifest, the checks every settings body shares, and the
//!   `top.afkd` check and read;
//! - [`ir`] gives a program that checked clean back as owned data, its settings
//!   evaluated and its code resolved (lang-v2 §19.1), which [`lower()`] lowers onto the
//!   runtime model;
//! - `model` holds that runtime model, the [`Config`] the engine runs, and `lower`
//!   maps a checked program onto it key for key (lang-v2 §20.2);
//! - `loader` drives the whole pipeline: [`load_v2`] loads, checks and lowers an entry
//!   file into the [`LoadOutcome`] every surface renders, and [`load_top`] reads
//!   `top.afkd` (native builds only);
//! - `settings`, `triggers` and `keymap` read a lowered settings tree: a worker's
//!   [`SettingsTree`], a trigger kind's settings, the client's [`Keymap`];
//! - `error`, `warning` and `report` carry the load and wiring findings, a
//!   [`ConfigError`] or [`ConfigWarning`], with a language fault carried already rendered;
//! - [`float`] holds the `float` value, a double that is never NaN or infinite;
//! - [`printer`] prints a file that parses clean back as canonical source, the one
//!   style `afkd fmt` writes, and checks the text reparses to the same tree;
//! - [`diag`] carries those errors and renders them in the §18.1 shape, as text or
//!   as one JSON object per diagnostic;
//! - [`manifest`] reads a plugin's proto 2 `afkd-plugin.toml` into the [`PluginSchema`]
//!   the checker reads (lang-v2 §16.2-§16.4);
//!
//! So it takes no dependency with C code or a platform API, and reaches the operating system
//! in three places only: the [`package`] loader's files, through [`Tree::Disk`] (a browser
//! loads from [`Tree::Memory`]), the process environment `env.get(name)` reads by default
//! ([`ResolveOptions::new`], [`CheckOptions::new`]), which a browser's caller replaces, and
//! the [`load_v2`] loader, which reads config files and is compiled out of the wasm build, so
//! a browser never links it.
//!
//! ```
//! use afkd_lang::{lex, parse, Item, SourceFile, TokenKind};
//!
//! let src = "poll :: 1m~3m\n";
//! let lexed = lex(src);
//! assert!(lexed.diagnostics.is_empty());
//! assert!(matches!(lexed.tokens[1].kind, TokenKind::ColonColon));
//!
//! let file = SourceFile::new("kanban/kanban.afkd", "limit :: 1_\n");
//! let lexed = lex(file.text());
//! assert_eq!(
//!     lexed.diagnostics[0].render(&file).lines().next(),
//!     Some("kanban/kanban.afkd:1:10: error: invalid number `1_`"),
//! );
//!
//! let parsed = parse("heavy :: queue { capacity 2 }\n");
//! assert!(parsed.diagnostics.is_empty());
//! assert!(matches!(&parsed.file.items[0], Item::Decl(d) if d.name.name == "heavy"));
//!
//! let src = "b :: agent(claude) { model \"opus\" effort high }\n";
//! let file = SourceFile::new("kanban/kanban.afkd", src);
//! let parsed = parse(file.text());
//! assert_eq!(
//!     parsed.diagnostics[0].render(&file).lines().next(),
//!     Some("kanban/kanban.afkd:1:35: error: missing `;` between two settings on one line"),
//! );
//! ```

#![warn(missing_docs)]

/// Repo-wide proptest sample count: every `proptest!` block in this crate draws this
/// many cases, four times proptest's stock 256. `PROPTEST_CASES` overrides it — the
/// `proptest!` macro passes its config expression through
/// [`proptest::test_runner::contextualize_config`], which reads the environment last —
/// so a deep-fuzz CI job can dial it up without touching the source.
#[cfg(test)]
pub(crate) const DEFAULT_PROPTEST_CASES: u32 = 1024;

pub mod ast;
pub mod check;
pub mod collection;
pub mod consts;
pub mod diag;
pub mod fence;
pub mod float;
mod frames;
pub mod highlight;
pub mod ir;
pub mod lexer;
pub mod manifest;
pub mod naming;
pub mod package;
pub mod parser;
pub mod printer;
pub mod resolve;
pub mod schema;
mod stdlib;
mod suggest;
mod trivia;
pub mod types;

// The runtime config model a checked program lowers onto, and its load. These keep the
// bar they were written to: no `unwrap` or `expect` outside tests.
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod canon;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod duration;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod env;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod error;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod glob;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod keymap;
#[cfg(not(target_family = "wasm"))]
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod loader;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod lower;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod model;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod namespace;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod report;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod semantic;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod settings;
#[cfg(test)]
mod testload;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod triggers;
#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
mod warning;

pub use ast::{
    Block, Body, Comment, Decl, DeclValue, Expr, ExprKind, File, Item, Setting, SettingValue, Stmt,
    StmtKind, Trivia,
};
pub use canon::{canonicalize_durations, SettingsSchema};
pub use check::{check, is_code_that_never_runs, CheckOptions, Checked};
pub use collection::{needs_std_import, std_names, StdBindings};
pub use consts::{Entries, Value};
pub use diag::{Diagnostic, Label, LabelKind, Position, Severity, SourceFile, Span};
pub use duration::DurationSpec;
pub use env::{bind_run_context, has_context_ref, CONTEXT_KEYS, ENV_SCRATCH_DIR};
pub use error::ConfigError;
pub use float::Float;
pub use glob::glob_matches;
pub use ir::build;
pub use keymap::{KeyChord, KeyToken, Keymap, NamedKey, Scope};
pub use lexer::{
    is_identifier, lex, DurationUnit, Interp, Keyword, Lexed, Segment, Token, TokenKind,
};
#[cfg(not(target_family = "wasm"))]
pub use loader::{load_top, load_v2, TopConf, V2Options};
pub use lower::{lower, v2_trigger_key, LowerError};
pub use model::{
    instance_base, instance_family, instance_name, instance_split, Agent, BindSetting, Config,
    EnvBinding, LifecycleAction, PluginConfig, PoolSpec, Queue, QueuePriority, QueueRef,
    RunsDirSetting, Sandbox, Service, TopSetting, Trigger, TriggerHook, Workflow, ENV_INSTANCE,
    HOOK_SLOTS, MAX_INSTANCES, MAX_QUEUE_PARALLELISM,
};
pub use namespace::{fold_name, name_segment};
pub use naming::Case;
pub use package::{
    load, load_from, load_settings, FileDiagnostic, FileId, FileImports, InstalledPlugin,
    LoadOptions, LoadedFile, LoadedPackage, PackageImport, PackageOrigin, PluginImport,
    PluginShape, Program, SettingsFile, StdImport, Tree,
};
pub use parser::{parse, parse_settings, Parsed, ParsedSettings};
pub use printer::{format, format_settings, FormatError};
pub use report::{Finding, ImportEdge, LoadOutcome};
pub use resolve::{
    is_reserved_word, reserved_words, resolve, Declared, FileScope, ImportedPlugin, PackageNames,
    ResolveOptions, Resolved,
};
pub use schema::{
    check_top, top_settings, CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType,
    PluginSchema, Schema, Schemas, TopRead, ValueType,
};
pub use semantic::{semantically_eq, StripSpans};
pub use settings::{SettingsEntry, SettingsError, SettingsTree, SettingsValue};
pub use suggest::nearest as nearest_keyword;
pub use triggers::{
    daily_config, fswatch_config, hourly_config, interval_config, manual_config, monthly_config,
    webhook_config, DailyConfig, DayTargetToken, EventKindToken, HourlyConfig, MonthlyConfig,
    OrdinalDayToken, OrdinalToken, WatchConfig, WebhookConfig, FSWATCH_DURATION_KEYS,
    INTERVAL_DURATION_KEYS,
};
pub use warning::ConfigWarning;
