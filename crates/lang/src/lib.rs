//! The afkd language, a hybrid scripting language (`docs/lang-v2.md`, ADR-0083).
//!
//! v2 is built here, beside the v1 pipeline in `afkd-config`; the app loads an entry file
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
//!   and expands the top-level template `for`s at load (lang-v2 §4.1, §4.4, §19.2);
//! - [`check`](mod@check) type-checks every expression, call and statement against
//!   the [`types`] of lang-v2 §5 and the std signatures of §14 (the §18.2 "Types",
//!   "Procs", "Calls" and "Scopes" checks), and every settings body, the `daemon`
//!   block and each companion's config file against its [`schema`] (the "Settings",
//!   "Services", "Agents" and "Daemon and plugins" checks and the §18.3 warnings);
//! - [`schema`] holds the settings schemas of lang-v2 §9-§17, compiled in or read
//!   from a plugin's manifest, the checks every settings body shares, and the
//!   `top.afkd` check and read;
//! - [`ir`] gives a program that checked clean back as owned data, its settings
//!   evaluated and its code resolved (lang-v2 §19.1), which `afkd-config` lowers onto
//!   its runtime model;
//! - [`float`] holds the `float` value, a double that is never NaN or infinite;
//! - [`printer`] prints a file that parses clean back as canonical source, the one
//!   style `afkd fmt` writes, and checks the text reparses to the same tree;
//! - [`diag`] carries those errors and renders them in the §18.1 shape, as text or
//!   as one JSON object per diagnostic;
//! - [`manifest`] reads a plugin's proto 2 `afkd-plugin.toml` into the [`PluginSchema`]
//!   the checker reads (lang-v2 §16.2-§16.4);
//!
//! So it takes no dependency with C code or a platform API, and reaches the operating system
//! in two places only: the [`package`] loader's files, through [`Tree::Disk`] (a browser
//! loads from [`Tree::Memory`]), and the process environment `env.NAME` reads by default
//! ([`ResolveOptions::new`], [`CheckOptions::new`]), which a browser's caller replaces.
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
//! let parsed = parse("heavy :: queue { slots 2 }\n");
//! assert!(parsed.diagnostics.is_empty());
//! assert!(matches!(&parsed.file.items[0], Item::Decl(d) if d.name.ident.name == "heavy"));
//!
//! let src = "b :: agent(claude) { model \"opus\" effort high }\n";
//! let file = SourceFile::new("kanban/kanban.afkd", src);
//! let parsed = parse(file.text());
//! assert_eq!(
//!     parsed.diagnostics[0].render(&file).lines().next(),
//!     Some("kanban/kanban.afkd:1:35: error: missing `;` between two settings on one line"),
//! );
//! ```

pub mod ast;
pub mod check;
pub mod collection;
pub mod consts;
pub mod diag;
pub mod fence;
pub mod float;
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

pub use ast::{
    Block, Body, Comment, Decl, DeclValue, Expr, ExprKind, File, Item, Setting, SettingValue, Stmt,
    StmtKind, Trivia,
};
pub use check::{check, CheckOptions, Checked};
pub use collection::{needs_std_import, std_names, StdBindings};
pub use consts::Value;
pub use diag::{Diagnostic, Label, LabelKind, Position, Severity, SourceFile, Span};
pub use float::Float;
pub use ir::build;
pub use lexer::{
    is_identifier, lex, DurationUnit, Interp, Keyword, Lexed, Segment, Token, TokenKind,
};
pub use naming::Case;
pub use package::{
    load, load_from, load_settings, FileDiagnostic, FileId, FileImports, InstalledPlugin,
    LoadOptions, LoadedFile, LoadedPackage, PackageImport, PackageOrigin, PluginImport,
    PluginShape, Program, SettingsFile, StdImport, Tree,
};
pub use parser::{parse, parse_settings, writes_a_to_range, Parsed, ParsedSettings};
pub use printer::{format, format_settings, FormatError};
pub use resolve::{
    is_reserved_word, reserved_words, resolve, Declared, FileScope, ImportedPlugin, PackageNames,
    ResolveOptions, Resolved, TopName,
};
pub use schema::{
    check_top, top_settings, CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType,
    PluginSchema, Schema, Schemas, TopRead, ValueType,
};
