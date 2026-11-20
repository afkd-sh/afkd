//! The number and bool packages' text readers (reference §14.9), shared by a run and a call at
//! load: `int.from_str`, `float.from_str`, `bool.from_str` and `bool.parse_str`, each over the
//! text as the literals spell it, and the reasons a `from_str` hands back.

use crate::float::Float;

/// A `from_str`'s `message` for text that is not a number (§14.9).
pub const NOT_A_NUMBER: &str = "not a number";

/// A `from_str`'s `message` for a number outside what its type holds (§14.9).
pub const OUT_OF_RANGE: &str = "out of range";

/// A `from_str`'s `message` for text that is not a bool (§14.9).
pub const NOT_A_BOOL: &str = "not a bool";

/// The words `bool.parse_str` reads as `true`, in lower case (§14.9).
pub const FLAG_TRUE: [&str; 6] = ["true", "t", "yes", "y", "on", "1"];

/// The words `bool.parse_str` reads as `false`, in lower case (§14.9).
pub const FLAG_FALSE: [&str; 6] = ["false", "f", "no", "n", "off", "0"];

/// `int.from_str(s)` (§14.9): `s`, whitespace trimmed, as one decimal int with an
/// optional sign and `_` between digits.
///
/// # Errors
///
/// [`NOT_A_NUMBER`] when it is anything else, and [`OUT_OF_RANGE`] when it is outside the
/// 64-bit range.
pub fn parse_int(text: &str) -> Result<i64, &'static str> {
    let text = text.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || digit_run(digits.as_bytes()) != digits.len() {
        return Err(NOT_A_NUMBER);
    }
    let sign = &text[..text.len() - digits.len()];
    // The grammar holds, so the only refusal left is the range.
    format!("{sign}{}", digits.replace('_', ""))
        .parse()
        .map_err(|_| OUT_OF_RANGE)
}

/// `float.from_str(s)` (§14.9): `s`, whitespace trimmed, as one decimal float with
/// an optional sign, digits on at least one side of an optional `.`, and an optional
/// exponent. One too small to hold is `0.0`. The grammar is checked here, so the std parser,
/// which would also read `inf` and `nan`, only converts.
///
/// # Errors
///
/// [`NOT_A_NUMBER`] when it is anything else, and [`OUT_OF_RANGE`] when it is too large for
/// a double.
pub fn parse_float(text: &str) -> Result<Float, &'static str> {
    let text = text.trim();
    let bytes = text.as_bytes();
    let sign = |at: usize| usize::from(matches!(bytes.get(at), Some(b'+' | b'-')));
    let mut at = sign(0);
    let whole = digit_run(&bytes[at..]);
    at += whole;
    let mut fraction = 0;
    if bytes.get(at) == Some(&b'.') {
        fraction = digit_run(&bytes[at + 1..]);
        at += 1 + fraction;
    }
    if whole + fraction == 0 {
        return Err(NOT_A_NUMBER);
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        at += sign(at);
        let exponent = digit_run(&bytes[at..]);
        if exponent == 0 {
            return Err(NOT_A_NUMBER);
        }
        at += exponent;
    }
    if at != bytes.len() {
        return Err(NOT_A_NUMBER);
    }
    let value = text.replace('_', "").parse().map_err(|_| NOT_A_NUMBER)?;
    // Past the largest double the std parser gives an infinity, which no float holds.
    Float::new(value).ok_or(OUT_OF_RANGE)
}

/// `bool.from_str(s)` (§14.9): `s`, whitespace trimmed, as `true` or `false`, spelled as the
/// literals are.
///
/// # Errors
///
/// [`NOT_A_BOOL`] when it is anything else.
pub fn parse_bool(text: &str) -> Result<bool, &'static str> {
    match text.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(NOT_A_BOOL),
    }
}

/// `bool.parse_str(s)` (§14.9): `s`, whitespace trimmed, as one of the [`FLAG_TRUE`] or
/// [`FLAG_FALSE`] words in any ASCII case; `None` when it is none of them.
#[must_use]
pub fn parse_flag(text: &str) -> Option<bool> {
    let text = text.trim();
    let is = |words: [&str; 6]| words.iter().any(|w| w.eq_ignore_ascii_case(text));
    if is(FLAG_TRUE) {
        Some(true)
    } else if is(FLAG_FALSE) {
        Some(false)
    } else {
        None
    }
}

