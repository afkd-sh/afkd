//! The DSL lexer.
//!
//! Turns source text into a flat token stream. Comments (`#` to end of line)
//! are dropped. Whitespace separates tokens; newlines are emitted as explicit
//! [`TokKind::Newline`] tokens because a statement ends at a newline, a `;`, or a
//! `}` (ADR-0007 §2.2), while blocks may span newlines freely. A `;` lexes to its
//! own [`TokKind::Semi`] — the inline form of a newline.
//!
//! A `\` at end of a physical line is a line-continuation: the terminating
//! newline is suppressed so the next physical line continues the same statement
//! (ADR-0022). The `\` may be followed by an optional run of horizontal
//! whitespace before the newline (or end of input). A mid-line `\` is not a
//! continuation and keeps its ordinary word-joining behaviour.

/// A lexed token together with the 1-based source line it began on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// What kind of token this is.
    pub kind: TokKind,
    /// 1-based line the token began on.
    pub line: usize,
}

/// The kinds of token the lexer produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokKind {
    /// A bare word: identifier, kind name, duration, integer, or unquoted value.
    Word(String),
    /// A double-quoted string with escapes already resolved.
    Str(String),
    /// A `"""…"""` triple-quoted prompt with common indentation stripped.
    Prompt(String),
    /// An opening `{`.
    LBrace,
    /// A closing `}`.
    RBrace,
    /// A `,` — no longer a separator (lists are space-separated). Kept solely so
    /// the grammar can raise a helpful migration error (ADR-0007 §2.1).
    Comma,
    /// A `;` — the inline form of a newline, separating entries on one line
    /// (ADR-0007 §2.2).
    Semi,
    /// A statement-terminating newline.
    Newline,
}

/// Lex `src` into a token stream.
///
/// The lexer itself never fails: malformed-but-tokenizable input is left for the
/// parser to reject. An unterminated string or prompt simply consumes to end of
/// input.
pub fn lex(src: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut line = 1usize;

    while i < chars.len() {
        if is_continuation(&chars, i) {
            let (next, crossed_newline) = consume_continuation(&chars, i);
            i = next;
            if crossed_newline {
                line += 1;
            }
            continue; // emit NO Newline token
        }
        let c = chars[i];
        match c {
            '\n' => {
                tokens.push(Token {
                    kind: TokKind::Newline,
                    line,
                });
                line += 1;
                i += 1;
            }
            ' ' | '\t' | '\r' => {
                i += 1;
            }
            '#' => {
                // Comment: skip to (but not past) the newline.
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '{' => {
                tokens.push(Token {
                    kind: TokKind::LBrace,
                    line,
                });
                i += 1;
            }
            '}' => {
                tokens.push(Token {
                    kind: TokKind::RBrace,
                    line,
                });
                i += 1;
            }
            ',' => {
                tokens.push(Token {
                    kind: TokKind::Comma,
                    line,
                });
                i += 1;
            }
            ';' => {
                tokens.push(Token {
                    kind: TokKind::Semi,
                    line,
                });
                i += 1;
            }
            '"' => {
                if chars[i..].starts_with(&['"', '"', '"']) {
                    let (text, consumed, newlines) = lex_prompt(&chars[i + 3..]);
                    tokens.push(Token {
                        kind: TokKind::Prompt(text),
                        line,
                    });
                    i += 3 + consumed;
                    line += newlines;
                } else {
                    let (text, consumed, newlines) = lex_string(&chars[i + 1..]);
                    tokens.push(Token {
                        kind: TokKind::Str(text),
                        line,
                    });
                    i += 1 + consumed;
                    line += newlines;
                }
            }
            _ => {
                let start = i;
                while i < chars.len() && !is_token_boundary(chars[i]) && !is_continuation(&chars, i)
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                tokens.push(Token {
                    kind: TokKind::Word(word),
                    line,
                });
            }
        }
    }

    tokens
}

fn is_token_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, '{' | '}' | '"' | '#' | ',' | ';')
}

