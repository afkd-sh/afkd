//! Generic token-stream machinery.
//!
//! A forward [`Cursor`] over a file's token stream plus the `expect_*`/`read_*`/
//! `skip_*` helpers the grammar productions are built from, a token-kind
//! [`describe`] used for diagnostics, and [`parse_duration`].
//!
//! Pure: this module understands *tokens*, not grammar. It performs no I/O and
//! holds no cross-file state.

use std::time::Duration;

use crate::error::ConfigError;
use crate::lexer::{TokKind, Token};

/// A forward cursor over a file's token stream.
pub(crate) struct Cursor<'t> {
    toks: &'t [Token],
    pos: usize,
}

impl<'t> Cursor<'t> {
    pub(crate) fn new(toks: &'t [Token]) -> Self {
        Cursor { toks, pos: 0 }
    }

    pub(crate) fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }

    /// The cursor's current token index — the progress measure the panic-mode
    /// recovery's cascade guard reads (suppress a new error until the cursor has
    /// advanced past the last sync point).
    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.toks.get(self.pos + offset)
    }

    pub(crate) fn bump(&mut self) -> Option<&Token> {
        let t = self.toks.get(self.pos);
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    /// Skip entry separators: newlines and `;` (the inline newline, ADR-0007
    /// §2.2). A `,` is **not** skipped — it is no longer a separator and the
    /// grammar raises [`ConfigError::StrayComma`] on it instead.
    ///
    /// Returns whether **at least one** separator was skipped. The grammar uses
    /// this to enforce that consecutive statements on one line are separated by a
    /// `;` or newline (ADR-0007 §2.2): a `false` return between two statements is
    /// the "no separator was seen" signal.
    pub(crate) fn skip_separators(&mut self) -> bool {
        let start = self.pos;
        while matches!(
            self.peek().map(|t| &t.kind),
            Some(TokKind::Newline | TokKind::Semi)
        ) {
            self.pos += 1;
        }
        self.pos > start
    }

    /// Peek-only: the kind of the first token *after* the balanced `{ … }` block
    /// starting at the cursor (separators skipped). `None` when the cursor is not
    /// on a `{`, the block is unterminated, or the block ends the stream.
    fn kind_after_block(&self) -> Option<&TokKind> {
        let mut i = self.pos;
        if !matches!(self.toks.get(i).map(|t| &t.kind), Some(TokKind::LBrace)) {
            return None;
        }
        let mut depth = 0usize;
        loop {
            match self.toks.get(i).map(|t| &t.kind) {
                Some(TokKind::LBrace) => depth += 1,
                Some(TokKind::RBrace) => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                None => return None,
                _ => {}
            }
            i += 1;
        }
        while matches!(
            self.toks.get(i).map(|t| &t.kind),
            Some(TokKind::Newline | TokKind::Semi)
        ) {
            i += 1;
        }
        self.toks.get(i).map(|t| &t.kind)
    }

    /// Peek-only: whether the `{ … }` block starting at the cursor is **followed
    /// by another `{`** (separators skipped between them). Used to disambiguate an
    /// `if`-guard command's optional prop bag from the conditional's body block
    /// (ADR-0033 §2): `delete_dir "p" { force true } { … }` has the bag followed by
    /// the body, while `is_file "p" { break }` has the body alone. Returns
    /// `false` when the cursor is not on a `{` or the block is unterminated.
    pub(crate) fn block_followed_by_block(&self) -> bool {
        matches!(self.kind_after_block(), Some(TokKind::LBrace))
    }

    /// Peek-only: whether the `{ … }` block starting at the cursor is followed by a
    /// guard operator (`&&`, `||`) or a closing `)`. Inside a compound guard that
    /// is the "this block is a prop bag, not the if-body" detector (ADR-0053 §5):
    /// `delete_dir "p" { force true } && x` and `(delete_dir "p" { force true })`
    /// both have a bag no compound leaf may carry.
    pub(crate) fn block_followed_by_guard_op(&self) -> bool {
        matches!(
            self.kind_after_block(),
            Some(TokKind::AndAnd | TokKind::OrOr | TokKind::RParen)
        )
    }

    /// Peek-only: whether the `if` guard starting at the cursor is a **compound**
    /// boolean expression rather than a single command (ADR-0053 §5). True when the
    /// guard leads with `not` or `(`, or when an `&&`/`||` appears before the
    /// statement's terminator.
    ///
    /// Balanced `{ … }` blocks are skipped: the bag, the body and the `else` body
    /// are all brace blocks, so an operator inside one belongs to a nested `if`, not
    /// to this guard. The scan is bounded by the statement (a `Newline`, `;` or an
    /// unmatched `}` ends it), so it cannot run away; an unbalanced `{` makes it
    /// stop at end of input and report `false`, leaving the real brace fault to be
    /// raised downstream.
    pub(crate) fn guard_is_compound(&self) -> bool {
        match self.peek().map(|t| &t.kind) {
            Some(TokKind::LParen) => return true,
            Some(TokKind::Word(w)) if w == "not" => return true,
            _ => {}
        }
        let mut depth = 0usize;
        for tok in &self.toks[self.pos..] {
            match &tok.kind {
                TokKind::LBrace => depth += 1,
                TokKind::RBrace if depth == 0 => return false,
                TokKind::RBrace => depth -= 1,
                TokKind::Newline | TokKind::Semi if depth == 0 => return false,
                TokKind::AndAnd | TokKind::OrOr if depth == 0 => return true,
                _ => {}
            }
        }
        false
    }

    /// Whether the token immediately behind the cursor is a closing `}`. The
    /// grammar's statement-separator check uses this because a closing `}` is
    /// itself a valid entry terminator (ADR-0007 §2.2): a block-terminated
    /// statement may be followed by another on the same line with no `;`/newline
    /// (e.g. `times 1 { break }run_cmd "x"`), so a preceding `}` counts as a
    /// separator. Returns `false` at the start of the stream.
    pub(crate) fn prev_is_close_brace(&self) -> bool {
        self.pos
            .checked_sub(1)
            .and_then(|i| self.toks.get(i))
            .is_some_and(|t| matches!(t.kind, TokKind::RBrace))
    }

    /// The line of the current token, or the last token's line at end of input.
    pub(crate) fn current_line(&self) -> usize {
        self.peek()
            .or_else(|| self.toks.last())
            .map_or(0, |t| t.line)
    }
}

