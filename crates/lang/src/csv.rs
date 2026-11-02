//! `core:csv`'s separators (lang-v2 §14.16): the one place a separator is judged and its fault
//! worded, so a literal the checker refuses at load reads the same message a computed separator
//! fails the run with when the call runs.

/// The separator `sep` names: its one character.
///
/// # Errors
///
/// `invalid separator "<sep>": …` when `sep` is not one character, or is a `"`, a `\r` or a
/// `\n`, which a field's quoting and a row's end take.
pub fn separator(sep: &str) -> Result<char, String> {
    let mut chars = sep.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !matches!(c, '"' | '\r' | '\n') => Ok(c),
        _ => Err(format!(
            "invalid separator {}: the separator is one character other than a quote or a \
             line break",
            quoted(sep)
        )),
    }
}

/// `text` as a `"…"` string writes it, so a message quoting a separator or a header name stays
/// on one line.
#[must_use]
pub fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_separator_is_one_character_but_a_quote_or_a_line_break() {
        for (sep, c) in [
            (",", ','),
            (";", ';'),
            ("\t", '\t'),
            ("日", '日'),
            ("\\", '\\'),
        ] {
            assert_eq!(separator(sep), Ok(c), "{sep:?}");
        }
        let refused = |shown: &str| {
            format!(
                "invalid separator {shown}: the separator is one character other than a quote \
                 or a line break"
            )
        };
        for (sep, shown) in [
            ("", r#""""#),
            (";;", r#"";;""#),
            ("\"", r#""\"""#),
            ("\n", r#""\n""#),
            ("\r", r#""\r""#),
            ("\r\n", r#""\r\n""#),
            ("日本", r#""日本""#),
            ("\t\\", r#""\t\\""#),
        ] {
            assert_eq!(separator(sep), Err(refused(shown)), "{sep:?}");
        }
    }
}