/// True when `chars[i]` begins a line-continuation: a `\` followed by an
/// optional run of horizontal whitespace (` `, `\t`, `\r`) and then a `\n` or
/// end of input. A mid-line `\` (followed by non-whitespace) is not a
/// continuation and keeps its ordinary word-joining behaviour (ADR-0022).
fn is_continuation(chars: &[char], i: usize) -> bool {
    if chars.get(i) != Some(&'\\') {
        return false;
    }
    let mut j = i + 1;
    while matches!(chars.get(j), Some(' ' | '\t' | '\r')) {
        j += 1;
    }
    matches!(chars.get(j), Some('\n') | None)
}

/// Consume a continuation starting at `chars[i]` (the `\`, the trailing
/// horizontal whitespace, and the `\n` if present). Returns
/// `(new_index, crossed_newline)`. The caller must have confirmed
/// `is_continuation(chars, i)`.
fn consume_continuation(chars: &[char], i: usize) -> (usize, bool) {
    let mut j = i + 1;
    while matches!(chars.get(j), Some(' ' | '\t' | '\r')) {
        j += 1;
    }
    match chars.get(j) {
        Some('\n') => (j + 1, true), // consume the newline too
        _ => (j, false),             // EOI: no newline to cross
    }
}

/// Lex the body of a normal `"…"` string, given the characters after the
/// opening quote. Returns (text, chars consumed including the closing quote,
/// newlines crossed).
fn lex_string(chars: &[char]) -> (String, usize, usize) {
    let mut out = String::new();
    let mut i = 0;
    let mut newlines = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                match chars[i + 1] {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                i += 2;
            }
            '"' => {
                return (out, i + 1, newlines);
            }
            '\n' => {
                newlines += 1;
                out.push('\n');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    // Unterminated: consume to end of input.
    (out, i, newlines)
}

/// Lex the body of a `"""…"""` prompt, given the characters after the opening
/// triple quote. Returns (dedented text, chars consumed including the closing
/// triple quote, newlines crossed).
fn lex_prompt(chars: &[char]) -> (String, usize, usize) {
    let mut raw = String::new();
    let mut i = 0;
    let mut newlines = 0;
    while i < chars.len() {
        if chars[i..].starts_with(&['"', '"', '"']) {
            return (dedent(&raw), i + 3, newlines);
        }
        if chars[i] == '\n' {
            newlines += 1;
        }
        raw.push(chars[i]);
        i += 1;
    }
    // Unterminated: consume to end of input.
    (dedent(&raw), i, newlines)
}

/// Strip the indentation common to all non-blank lines, dropping the leading
/// blank line (from the newline right after the opening `"""`) and the trailing
/// line that holds only the closing delimiter's indentation.
pub(crate) fn dedent(text: &str) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > 1 && lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    if lines.len() > 1 && lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if lines.iter().all(|l| l.trim().is_empty()) {
        return String::new();
    }

    let common = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l))
        .min()
        .unwrap_or(0);

    lines
        .iter()
        .map(|l| {
            // Strip the common indent only when the line actually has that many leading
            // whitespace *chars* — those are all ` `/`\t` (ASCII, one byte each), so the
            // byte index `common` is a valid char boundary. Testing `l.len()` (bytes)
            // instead let a "blank" line of multi-byte Unicode whitespace into the slice
            // branch and panicked mid-codepoint; such a line falls to `trim_start`.
            if leading_ws(l) >= common {
                &l[common..]
            } else {
                l.trim_start()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn leading_ws(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Lex `src` and return the kind of its single expected token.
    fn one_kind(src: &str) -> TokKind {
        let toks = lex(src);
        assert_eq!(toks.len(), 1, "expected exactly one token from {src:?}");
        toks[0].kind.clone()
    }

    /// Lex `src` and collect just the token kinds, dropping line info.
    fn kinds(src: &str) -> Vec<TokKind> {
        lex(src).into_iter().map(|t| t.kind).collect()
    }

    fn word(s: &str) -> TokKind {
        TokKind::Word(s.to_string())
    }

    fn str_tok(s: &str) -> TokKind {
        TokKind::Str(s.to_string())
    }

    // --- line continuation (ADR-0022) ------------------------------------------

    #[test]
    fn continuation_after_space_joins_lines() {
        // A `\` after a space continues: the wrapped form lexes identically to
        // the one-line form, with no `Newline` at the break.
        let wrapped = kinds("read_only \"a\" \"b\" \\\n\"c\"");
        let oneline = kinds("read_only \"a\" \"b\" \"c\"");
        assert_eq!(wrapped, oneline);
        assert!(!wrapped.contains(&TokKind::Newline));
    }

    #[test]
    fn continuation_after_quoted_string() {
        // `"x"\`⏎`"y"` — `\` glued to a closing quote continues.
        assert_eq!(kinds("\"x\"\\\n\"y\""), vec![str_tok("x"), str_tok("y")]);
    }

    #[test]
    fn continuation_after_glued_bare_word() {
        // P1: `args foo bar\`⏎`baz` — `\` glued to a bare word continues, and
        // the word is `Word("bar")`, not `Word("bar\")`.
        assert_eq!(
            kinds("args foo bar\\\nbaz"),
            vec![word("args"), word("foo"), word("bar"), word("baz")]
        );
    }

    #[test]
    fn trailing_hspace_after_backslash_still_continues() {
        // Horizontal whitespace between `\` and the newline is tolerated.
        assert_eq!(kinds("a \\   \nb"), vec![word("a"), word("b")]);
        assert!(!kinds("a \\   \nb").contains(&TokKind::Newline));
    }

    #[test]
    fn line_counter_correct_after_continuations() {
        // One continuation: the post-break token is still on physical line 2.
        let toks = lex("a \\\nb");
        let b = toks.iter().find(|t| t.kind == word("b")).unwrap();
        assert_eq!(b.line, 2);

        // Two stacked continuations: the post-break token is on physical line 3.
        let toks = lex("a \\\nb \\\nc");
        let c = toks.iter().find(|t| t.kind == word("c")).unwrap();
        assert_eq!(c.line, 3);
    }

    #[test]
    fn mid_word_backslash_is_one_word() {
        // A mid-word `\` (not at end of line) joins the word, unchanged.
        assert_eq!(one_kind("a\\b"), word("a\\b"));
    }

    #[test]
    fn backslash_in_string_untouched() {
        // A `\` before a real newline inside a `"…"` string is the existing
        // escape/passthrough behaviour, not a continuation.
        assert_eq!(one_kind("\"a\\\nb\""), str_tok("a\\\nb"));
    }

    #[test]
    fn backslash_in_prompt_untouched() {
        // A `\` before a newline inside a `"""…"""` prompt stays prompt text.
        assert_eq!(
            one_kind("\"\"\"\nline\\\nmore\n\"\"\""),
            TokKind::Prompt("line\\\nmore".to_string())
        );
    }

    #[test]
    fn backslash_in_comment_untouched() {
        // `# a\`⏎`b` — the `\` is comment text; the comment ends at the newline,
        // a `Newline` is emitted, and `b` is a separate word on the next line.
        assert_eq!(kinds("# a\\\nb"), vec![TokKind::Newline, word("b")]);
    }

    #[test]
    fn trailing_backslash_at_eoi_no_panic() {
        // A trailing `\` at end of input is a harmless no-op continuation: it
        // emits no spurious token after `Word("a")`.
        assert_eq!(kinds("a\\"), vec![word("a")]);
    }

    #[test]
    fn crlf_continuation() {
        // P2: `\``\r\n` continues; the post-break token is on physical line 2.
        let toks = lex("a\\\r\nb");
        assert_eq!(kinds("a\\\r\nb"), vec![word("a"), word("b")]);
        let b = toks.iter().find(|t| t.kind == word("b")).unwrap();
        assert_eq!(b.line, 2);

        // `\``\r` at end of input is a harmless no-op continuation.
        assert_eq!(kinds("a\\\r"), vec![word("a")]);
    }

    #[test]
    fn escaped_quote_in_string_is_resolved() {
        // `"\""` — a quoted string whose only content is an escaped quote. The
        // property generator excludes `"` and `\`, so this is covered only here.
        assert_eq!(one_kind(r#""\"""#), TokKind::Str("\"".to_string()));
    }

    #[test]
    fn escaped_backslash_in_string_is_resolved() {
        assert_eq!(one_kind(r#""a\\b""#), TokKind::Str("a\\b".to_string()));
    }

    #[test]
    fn newline_and_tab_escapes_are_resolved() {
        assert_eq!(
            one_kind(r#""a\nb\tc""#),
            TokKind::Str("a\nb\tc".to_string())
        );
    }

    #[test]
    fn unknown_escape_passes_through_with_backslash() {
        // `\q` is not a recognized escape: the backslash and the char are kept.
        assert_eq!(one_kind(r#""a\qb""#), TokKind::Str("a\\qb".to_string()));
    }

    #[test]
    fn mixed_escapes_round_trip_together() {
        // A quote, a backslash, and a tab in one literal: `"\"\\\t"`.
        assert_eq!(one_kind(r#""\"\\\t""#), TokKind::Str("\"\\\t".to_string()));
    }

    #[test]
    fn unterminated_string_consumes_to_end_of_input() {
        // No closing quote: the lexer consumes the rest as the string body
        // rather than failing (rejection is the parser's job).
        assert_eq!(one_kind(r#""no end"#), TokKind::Str("no end".to_string()));
    }

    #[test]
    fn trailing_escape_at_end_of_input_is_kept_literally() {
        // A lone trailing backslash (no following char) is emitted as-is.
        assert_eq!(one_kind("\"ab\\"), TokKind::Str("ab\\".to_string()));
    }

    // --- the dedent transform --------------------------------------------------
    //
    // SAFETY: the generated text is bounded — a few short lines, each a bounded
    // whitespace prefix plus bounded ASCII content.

    /// A bounded block of indented text for the dedent property: a few lines, each
    /// a bounded space/tab prefix plus bounded ASCII content.
    fn arb_indented_text() -> impl Strategy<Value = String> {
        let line = (
            prop::collection::vec(prop_oneof![Just(' '), Just('\t')], 0..8),
            prop::string::string_regex("[a-z]{0,8}").expect("valid regex"),
        )
            .prop_map(|(ws, content)| {
                let mut s: String = ws.into_iter().collect();
                s.push_str(&content);
                s
            });
        prop::collection::vec(line, 0..6).prop_map(|lines| lines.join("\n"))
    }

    #[test]
    fn dedent_handles_a_unicode_whitespace_blank_line() {
        // A "blank" line whose only content is a *multi-byte* whitespace char (here a
        // non-breaking space, U+00A0 = two UTF-8 bytes) — common when prompt text is
        // pasted from a browser/doc. `leading_ws` counts only ` `/`\t`, so this line
        // contributes nothing to the common indent; it must be trimmed away, never
        // sliced mid-codepoint. Before the fix this panicked ("byte index 1 is not a
        // char boundary") because the strip test used the byte length, not the leading
        // whitespace-char count.
        assert_eq!(dedent(" x\n\u{a0}\n y"), "x\n\ny");
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 2000, ..ProptestConfig::default() })]

        /// Dedent terminates and leaves at least one non-blank line flush left (its
        /// common indentation fully removed), unless the result has no content.
        #[test]
        fn dedent_removes_common_indentation(text in arb_indented_text()) {
            let out = dedent(&text);
            let nonblank: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
            if !nonblank.is_empty() {
                let min = nonblank.iter().map(|l| leading_ws(l)).min().unwrap();
                prop_assert_eq!(min, 0);
            }
        }
    }
}