// --- small token helpers ---------------------------------------------------

/// Read a required definition-name token — a bare `Word` or a quoted `Str`
/// (ADR-0061 §8, the same widening ADR-0047's `service "bosse (2)"` assumes).
/// A `Str` carries text already decoded by `lex_string`, so a quoted name is
/// returned as its literal content (`"bosse (2)"` ⇒ `bosse (2)`); any `@{…}`
/// marker inside the quotes is kept verbatim for a later loop pass, not resolved
/// here. The fault arms are unchanged: a `{` ⇒ UnexpectedBrace, another token ⇒
/// UnexpectedTopLevel, EOF ⇒ UnclosedBlock at the def line.
pub(crate) fn expect_name(cur: &mut Cursor, line: usize) -> Result<String, ConfigError> {
    read_name(cur, line).map(|(text, _)| text)
}

/// The shared token match behind [`expect_name`] and [`expect_def_name`]: read a
/// required name token and report whether it was a **bare** `Word` (as opposed to
/// a quoted `Str`). Only a bare word is eligible for the `ns::name` split; a
/// quoted name keeps today's behaviour (§9). The fault arms are identical to the
/// old `expect_name`.
fn read_name(cur: &mut Cursor, line: usize) -> Result<(String, bool), ConfigError> {
    match cur.peek().cloned() {
        Some(Token {
            kind: TokKind::Word(w),
            ..
        }) => {
            cur.bump();
            Ok((w, true))
        }
        Some(Token {
            kind: TokKind::Str(s),
            ..
        }) => {
            cur.bump();
            Ok((s, false))
        }
        Some(Token {
            kind: TokKind::LBrace,
            line,
        }) => Err(ConfigError::UnexpectedBrace { line }),
        Some(t) => Err(ConfigError::UnexpectedTopLevel {
            word: describe(&t.kind),
            line: t.line,
        }),
        None => Err(ConfigError::UnclosedBlock { line }),
    }
}

