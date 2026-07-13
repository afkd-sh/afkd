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
//!
//! Boolean guard expressions (ADR-0053) give the lexer its only **operator**
//! tokens: `&&`, `||`, `(`, `)`. Two decisions keep them from disturbing bare
//! values:
//! - Only the two-char sequences `&&`/`||` are operators. A lone `&`/`|` is not a
//!   token boundary and not a fault: `a&b` stays one `Word` and a standalone `&`
//!   lexes as `Word("&")`, which the parser then rejects. The lexer keeps its
//!   "never fails" contract.
//! - `(`/`)` *are* single-char boundaries, so `not(x)` and `(a||b)` need no
//!   spaces. `&&`/`||` split a bare word for the same reason (`a&&b` lexes as the
//!   spaced form), which is what [`starts_operator`] tests for.

/// A lexed token together with the 1-based source line it began on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    /// What kind of token this is.
    pub kind: TokKind,
    /// 1-based line the token began on.
    pub line: usize,
}

/// The kinds of token the lexer produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TokKind {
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
    /// An `&&` — boolean conjunction in an `if` guard (ADR-0053 §2).
    AndAnd,
    /// An `||` — boolean disjunction in an `if` guard (ADR-0053 §2).
    OrOr,
    /// An opening `(` — grouping in an `if` guard (ADR-0053 §2).
    LParen,
    /// A closing `)`.
    RParen,
}

