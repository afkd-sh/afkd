//! afkd's config language v2 (`docs/lang-v2.md`, ADR-0083).
//!
//! v2 is built here, beside the v1 pipeline in `afkd-config`, and the daemon does not
//! use it until step 15 of ADR-0083's build order (lang-v2 §21.3), so master stays green
//! while it grows. So far the crate holds the front of the pipeline:
//! - [`lexer`] turns one file's text into tokens with byte spans (lang-v2 §2, §7.11),
//!   collecting every lexical error in the file rather than stopping at the first;
//! - [`diag`] carries those errors and renders them in the §18.1 shape, as text or
//!   as one JSON object per diagnostic.
//!
//! ```
//! use afkd_lang::{lex, SourceFile, TokenKind};
//!
//! let src = "package main\npoll :: 1m to 3m\n";
//! let lexed = lex(src);
//! assert!(lexed.diagnostics.is_empty());
//! assert!(matches!(lexed.tokens[4].kind, TokenKind::ColonColon));
//!
//! let file = SourceFile::new("kanban/main.conf", "limit :: 1_\n");
//! let lexed = lex(file.text());
//! assert_eq!(
//!     lexed.diagnostics[0].render(&file).lines().next(),
//!     Some("kanban/main.conf:1:10: error: invalid number `1_`"),
//! );
//! ```

pub mod diag;
pub mod lexer;

pub use diag::{Diagnostic, Label, LabelKind, Position, Severity, SourceFile, Span};
pub use lexer::{lex, DurationUnit, Interp, Keyword, Lexed, Segment, Token, TokenKind};