/// A definition name and the namespace split off its bare `ns::name` form
/// (ADR-0072 §1). `name` is always the full literal identity — the namespace is
/// an *additional* record, not carved out of the name — so every existing
/// consumer (duplicate detection, resolution) still sees the whole name. For a
/// bare name with no `::`, or any quoted name, `namespace` is empty.
#[derive(Debug)]
pub(crate) struct DefName {
    pub name: String,
    pub namespace: String,
}

/// Read a required definition name and split its namespace (ADR-0072 §1). Only
/// the seven top-level definition sites use this; reference sites (`foreach … in`,
/// `in_sandbox`) stay on [`expect_name`] and never split. A quoted name never
/// splits (§9): its `namespace` is empty and its `name` is the full decoded
/// content, even for `"a::b::c"`, which as a bare word would nest.
pub(crate) fn expect_def_name(cur: &mut Cursor, line: usize) -> Result<DefName, ConfigError> {
    let (name, is_bare_word) = read_name(cur, line)?;
    let namespace = if is_bare_word {
        split_namespace(&name, line)?
    } else {
        String::new()
    };
    Ok(DefName { name, namespace })
}

/// Split a bare definition name into its namespace (ADR-0073 §1). Nesting is
/// **uncapped**: everything before the **last** `::` is the namespace, so
/// `a::b::c` sits in `a::b`; no `::` yields an empty namespace. Any empty segment
/// (`::x`, `x::`, `::`, `a::::b`) is a hard [`ConfigError::MalformedName`] fault.
///
/// Segments are checked for non-emptiness **only** — the definition side has never
/// required an identifier (`service my-svc` loads today), and this widening does
/// not narrow it. The reference side is stricter; see `consts::is_ns_path`.
fn split_namespace(text: &str, line: usize) -> Result<String, ConfigError> {
    let segs = text.split("::").collect::<Vec<_>>();
    if segs.iter().any(|s| s.is_empty()) {
        return Err(ConfigError::MalformedName {
            name: text.to_string(),
            line,
        });
    }
    Ok(match segs.len() {
        1 => String::new(),
        n => segs[..n - 1].join("::"),
    })
}

/// Read a required scalar value operand — the accept-both analogue of
/// [`expect_name`]. A present value atom (bare `Word`, quoted `Str`, or a
/// `Prompt`) is read *through [`read_opt_value`]*, so the accepted token kinds
/// are exactly the ones the shared value reader accepts; the absence arms replay
/// [`expect_name`]'s faults verbatim so a missing operand keeps its existing
/// error surface (a `{` ⇒ UnexpectedBrace, another token ⇒ UnexpectedTopLevel,
/// EOF ⇒ UnclosedBlock at the def line).
pub(crate) fn expect_value(cur: &mut Cursor, line: usize) -> Result<String, ConfigError> {
    match cur.peek().cloned() {
        Some(Token {
            kind: TokKind::Word(_) | TokKind::Str(_) | TokKind::Prompt(_),
            ..
        }) => {
            // The peek guaranteed a value atom, so `read_opt_value` reads it as
            // `Some`; the `unwrap_or_default` fallback is never taken.
            Ok(read_opt_value(cur).unwrap_or_default())
        }
        Some(Token {
            kind: TokKind::LBrace,
            line,
        }) => Err(ConfigError::UnexpectedBrace { line }),
        Some(t) => Err(ConfigError::UnexpectedTopLevel {
            word: describe(&t.kind),
            line: t.line,
        }),
        None => Err(ConfigError::UnclosedBlock { line }),
    }
}