/// Lex `src` into a token stream.
///
/// The lexer itself never fails: malformed-but-tokenizable input is left for the
/// parser to reject. An unterminated string or prompt simply consumes to end of
/// input.
pub(crate) fn lex(src: &str) -> Vec<Token> {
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
            // Any whitespace other than `\n` is horizontal separation between
            // tokens: skipped here, never a statement terminator (`\n` is matched
            // above so it stays a `Newline`, and `\r` folds in as before so CRLF
            // leaves tokens intact — L109). Skipping the *full* `char::is_whitespace`
            // set — not just ` `/`\t`/`\r` — keeps this in step with
            // `is_token_boundary`, which already treats every whitespace char as a
            // boundary. A stray NBSP/FF/VT (U+00A0/U+000C/U+000B) is such a boundary:
            // before this it was neither skipped nor consumed into a word, so the
            // word loop pushed a zero-width `Word("")` and never advanced `i` — a
            // non-terminating lex (L113). Treating it as a separator (like `\r`) is
            // the smallest fix; erroring would need a new fault for input that today
            // only hangs.
            c if c.is_whitespace() => {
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
            '(' => {
                tokens.push(Token {
                    kind: TokKind::LParen,
                    line,
                });
                i += 1;
            }
            ')' => {
                tokens.push(Token {
                    kind: TokKind::RParen,
                    line,
                });
                i += 1;
            }
            // Only the doubled forms are operators (ADR-0053 §4); a lone `&`/`|`
            // falls through to the bare-word arm below.
            '&' | '|' if starts_operator(&chars, i) => {
                tokens.push(Token {
                    kind: if c == '&' {
                        TokKind::AndAnd
                    } else {
                        TokKind::OrOr
                    },
                    line,
                });
                i += 2;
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
                while i < chars.len()
                    && !is_token_boundary(chars[i])
                    && !is_continuation(&chars, i)
                    && !starts_operator(&chars, i)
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

/// The chars that end a bare word. Everything else glues into the word, which
/// decides two DECIDE cases at the lexical level:
/// - D45: a `"` is a boundary, so `run_cmd"x"` lexes as the keyword word plus a
///   separate `Str` — a quote never glues into the preceding word.
/// - D50/D51: a bare value has no boundary before it, so `sleep10s` / `times3`
///   lex as a **single** `Word` (the grammar then rejects it as an unknown step),
///   never as the keyword plus a value.
///
/// This set is kept in step with the main lex loop's whitespace skip (which skips
/// every `char::is_whitespace()` other than `\n`): both treat the full whitespace
/// set as a boundary, so a non-`\n` Unicode whitespace char separates tokens
/// rather than stalling the word loop (L113).
///
/// The guard parens `(`/`)` are boundaries (ADR-0053 §4) so `not(x)` needs no
/// spaces; `&`/`|` deliberately are **not**, so a bare value keeps them (only the
/// doubled operator forms split a word — see [`starts_operator`]).
fn is_token_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, '{' | '}' | '"' | '#' | ',' | ';' | '(' | ')')
}

/// True when `chars[i]` begins one of the two-char guard operators `&&` / `||`
/// (ADR-0053 §4). Read both by the main loop (to emit the token) and by the
/// bare-word loop (to stop before it), so `a&&b` lexes exactly as `a && b` while a
/// lone `&`/`|` glues into the word as it always has.
fn starts_operator(chars: &[char], i: usize) -> bool {
    matches!(
        (chars.get(i), chars.get(i + 1)),
        (Some('&'), Some('&')) | (Some('|'), Some('|'))
    )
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

    fn prompt_tok(s: &str) -> TokKind {
        TokKind::Prompt(s.to_string())
    }

    // --- brace / whitespace tokenization (categories A, L112) ------------------

    #[test]
    fn braces_tokenize_regardless_of_surrounding_whitespace() {
        // A `{`/`}` is its own token whether spaced, glued, or wrapped in tabs;
        // horizontal whitespace between tokens never changes the token stream.
        let baseline = kinds("if x { break }");
        for src in [
            "if x { break }",
            "if x{ break }",
            "if x {break}",
            "if x{break}",
            "if x    {   break   }",
            "if x\t{\tbreak\t}",
        ] {
            assert_eq!(
                kinds(src),
                baseline,
                "brace spacing changed tokens: {src:?}"
            );
        }
        assert_eq!(
            baseline,
            vec![
                word("if"),
                word("x"),
                TokKind::LBrace,
                word("break"),
                TokKind::RBrace,
            ]
        );
    }

    #[test]
    fn mixed_tabs_and_spaces_are_all_separators() {
        // L112: a statement line indented with a mix of tabs and spaces tokenizes
        // exactly as the space-only form — every horizontal whitespace char is a
        // separator, none survives into a token.
        assert_eq!(
            kinds("\t  \trun_cmd \"x\""),
            vec![word("run_cmd"), str_tok("x")]
        );
    }

    // --- operand / keyword gluing (D45/D46/D50/D51, H83/H87) -------------------

    #[test]
    fn a_quote_is_a_token_boundary_so_a_keyword_glued_to_a_string_splits() {
        // D45/D46: a `"` always begins a new token, so `run_cmd"x"` lexes as the
        // keyword word plus a separate `Str` — the keyword is never glued into the
        // string, and the grammar sees `run_cmd "x"`.
        assert_eq!(kinds(r#"run_cmd"x""#), vec![word("run_cmd"), str_tok("x")]);
        assert_eq!(
            kinds(r#"path_exists"p""#),
            vec![word("path_exists"), str_tok("p")]
        );
        assert_eq!(kinds(r#"is_dir"p""#), vec![word("is_dir"), str_tok("p")]);
    }

    #[test]
    fn a_bare_word_glued_to_a_value_is_one_word() {
        // D50/D51: with no boundary between them, a keyword and a following bare
        // value lex as a single `Word` (the grammar later rejects it as an unknown
        // step). Only a boundary char (whitespace, quote, brace, `;`, `#`, `,`)
        // splits a bare run.
        assert_eq!(kinds("sleep10s"), vec![word("sleep10s")]);
        assert_eq!(kinds("times3"), vec![word("times3")]);
    }

    #[test]
    fn duration_and_number_atoms_tokenize_as_single_words() {
        // H83/H87 at the token level: a duration is one bare word (no internal
        // boundary), a compound `2h30m` is likewise one word, but a space inside a
        // value (`10 s`) splits into two atoms — the space is a boundary.
        for d in ["10s", "30m", "1h", "500ms", "0s", "2h30m", "1h5s"] {
            assert_eq!(kinds(d), vec![word(d)], "duration tokenization: {d:?}");
        }
        assert_eq!(kinds("10 s"), vec![word("10"), word("s")]);
    }

    // --- guard operators (ADR-0053 §4) -----------------------------------------

    #[test]
    fn guard_operators_lex_spaced_and_unspaced() {
        // The four operator tokens, and the unspaced forms that must lex identically
        // (`&&`/`||` split a bare word; `(`/`)` are boundaries).
        assert_eq!(
            kinds("a && b || c"),
            vec![
                word("a"),
                TokKind::AndAnd,
                word("b"),
                TokKind::OrOr,
                word("c"),
            ]
        );
        assert_eq!(kinds("a&&b"), kinds("a && b"));
        assert_eq!(kinds("a||b"), kinds("a || b"));
        assert_eq!(
            kinds("not(x)"),
            vec![word("not"), TokKind::LParen, word("x"), TokKind::RParen]
        );
        assert_eq!(kinds("( a || b )"), kinds("(a||b)"));
    }

    #[test]
    fn a_lone_ampersand_or_pipe_stays_a_bare_word() {
        // Only the doubled forms are operators: a single `&`/`|` is neither a token
        // nor a boundary, so it glues into the surrounding word (`a&b` is one word)
        // and stands alone as `Word("&")` for the parser to reject. This is what
        // keeps a leading bare `|` lexing as it did.
        assert_eq!(kinds("a&b"), vec![word("a&b")]);
        assert_eq!(kinds("a|b"), vec![word("a|b")]);
        assert_eq!(kinds("&"), vec![word("&")]);
        assert_eq!(kinds("|"), vec![word("|")]);
        assert_eq!(kinds("| line"), vec![word("|"), word("line")]);
    }

    #[test]
    fn operators_inside_strings_and_prompts_are_untouched() {
        // The string scanner consumes them before the main loop sees them, so a
        // shell `&&` in a `run_cmd` operand — or a `$(…)` in a quoted command —
        // stays one `Str`.
        assert_eq!(
            kinds(r#"run_cmd "git pull && cargo build""#),
            vec![word("run_cmd"), str_tok("git pull && cargo build")]
        );
        assert_eq!(
            one_kind(r#""echo $(date) || true""#),
            str_tok("echo $(date) || true")
        );
        assert_eq!(
            one_kind("\"\"\"\na && (b || c)\n\"\"\""),
            prompt_tok("a && (b || c)")
        );
    }

    // --- semicolons (C, ADR-0007 §2.2) -----------------------------------------

    #[test]
    fn semicolons_lex_to_their_own_tokens() {
        // A `;` is the inline newline; a run of them is a run of `Semi` tokens
        // (C40 — the grammar skips them like blank lines).
        assert_eq!(
            kinds("run_cmd \"a\"; run_cmd \"b\""),
            vec![
                word("run_cmd"),
                str_tok("a"),
                TokKind::Semi,
                word("run_cmd"),
                str_tok("b"),
            ]
        );
        assert_eq!(kinds(";;"), vec![TokKind::Semi, TokKind::Semi]);
    }

    // --- comments (F) ----------------------------------------------------------

    #[test]
    fn comments_are_dropped_to_end_of_line_but_not_inside_strings() {
        // A `#` runs to (not past) the newline and drops the comment text; the
        // newline itself is still emitted. `#` inside a string is ordinary content.
        assert_eq!(
            kinds("run_cmd \"x\" # trailing\nbreak"),
            vec![
                word("run_cmd"),
                str_tok("x"),
                TokKind::Newline,
                word("break"),
            ]
        );
        // F69: a `#` inside a quoted string is not a comment.
        assert_eq!(one_kind(r#""a # b""#), str_tok("a # b"));
        // F72: `##`/`#!`/no-space `#x` are all just comment bodies.
        assert_eq!(kinds("## a"), Vec::<TokKind>::new());
        assert_eq!(kinds("#!x"), Vec::<TokKind>::new());
        assert_eq!(kinds("#nospace"), Vec::<TokKind>::new());
    }

    #[test]
    fn a_comment_only_line_still_ends_in_a_newline() {
        // F65/F68: a full-line comment contributes no token but its newline stays,
        // so a comment between two statements separates them.
        assert_eq!(
            kinds("break\n# a comment\nbreak"),
            vec![
                word("break"),
                TokKind::Newline,
                TokKind::Newline,
                word("break"),
            ]
        );
    }

    // --- strings / prompts (E) -------------------------------------------------

    #[test]
    fn triple_quoted_prompts_single_multi_and_empty() {
        // E58: a `"""…"""` prompt covers a single line, a multi-line dedented body,
        // and the empty prompt.
        assert_eq!(one_kind(r#""""one line""""#), prompt_tok("one line"));
        assert_eq!(one_kind(r#""""""""#), prompt_tok(""));
        assert_eq!(
            one_kind("\"\"\"\n  first\n  second\n\"\"\""),
            prompt_tok("first\nsecond")
        );
    }

    #[test]
    fn triple_quoted_prompt_keeps_embedded_quotes_and_strips_indentation() {
        // E59: embedded single/double quotes survive, and the common indentation is
        // stripped from every line while relative indentation is preserved.
        assert_eq!(
            one_kind("\"\"\"\n    say \"hi\"\n      indented\n    \"\"\""),
            prompt_tok("say \"hi\"\n  indented")
        );
    }

    #[test]
    fn strings_carry_unicode_content_verbatim() {
        // E63: emoji, CJK, and combining marks pass through a `"…"` unchanged.
        assert_eq!(
            one_kind("\"日本語 🚀 e\u{0301}\""),
            str_tok("日本語 🚀 e\u{0301}")
        );
    }

    #[test]
    fn a_multi_kilobyte_string_lexes_to_one_token() {
        // E64: a large single string is one `Str` token (no size-driven split).
        let big = "x".repeat(4096);
        assert_eq!(one_kind(&format!("\"{big}\"")), str_tok(&big));
    }

    // --- encoding / file-level (L) ---------------------------------------------

    #[test]
    fn crlf_line_endings_leave_tokens_intact() {
        // L109: `\r` is skipped as horizontal whitespace and only `\n` terminates,
        // so a CRLF file tokenizes exactly like its LF form — the `\r` never
        // corrupts the adjacent tokens.
        assert_eq!(kinds("a\r\nb"), kinds("a\nb"));
        assert_eq!(
            kinds("workflow w {\r\n  break\r\n}"),
            kinds("workflow w {\n  break\n}")
        );
    }

    #[test]
    fn a_leading_utf8_bom_glues_onto_the_first_word() {
        // L111: a BOM (U+FEFF) is not whitespace, so it is part of the first bare
        // word rather than stripped — `\u{feff}workflow` lexes as one word, which
        // the grammar then rejects cleanly (never silently accepted).
        assert_eq!(kinds("\u{feff}workflow"), vec![word("\u{feff}workflow")]);
    }

    #[test]
    fn non_newline_unicode_whitespace_is_a_separator_not_a_hang() {
        // L113 (the one production fix): NBSP/FF/VT between two words are token
        // separators — they lex to two distinct words, exactly like an ASCII space,
        // rather than stalling the lexer on a zero-width word that never advances.
        for ws in ['\u{a0}', '\u{000c}', '\u{000b}'] {
            let glued = kinds(&format!("workflow{ws}w"));
            assert_eq!(
                glued,
                vec![word("workflow"), word("w")],
                "unicode whitespace U+{:04X} did not separate tokens",
                ws as u32
            );
        }
        // And the whole stream matches the ASCII-space form.
        assert_eq!(kinds("workflow\u{a0}w"), kinds("workflow w"));
    }

    #[test]
    fn no_trailing_newline_and_empty_or_blank_input() {
        // L110: input with no final newline (after a `}` or mid-word) tokenizes to
        // exactly its tokens, no phantom trailing token — the with-newline form is
        // identical but for the extra terminating `Newline`.
        assert_eq!(
            kinds("workflow w {\n}"),
            vec![
                word("workflow"),
                word("w"),
                TokKind::LBrace,
                TokKind::Newline,
                TokKind::RBrace,
            ]
        );
        assert_eq!(kinds("break"), vec![word("break")]);
        // L114: blank and whitespace-only inputs produce only newline/no tokens,
        // never a word.
        assert_eq!(kinds(""), Vec::<TokKind>::new());
        assert_eq!(kinds("   \t  "), Vec::<TokKind>::new());
        assert_eq!(kinds("\u{a0}\u{000c}"), Vec::<TokKind>::new());
        assert_eq!(kinds("\n\n"), vec![TokKind::Newline, TokKind::Newline]);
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
        #![proptest_config(ProptestConfig { cases: crate::DEFAULT_PROPTEST_CASES, max_shrink_iters: 2000, ..ProptestConfig::default() })]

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
