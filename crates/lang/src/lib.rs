//! The afk language (`docs/language/reference.md`, ADR-0083): lexer, parser, resolver, checker and
//! printer, the runtime config model a checked program lowers onto, and the load that
//! drives the whole pipeline from an entry `.afk` file.
//!
//! The crate must stay buildable for `wasm32-unknown-unknown`, since the site
//! builds it into its checker module and `tools/bcx` never builds that
//! target. So it takes no dependency with C code or a platform API, and touches the OS in
//! three places only: the [`package`] loader's [`Tree::Disk`] (a browser uses
//! [`Tree::Memory`]), the process environment `env.get(name)` reads by default
//! ([`ResolveOptions::new`], [`CheckOptions::new`]), which a browser's caller replaces, and
//! the [`load_config_from`] loader, compiled out of the wasm build. The check of a literal `re`
//! pattern compiles it natively and only parses it in the wasm build ([`re`]).
//!
//! ```
//! use afkd_lang::{lex, parse, Item, SourceFile, TokenKind};
//!
//! let src = "poll :: 1m~3m\n";
//! let lexed = lex(src);
//! assert!(lexed.diagnostics.is_empty());
//! assert!(matches!(lexed.tokens[1].kind, TokenKind::ColonColon));
//!
//! let file = SourceFile::new("kanban/kanban.afk", "limit :: 1_\n");
//! let lexed = lex(file.text());
//! assert_eq!(
//!     lexed.diagnostics[0].render(&file).lines().next(),
//!     Some("kanban/kanban.afk:1:10: error: invalid number `1_`"),
//! );
//!
//! let parsed = parse("heavy :: queue { capacity 2 }\n", &[]);
//! assert!(parsed.diagnostics.is_empty());
//! assert!(matches!(&parsed.file.items[0], Item::Decl(d) if d.name.name == "heavy"));
//!
//! let src = "work_jail :: jail { network [] read_only [ \"/srv\" ] }\n";
//! let file = SourceFile::new("kanban/kanban.afk", src);
//! let parsed = parse(file.text(), &[]);
//! assert_eq!(
//!     parsed.diagnostics[0].render(&file).lines().next(),
//!     Some("kanban/kanban.afk:1:32: error: missing `;` between two settings on one line"),
//! );
//! ```