pub(crate) fn expect_open_brace(cur: &mut Cursor, def_line: usize) -> Result<usize, ConfigError> {
    cur.skip_separators();
    match cur.peek().cloned() {
        Some(Token {
            kind: TokKind::LBrace,
            line,
        }) => {
            cur.bump();
            Ok(line)
        }
        Some(t) => Err(ConfigError::UnexpectedBrace { line: t.line }),
        None => Err(ConfigError::UnclosedBlock { line: def_line }),
    }
}

/// Read a single bare-word or quoted/prompt value, consuming it; `None` when the
/// next token is not a value. The presence distinction lets the generic settings
/// grammar tell a bare flag (`board`) from a key with a value (`board "…"`).
pub(crate) fn read_opt_value(cur: &mut Cursor) -> Option<String> {
    match cur.peek().map(|t| t.kind.clone()) {
        Some(TokKind::Word(w)) => {
            cur.bump();
            Some(w)
        }
        Some(TokKind::Str(s) | TokKind::Prompt(s)) => {
            cur.bump();
            Some(s)
        }
        _ => None,
    }
}

/// Read a single bare-word or quoted/prompt value; empty if none is present.
pub(crate) fn read_value(cur: &mut Cursor) -> String {
    read_opt_value(cur).unwrap_or_default()
}

/// Parse a duration like `1s`, `10m`, `1h`.
pub(crate) fn parse_duration(s: &str) -> Option<Duration> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = num.parse().ok()?;
    // `ms` is the only sub-second unit (the `fswatch` debounce, ADR-0016 §3 `500ms`);
    // `s`/`m`/`h` stay whole-second. Checked before `m` so `ms` is not read as `m`.
    // `checked_mul` keeps an absurd-but-parseable count (e.g. `10000000000000000h`) from
    // overflowing the second total — an un-representable duration reads as invalid
    // (`None`), never a debug panic or a silently-wrapped tiny duration in release.
    Some(match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60)?),
        "h" => Duration::from_secs(n.checked_mul(3600)?),
        _ => return None,
    })
}

/// Skip a whole statement: its header tokens up to a newline and, if a block
/// follows, the balanced block. Used to pass over an unrecognized body property
/// once it has been recorded for validation.
pub(crate) fn skip_statement(cur: &mut Cursor) {
    while let Some(kind) = cur.peek().map(|t| t.kind.clone()) {
        match kind {
            // A newline or `;` both end the statement (ADR-0007 §2.2).
            TokKind::Newline | TokKind::Semi => {
                cur.bump();
                return;
            }
            TokKind::LBrace => {
                skip_block(cur);
                return;
            }
            TokKind::RBrace => return,
            _ => {
                cur.bump();
            }
        }
    }
}