/// The length of the longest start of `bytes` that is ASCII digits with single `_`s
/// between them, as a number literal's are; `0` when it starts with no digit. A `_` not
/// followed by a digit is left unread.
fn digit_run(bytes: &[u8]) -> usize {
    let mut len = 0;
    while let Some(&byte) = bytes.get(len) {
        if byte.is_ascii_digit() {
            len += 1;
        } else if byte == b'_' && len > 0 && bytes.get(len + 1).is_some_and(u8::is_ascii_digit) {
            len += 2;
        } else {
            break;
        }
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `int.from_str`: a trimmed whole number in range reads; anything but one
    /// number is not a number, and a number past `i64` is out of range.
    #[test]
    fn parse_int_reads_one_trimmed_whole_number() {
        let mut rows: Vec<(&str, Result<i64, &str>)> = vec![
            (" 42\n", Ok(42)),
            ("\t-7\r\n", Ok(-7)),
            ("\u{a0}5\u{3000}", Ok(5)),
            ("+5", Ok(5)),
            ("-0", Ok(0)),
            ("007", Ok(7)),
            ("1_000_000", Ok(1_000_000)),
            ("9223372036854775807", Ok(i64::MAX)),
            ("-9223372036854775808", Ok(i64::MIN)),
        ];
        for text in [
            "",
            "   \n",
            "42abc",
            "abc",
            "4 2",
            "- 1",
            "+",
            "-",
            "+-1",
            "--1",
            "_1",
            "1_",
            "1__0",
            "1.5",
            "1e3",
            "0x10",
            "４２",
            "٤٢",
            "42\0",
            "日本 42",
            "42\n43",
        ] {
            rows.push((text, Err(NOT_A_NUMBER)));
        }
        for text in [
            "9223372036854775808",
            "-9223372036854775809",
            "99999999999999999999",
            " 99_999_999_999_999_999_999\n",
        ] {
            rows.push((text, Err(OUT_OF_RANGE)));
        }
        for (text, expected) in rows {
            assert_eq!(parse_int(text), expected, "{text:?}");
        }
    }

    /// `float.from_str`: a trimmed finite number reads (`-0.0` keeps its sign); a
    /// non-finite spelling or a non-number is not a number, and one past `f64` is out of
    /// range.
    #[test]
    fn parse_float_reads_one_trimmed_finite_number() {
        let mut rows: Vec<(&str, Result<f64, &str>)> = vec![
            ("1.5", Ok(1.5)),
            (".5", Ok(0.5)),
            ("1e3", Ok(1000.0)),
            ("1E3", Ok(1000.0)),
            ("-2.5e-3", Ok(-0.0025)),
            ("+0.25", Ok(0.25)),
            ("42", Ok(42.0)),
            ("1.", Ok(1.0)),
            (" 0.75\n", Ok(0.75)),
            ("\u{a0}3.25\r\n", Ok(3.25)),
            ("1_000.5", Ok(1000.5)),
            ("1e1_0", Ok(1e10)),
            ("1e-400", Ok(0.0)),
        ];
        for text in [
            "",
            " \t ",
            "nan",
            "NaN",
            "inf",
            "-inf",
            "infinity",
            "Infinity",
            ".",
            "-.",
            "e3",
            "1e",
            "1e+",
            "1.5.2",
            "1,5",
            "0x1p3",
            "0x10",
            "1.5abc",
            "1 .5",
            "_1.5",
            "1_.5",
            "1._5",
            "1.5_",
            "1e_3",
            "1e3_",
            "1.5e3.5",
            "１.５",
            "日本 4.2",
        ] {
            rows.push((text, Err(NOT_A_NUMBER)));
        }
        for text in ["1e309", "-1e309", " 1_0e308\n"] {
            rows.push((text, Err(OUT_OF_RANGE)));
        }
        for (text, expected) in rows {
            assert_eq!(parse_float(text).map(Float::get), expected, "{text:?}");
        }
        let negative_zero = parse_float("-0.0").unwrap();
        assert!(negative_zero.get().is_sign_negative());
        assert_eq!(negative_zero.to_string(), "-0.0");
    }

    #[test]
    fn parse_int_and_parse_float_agree_with_the_literal_lexer() {
        // One datum, two parsers: every unsigned spelling a literal can take reads the
        // same through `from_str` as through the lexer, and one the lexer refuses is an error.
        use crate::{lex, TokenKind};
        let largest = format!("{}.0", f64::MAX);
        let too_large = format!("1{}.0", "0".repeat(309));
        let spellings = [
            "0",
            "007",
            "1_000",
            "1__0",
            "_1",
            "1_",
            "9223372036854775807",
            "9223372036854775808",
            "0.5",
            "1_250.50",
            "1_.0",
            "1._5",
            "1.0_",
            "3.0",
            &largest,
            &too_large,
        ];
        for text in spellings {
            let lexed = lex(text);
            let token = match (lexed.tokens.as_slice(), lexed.diagnostics.is_empty()) {
                ([token, eof], true) if eof.kind == TokenKind::Eof => Some(&token.kind),
                _ => None,
            };
            let (int, float) = match token {
                Some(TokenKind::Int(n)) => (Some(*n), Some(Float::from_int(*n))),
                Some(TokenKind::Float(f)) => (None, Some(*f)),
                // An int past the 64-bit range is still a float's spelling: 2^63, the
                // double `i64::MAX` rounds to.
                _ if text == "9223372036854775808" => (None, Some(Float::from_int(i64::MAX))),
                _ => (None, None),
            };
            assert_eq!(parse_int(text).ok(), int, "{text:?}");
            assert_eq!(parse_float(text).ok(), float, "{text:?}");
        }
    }

    /// `bool.from_str`: only `true` and `false`, trimmed, read; any other text, a
    /// capitalised literal or a flag word among them, is not a bool.
    #[test]
    fn parse_bool_reads_only_the_literals_trimmed() {
        let rows: [(&str, Result<bool, &str>); 14] = [
            ("true", Ok(true)),
            ("false", Ok(false)),
            (" false\n", Ok(false)),
            ("\ttrue\r\n", Ok(true)),
            ("True", Err(NOT_A_BOOL)),
            ("TRUE", Err(NOT_A_BOOL)),
            ("1", Err(NOT_A_BOOL)),
            ("0", Err(NOT_A_BOOL)),
            ("yes", Err(NOT_A_BOOL)),
            ("", Err(NOT_A_BOOL)),
            (" \n", Err(NOT_A_BOOL)),
            ("true false", Err(NOT_A_BOOL)),
            ("ｔｒｕｅ", Err(NOT_A_BOOL)),
            ("真", Err(NOT_A_BOOL)),
        ];
        for (text, want) in rows {
            assert_eq!(parse_bool(text), want, "{text:?}");
        }
    }

    /// `bool.parse_str`: each flag word reads in lower, upper and mixed case, trimmed; any
    /// other text, a non-ASCII lookalike among them, is `None`.
    #[test]
    fn parse_flag_reads_each_word_in_any_ascii_case() {
        let alternating = |word: &str| -> String {
            word.chars()
                .enumerate()
                .map(|(i, c)| {
                    if i % 2 == 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect()
        };
        for (words, want) in [(FLAG_TRUE, true), (FLAG_FALSE, false)] {
            for word in words {
                for text in [
                    word.to_owned(),
                    word.to_ascii_uppercase(),
                    alternating(word),
                    format!(" {} \n", alternating(word)),
                ] {
                    assert_eq!(parse_flag(&text), Some(want), "{text:?}");
                }
            }
        }
        for text in [
            "",
            " \n",
            "2",
            "01",
            "enabled",
            "yes please",
            "ｙｅｓ",
            "of",
            "onn",
            "1.0",
            "日本",
        ] {
            assert_eq!(parse_flag(text), None, "{text:?}");
        }
    }

    #[test]
    fn parse_bool_agrees_with_the_literal_lexer() {
        // One datum, two readers: a word reads through `bool.from_str` exactly when the lexer
        // takes it as one `true` or `false` literal, and to the same value.
        use crate::{lex, Keyword, TokenKind};
        for text in [
            "true", "false", "True", "FALSE", "tru", "truex", "yes", "1", "nil",
        ] {
            let lexed = lex(text);
            let literal = match (lexed.tokens.as_slice(), lexed.diagnostics.is_empty()) {
                ([token, eof], true) if eof.kind == TokenKind::Eof => match token.kind {
                    TokenKind::Kw(Keyword::True) => Some(true),
                    TokenKind::Kw(Keyword::False) => Some(false),
                    _ => None,
                },
                _ => None,
            };
            assert_eq!(parse_bool(text).ok(), literal, "{text:?}");
        }
    }
}