pub use agent::AgentDecl;
pub use ast::{
    Block, Body, Comment, Decl, DeclValue, Expr, ExprKind, File, Item, Setting, SettingValue, Stmt,
    StmtKind, Trivia,
};
pub use canon::{canonicalize_durations, SettingsSchema};
pub use check::{check, check_with_const_types, CheckOptions, Checked};
#[cfg(any(test, feature = "testutil"))]
pub use check::{is_code_that_never_runs, is_unread_result};
pub use collection::StdBindings;
#[cfg(any(test, feature = "testutil"))]
pub use collection::{
    imports_a_service_kind_from_core, imports_the_library_from_core, needs_std_import, std_names,
    writes_a_retired_agent_spelling, writes_core,
};
pub use consts::{Entries, Value};
pub use diag::{Diagnostic, Label, LabelKind, Lint, Position, Severity, SourceFile, Span};
pub use duration::DurationSpec;
pub use endpoint::{daemon_endpoint, DEFAULT_PORT};
pub use env::{
    bind_run_context, has_context_ref, is_env_name, CONTEXT_KEYS, ENV_SCRATCH_DIR, SCRATCH_BIND,
};
pub use error::ConfigError;
pub use float::Float;
pub use glob::glob_matches;
pub use ir::build;
pub use keymap::{KeyChord, KeyToken, Keymap, NamedKey, Scope};
pub use lexer::{
    is_identifier, lex, DurationUnit, Interp, Keyword, Lexed, Segment, Token, TokenKind,
};
#[cfg(not(target_family = "wasm"))]
pub use loader::{load_config_from, load_docs_from, ConfigOptions};
pub use lower::{agent_for_call, lower, lower_agent, written_trigger_key, LowerError};
pub use model::{
    each_copies, instance_base, instance_family, instance_name, instance_split, machine_copies,
    Agent, BindSetting, Config, Copies, EnvBinding, Instances, LifecycleAction, MachinePattern,
    PluginConfig, PoolSpec, Queue, QueuePriority, QueueRef, RunsDirSetting, Sandbox, Service,
    Trigger, TriggerHook, Workflow, ENV_INSTANCE, HOOK_SLOTS, MAX_INSTANCES, MAX_QUEUE_CAPACITY,
    MAX_QUEUE_WEIGHT,
};
pub use namespace::{fold_name, name_segment, qualified, unqualified, CONFIGURATION_SEPARATOR};
pub use naming::Case;
pub use needless_return::needless_return_findings;
pub use network::{
    is_loopback, parse_network_entry, Destination, EntryHost, EntryPort, NetworkEntry,
    NetworkEntryError,
};
pub use package::{
    declares_main, is_script, load_from, service_names, FileDiagnostic, FileId, FileImports,
    InstalledPlugin, LoadOptions, LoadedFile, LoadedPackage, PackageImport, PackageOrigin,
    PluginImport, PluginShape, Program, SettingsFile, StdImport, Tests, Tree,
};
pub use parser::{parse, parse_settings, Parsed, ParsedSettings, IMPORT_AS};
#[cfg(any(test, feature = "testutil"))]
pub use parser::{type_words, writes_a_slot_without_proc};
pub use pkgdoc::{
    lookup, plugin_packages, render_package, std_packages, DocError, EntryDoc, PackageDoc,
};
#[cfg(any(test, feature = "testutil"))]
pub use printer::{droppable_returns, format};
pub use printer::{fmt_markers, format_settings, FormatError};
pub use reply::{
    ReplyEnum, ReplyShape, ReplyStruct, SchemaForm, Shape, ShapeField, ShapeMember, REPLY_KEY,
};
pub use report::{
    Finding, ImportEdge, LintFinding, LoadOutcome, TestFailure, TestOutcome, WantEdit,
};
pub use resolve::{
    is_inline_proc, is_reserved_word, resolve, written_name, written_owner, Declared, Evaluation,
    FileScope, ImportedPlugin, PackageNames, ResolveOptions, Resolved, Snapshot, TestRan, TestStop,
    UNCONFINED,
};
#[cfg(any(test, feature = "testutil"))]
pub use resolve::{is_unread_local, reserved_words};
pub use schema::{
    CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType, PluginSchema, Schema,
    Schemas, Secrets, StructField, StructSchema, StructTable, StructType, ValueType,
};
pub use semantic::StripSpans;
pub use settings::{SettingsEntry, SettingsError, SettingsTree, SettingsValue};
pub use size::{format_size, parse_size};
pub use stdlib::{os_platform, std_lexicon};
#[cfg(any(test, feature = "testutil"))]
pub use stdlib::{std_at_load, std_functions};
pub use suggest::find_name;
pub use suggest::nearest as nearest_keyword;
pub use tool::{by_name_fault, std_function_fault, two_tools_fault, ProcTool, Tool, ToolDef};
pub use triggers::{
    daily_config, fswatch_config, hourly_config, monthly_config, webhook_config, DailyConfig,
    DayTargetToken, EventKindToken, HourlyConfig, MonthlyConfig, OrdinalDayToken, OrdinalToken,
    WatchConfig, WebhookConfig, FSWATCH_DURATION_KEYS, INTERVAL_DURATION_KEYS, WEEKDAY_TOKENS,
};
pub use unused::{unused_declaration_findings, unused_findings, unused_import_findings};
pub use wants::write_wants;

pub mod agent;
pub mod ast;
pub mod check;
pub mod collection;
pub mod consts;
pub mod csv;
pub mod diag;
mod doc;
mod doctest;
pub mod dollar;
pub mod fence;
pub mod float;
pub mod fmt;
mod frames;
pub mod highlight;
mod inspected;
pub mod interned;
pub mod ir;
pub mod json;
pub mod lexer;
pub mod lint;
pub mod manifest;
pub mod naming;
pub mod package;
pub mod parser;
mod pkgdoc;
mod positionals;
pub mod printer;
mod proc_lines;
mod proc_walk;
pub mod re;
pub mod reply;
pub mod resolve;
mod returns;
pub mod schema;
pub mod stdcore;
mod stdlib;
mod suggest;
pub mod tool;
mod trivia;
pub mod types;
mod wants;

// The runtime config model and its load keep the bar they were written to: no
// `expect` outside tests; the workspace's `unwrap_used` holds the rest.
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod canon;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod duration;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod endpoint;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod env;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod error;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod glob;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod keymap;
#[cfg(not(target_family = "wasm"))]
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod loader;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod lower;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod model;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod namespace;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod needless_return;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod network;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod report;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod semantic;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod settings;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod size;
#[cfg(test)]
mod testload;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod triggers;
#[cfg_attr(not(test), deny(clippy::expect_used))]
mod unused;

/// Repo-wide proptest sample count, four times proptest's stock 256. `PROPTEST_CASES`
/// still overrides it, so a run can dial it up without touching the source.
#[cfg(test)]
pub(crate) const DEFAULT_PROPTEST_CASES: u32 = 1024;