/// Skip a balanced `{ … }` block, assuming the cursor is on the opening brace.
fn skip_block(cur: &mut Cursor) {
    let mut depth = 0usize;
    while let Some(kind) = cur.peek().map(|t| t.kind.clone()) {
        match kind {
            TokKind::LBrace => {
                depth += 1;
                cur.bump();
            }
            TokKind::RBrace => {
                cur.bump();
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
            _ => {
                cur.bump();
            }
        }
    }
}

/// A short human description of a token kind, for diagnostics.
pub(crate) fn describe(kind: &TokKind) -> String {
    match kind {
        TokKind::Word(w) => w.clone(),
        TokKind::Str(s) => format!("\"{s}\""),
        TokKind::Prompt(_) => "\"\"\"…\"\"\"".to_string(),
        TokKind::LBrace => "{".to_string(),
        TokKind::RBrace => "}".to_string(),
        TokKind::Comma => ",".to_string(),
        TokKind::Semi => ";".to_string(),
        TokKind::Newline => "newline".to_string(),
        TokKind::AndAnd => "&&".to_string(),
        TokKind::OrOr => "||".to_string(),
        TokKind::LParen => "(".to_string(),
        TokKind::RParen => ")".to_string(),
    }
}

#[cfg(test)]
mod tests {
    //! Property tests for [`parse_duration`], the one pure transform this module
    //! owns. Bounded: numeric magnitudes are kept far below an overflowing
    //! multiply, and arbitrary inputs are length-capped.

    use std::time::Duration;

    use proptest::prelude::*;

    use super::*;
    use crate::error::ConfigError;
    use crate::lexer::{TokKind, Token};

    fn tok(kind: TokKind, line: usize) -> Token {
        Token { kind, line }
    }

    fn word(w: &str, line: usize) -> Token {
        tok(TokKind::Word(w.into()), line)
    }

    /// `expect_name` returns a bare word *or* a quoted string's decoded content
    /// (ADR-0061 §8), and raises the right fault for each non-name lead: a `{` ⇒
    /// UnexpectedBrace, another token ⇒ UnexpectedTopLevel, EOF ⇒ UnclosedBlock
    /// at the def line.
    #[test]
    fn expect_name_reads_a_word_or_string_and_faults_otherwise() {
        let toks = [word("hello", 3)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(expect_name(&mut cur, 1).unwrap(), "hello");

        // A quoted string is now accepted, returning its decoded content and
        // advancing the cursor past it.
        let toks = [tok(TokKind::Str("x".into()), 5), word("next", 5)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(expect_name(&mut cur, 1).unwrap(), "x");
        assert!(matches!(cur.peek(), Some(Token { line: 5, .. })));

        // A leading `{` is an UnexpectedBrace at the brace's line.
        let toks = [tok(TokKind::LBrace, 4)];
        let mut cur = Cursor::new(&toks);
        assert!(matches!(
            expect_name(&mut cur, 1),
            Err(ConfigError::UnexpectedBrace { line: 4 })
        ));

        // A genuine non-name token (a triple-quoted prompt) is still an
        // UnexpectedTopLevel carrying its describe.
        let toks = [tok(TokKind::Prompt("p".into()), 6)];
        let mut cur = Cursor::new(&toks);
        match expect_name(&mut cur, 1) {
            Err(ConfigError::UnexpectedTopLevel { word, line }) => {
                assert_eq!(word, "\"\"\"…\"\"\"");
                assert_eq!(line, 6);
            }
            other => panic!("expected UnexpectedTopLevel, got {other:?}"),
        }

        // EOF reports the unclosed block at the passed def line.
        let toks: [Token; 0] = [];
        let mut cur = Cursor::new(&toks);
        assert!(matches!(
            expect_name(&mut cur, 9),
            Err(ConfigError::UnclosedBlock { line: 9 })
        ));
    }

    /// `expect_def_name` splits a bare `ns::name` into its namespace and full name
    /// (ADR-0073 §1): a bare word records everything before the **last** `::` as its
    /// namespace at any depth, a bare word with none records the empty namespace,
    /// and — the §9 lock — a quoted name never splits at all (its `::` is literal
    /// content, not a separator), so it stays global however deep it looks.
    #[test]
    fn expect_def_name_splits_a_bare_namespace_but_not_a_quoted_name() {
        // A bare `ns::name`: the leading segment is the namespace, the whole word
        // stays the name (identity is preserved for step 1's unchanged resolution).
        let toks = [word("foo::bosse", 3)];
        let mut cur = Cursor::new(&toks);
        let def = expect_def_name(&mut cur, 1).unwrap();
        assert_eq!(def.name, "foo::bosse");
        assert_eq!(def.namespace, "foo");

        // A bare word with no `::`: empty namespace, unchanged behaviour.
        let toks = [word("bosse", 3)];
        let mut cur = Cursor::new(&toks);
        let def = expect_def_name(&mut cur, 1).unwrap();
        assert_eq!(def.name, "bosse");
        assert_eq!(def.namespace, "");

        // Depth 3 and depth 5: the namespace is the full parent path, uncapped. The
        // def side never required `IDENT`, so a wide/combining/non-ASCII path splits
        // like any other.
        for (text, ns) in [
            ("räksmörgås::日本::e\u{0301}tage", "räksmörgås::日本"),
            ("a::b::c::d::e", "a::b::c::d"),
        ] {
            let toks = [word(text, 3)];
            let mut cur = Cursor::new(&toks);
            let def = expect_def_name(&mut cur, 1).unwrap();
            assert_eq!(def.name, text);
            assert_eq!(def.namespace, ns);
        }

        // §9: a quoted name is a single decoded atom, so its `::` never separates —
        // a `"a::b::c"` that would nest as a bare word stays a flat global name.
        let toks = [tok(TokKind::Str("a::b::c".into()), 5)];
        let mut cur = Cursor::new(&toks);
        let def = expect_def_name(&mut cur, 1).unwrap();
        assert_eq!(def.name, "a::b::c");
        assert_eq!(def.namespace, "");
    }

    /// `expect_def_name` hard-faults a malformed bare namespace (ADR-0073 §1): any
    /// empty segment. Depth itself is no longer a fault (nesting is uncapped); a
    /// quoted name is exempt from splitting entirely (tested above).
    #[test]
    fn expect_def_name_faults_a_malformed_bare_namespace() {
        // Any empty segment — every `::`-separated segment must be non-empty.
        for bad in ["::x", "x::", "::", "a::::b"] {
            let toks = [word(bad, 3)];
            let mut cur = Cursor::new(&toks);
            match expect_def_name(&mut cur, 7) {
                Err(ConfigError::MalformedName { name, line }) => {
                    assert_eq!(name, bad);
                    assert_eq!(line, 7);
                }
                other => panic!("expected MalformedName for `{bad}`, got {other:?}"),
            }
        }
    }

    /// `expect_value` reads a present value atom through `read_opt_value`
    /// (accepting a bare word *or* a quoted string), and replays `expect_name`'s
    /// faults on absence: a `{` ⇒ UnexpectedBrace, EOF ⇒ UnclosedBlock at the
    /// def line.
    #[test]
    fn expect_value_reads_bare_or_quoted_and_faults_otherwise() {
        // A bare word is read verbatim.
        let toks = [word("bare", 3)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(expect_value(&mut cur, 1).unwrap(), "bare");

        // A quoted value is accepted too — the accept-both path.
        let toks = [tok(TokKind::Str("quoted".into()), 3)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(expect_value(&mut cur, 1).unwrap(), "quoted");

        // A leading `{` is an UnexpectedBrace at the brace's line.
        let toks = [tok(TokKind::LBrace, 4)];
        let mut cur = Cursor::new(&toks);
        assert!(matches!(
            expect_value(&mut cur, 1),
            Err(ConfigError::UnexpectedBrace { line: 4 })
        ));

        // A stray non-value token (a `,`) is an UnexpectedTopLevel.
        let toks = [tok(TokKind::Comma, 5)];
        let mut cur = Cursor::new(&toks);
        match expect_value(&mut cur, 1) {
            Err(ConfigError::UnexpectedTopLevel { word, line }) => {
                assert_eq!(word, ",");
                assert_eq!(line, 5);
            }
            other => panic!("expected UnexpectedTopLevel, got {other:?}"),
        }

        // EOF reports the unclosed block at the passed def line.
        let toks: [Token; 0] = [];
        let mut cur = Cursor::new(&toks);
        assert!(matches!(
            expect_value(&mut cur, 9),
            Err(ConfigError::UnclosedBlock { line: 9 })
        ));
    }

    /// `expect_open_brace` consumes a brace, and faults on a non-brace token
    /// (its line) or EOF (the def line).
    #[test]
    fn expect_open_brace_consumes_or_faults() {
        let toks = [tok(TokKind::LBrace, 2)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(expect_open_brace(&mut cur, 1).unwrap(), 2);

        let toks = [word("oops", 6)];
        let mut cur = Cursor::new(&toks);
        assert!(matches!(
            expect_open_brace(&mut cur, 1),
            Err(ConfigError::UnexpectedBrace { line: 6 })
        ));

        let toks: [Token; 0] = [];
        let mut cur = Cursor::new(&toks);
        assert!(matches!(
            expect_open_brace(&mut cur, 7),
            Err(ConfigError::UnclosedBlock { line: 7 })
        ));
    }

    /// The value readers return `None`/empty on a non-value lead token.
    #[test]
    fn readers_return_none_on_a_non_value_token() {
        // A `{` is not a value atom.
        let make = || [tok(TokKind::LBrace, 1)];

        let toks = make();
        let mut cur = Cursor::new(&toks);
        assert_eq!(read_opt_value(&mut cur), None);

        // read_opt_value also accepts Str/Prompt atoms.
        let toks = [tok(TokKind::Prompt("p".into()), 1)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(read_opt_value(&mut cur).as_deref(), Some("p"));

        // read_value defaults to empty when no value is present.
        let toks = [tok(TokKind::RBrace, 1)];
        let mut cur = Cursor::new(&toks);
        assert_eq!(read_value(&mut cur), "");
    }

    /// `skip_statement` skips a balanced trailing block (covering `skip_block`'s
    /// depth unwind back to zero), stopping after the closing brace.
    #[test]
    fn skip_statement_skips_a_balanced_block() {
        // `key { a { b } } next` — skipping the statement consumes through the
        // matched outer `}`, leaving `next` as the cursor's current token.
        let toks = [
            word("key", 1),
            tok(TokKind::LBrace, 1),
            word("a", 1),
            tok(TokKind::LBrace, 1),
            word("b", 1),
            tok(TokKind::RBrace, 1),
            tok(TokKind::RBrace, 1),
            word("next", 2),
        ];
        let mut cur = Cursor::new(&toks);
        // Consume the leading key, then skip its block-bearing statement.
        cur.bump();
        skip_statement(&mut cur);
        assert!(matches!(
            cur.peek().map(|t| &t.kind),
            Some(TokKind::Word(w)) if w == "next"
        ));
    }

    /// `describe` renders a short label for every token kind.
    #[test]
    fn describe_labels_every_token_kind() {
        assert_eq!(describe(&TokKind::Word("foo".into())), "foo");
        assert_eq!(describe(&TokKind::Str("s".into())), "\"s\"");
        assert_eq!(describe(&TokKind::Prompt("p".into())), "\"\"\"…\"\"\"");
        assert_eq!(describe(&TokKind::LBrace), "{");
        assert_eq!(describe(&TokKind::RBrace), "}");
        assert_eq!(describe(&TokKind::Comma), ",");
        assert_eq!(describe(&TokKind::Semi), ";");
        assert_eq!(describe(&TokKind::Newline), "newline");
        assert_eq!(describe(&TokKind::AndAnd), "&&");
        assert_eq!(describe(&TokKind::OrOr), "||");
        assert_eq!(describe(&TokKind::LParen), "(");
        assert_eq!(describe(&TokKind::RParen), ")");
    }

    /// `guard_is_compound` (ADR-0053 §5) decides the bag policy for a whole guard.
    /// A solo command is not compound; a leading `not`/`(` or an `&&`/`||` before
    /// the statement's terminator is. An operator nested inside a `{ … }` block
    /// belongs to an inner `if`, so it leaves the outer guard solo.
    #[test]
    fn guard_is_compound_sees_operators_only_at_the_statement_level() {
        // `<toks>` are the guard's tokens, positioned as `parse_guard` sees them
        // (just past the `if`).
        let compound = |src: &str| {
            let toks = crate::lexer::lex(src);
            Cursor::new(&toks).guard_is_compound()
        };

        assert!(!compound(r#"is_file "p" { break }"#));
        assert!(!compound(r#"delete_dir "p" { force true } { break }"#));
        assert!(compound(r#"not is_file "p" { break }"#));
        assert!(compound(r#"(is_file "p") { break }"#));
        assert!(compound(r#"is_file "p" && is_dir "q" { break }"#));
        assert!(compound(r#"is_file "p" || is_dir "q" { break }"#));

        // An operator inside the body block is a nested `if`'s, not this guard's.
        assert!(!compound(r#"is_file "p" { if a && b { break } }"#));
        // The scan stops at the statement terminator: a `&&` on the *next* line
        // belongs to another statement.
        assert!(!compound("is_file \"p\" { break }\nx && y"));
        // An unbalanced `{` makes the scan run to end of input and report solo; the
        // brace fault is raised downstream.
        assert!(!compound(r#"is_file "p" { break"#));
    }

    /// The `ms` (millisecond) suffix the `fswatch` debounce needs (ADR-0016 §3
    /// `500ms`) parses to a sub-second [`Duration`]; the whole-second `s`/`m`/`h`
    /// units are unaffected (no existing config uses `ms`), and a bare `m` still
    /// reads as minutes (the `ms` arm is checked first so it is not swallowed).
    #[test]
    fn ms_suffix_parses_to_milliseconds() {
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("0ms"), Some(Duration::from_millis(0)));
        assert_eq!(parse_duration("1500ms"), Some(Duration::from_millis(1500)));
        // The whole-second units stay whole-second, and a bare `m` is still minutes.
        assert_eq!(parse_duration("1s"), Some(Duration::from_secs(1)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        // A malformed sub-second unit (not `ms`) is still rejected.
        assert_eq!(parse_duration("5mss"), None);
        assert_eq!(parse_duration("5us"), None);
    }

    #[test]
    fn out_of_range_duration_is_rejected_not_overflowed() {
        // A value that parses as a `u64` but whose `× 60` / `× 3600` would overflow must
        // read as an invalid (out-of-range) duration — `None` — rather than panicking
        // (debug) or silently wrapping to a tiny duration (release). `1e16 h × 3600`
        // exceeds `u64::MAX`, as does `4e17 m × 60`.
        assert_eq!(parse_duration("10000000000000000h"), None);
        assert_eq!(parse_duration("400000000000000000m"), None);
        // A representable large duration still parses (no false rejection).
        assert_eq!(
            parse_duration("1000000h"),
            Some(Duration::from_secs(3_600_000_000))
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: crate::DEFAULT_PROPTEST_CASES, max_shrink_iters: 2000, ..ProptestConfig::default() })]

        /// A well-formed `N{unit}` duration parses to the expected number of seconds.
        /// `n` is bounded so `n * 3600` cannot overflow.
        #[test]
        fn wellformed_duration_roundtrips(
            n in 0u64..1_000_000,
            unit in prop_oneof![Just('s'), Just('m'), Just('h')]
        ) {
            let text = format!("{n}{unit}");
            let expected = match unit {
                's' => n,
                'm' => n * 60,
                'h' => n * 3600,
                _ => unreachable!(),
            };
            prop_assert_eq!(parse_duration(&text), Some(Duration::from_secs(expected)));
        }

        /// Duration parsing never panics on small arbitrary input (length ≤ 8 keeps
        /// any numeric portion far below an overflowing multiply).
        #[test]
        fn duration_parse_never_panics(
            text in prop::string::string_regex("[0-9smhx]{0,8}").expect("valid regex")
        ) {
            let _ = parse_duration(&text);
        }
    }
}
