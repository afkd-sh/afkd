//! `std:csv` (reference §14.16): comma-separated values read and written as RFC 4180 has them,
//! shared by a run and a call at load, and the one place a separator is judged and its fault
//! worded, so a literal the checker refuses at load reads the same message a computed separator
//! fails the run with when the call runs.
//!
//! - **Reading.** A field is quoted or not. A quoted one may hold the separator, a line break
//!   and `""` for each `"`, and is kept as written, a `\r\n` in it included. A row ends at
//!   `\n` or `\r\n`, a lone `\r` being data, and a final line break adds no row. A line with
//!   nothing on it is a row of one empty field. A leading byte order mark is dropped, and the
//!   text is refused past [`MAX_TEXT`] bytes before it is read.
//! - **Faults** name where they start: the line, counting a break inside quotes as one, and
//!   the column, in characters from 1. The first fault in the text is the one reported.
//! - **Writing** quotes a field that holds the separator, a `"`, a `\r` or a `\n`, and a first
//!   field that starts with a byte order mark, so the reader gives every row back.

use std::collections::BTreeMap;

use crate::stdcore::MAX_TEXT;

/// The byte order mark a text may start with.
const BOM: char = '\u{feff}';

/// Why a text is not CSV, and where that starts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct DecodeError {
    /// `line <l>, column <c>: <what>`, or the size limit's.
    pub message: String,
    /// The line the fault starts on, from 1.
    pub line: i64,
    /// The character on that line the fault starts at, from 1.
    pub column: i64,
}

impl DecodeError {
    /// The fault `what` at `at`, its message prefixed by where it is.
    fn at(at: Pos, what: &str) -> Self {
        Self {
            message: format!("line {}, column {}: {what}", at.line, at.column),
            line: at.line,
            column: at.column,
        }
    }
}

/// A place in the text: its line and its column, each from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pos {
    line: i64,
    column: i64,
}

/// The text left to read, and where it starts.
struct Cursor<'a> {
    rest: &'a str,
    at: Pos,
}

impl Cursor<'_> {
    /// The next character, unread.
    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    /// Reads the next character on the line.
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.rest = &self.rest[c.len_utf8()..];
        self.at.column += 1;
        Some(c)
    }

    /// Reads a `\n` or `\r\n` and moves to the next line, or gives `None` when the text does
    /// not go on with one.
    fn line_break(&mut self) -> Option<&'static str> {
        let taken = ["\r\n", "\n"]
            .into_iter()
            .find(|brk| self.rest.starts_with(brk))?;
        self.rest = &self.rest[taken.len()..];
        self.at = Pos {
            line: self.at.line + 1,
            column: 1,
        };
        Some(taken)
    }

    /// Whether the field read so far ends here: at the separator, a line break or the end.
    fn at_field_end(&self, sep: char) -> bool {
        self.rest.is_empty()
            || self.rest.starts_with(sep)
            || self.rest.starts_with('\n')
            || self.rest.starts_with("\r\n")
    }
}

/// `text` as rows of fields, the first row included.
///
/// # Errors
///
/// A [`DecodeError`] naming the first fault: a quote left open, a stray `"`, a row whose
/// field count differs from the first row's, or text past [`MAX_TEXT`].
pub fn decode_rows(text: &str, sep: char) -> Result<Vec<Vec<String>>, DecodeError> {
    read(text, sep, |_, _| Ok(()))
}

/// `text` as maps from its first row, the header, to the fields of each row after it.
///
/// # Errors
///
/// [`decode_rows`]'s, and a header name that is empty or that an earlier one has, at the
/// name's first character.
pub fn decode(text: &str, sep: char) -> Result<Vec<BTreeMap<String, String>>, DecodeError> {
    let mut rows = read(text, sep, header).map(Vec::into_iter)?;
    let Some(names) = rows.next() else {
        return Ok(Vec::new());
    };
    Ok(rows
        .map(|row| names.iter().cloned().zip(row).collect())
        .collect())
}

/// Checks a header's names, each at the position its field starts: none is empty, and none
/// repeats an earlier one.
fn header(names: &[String], starts: &[Pos]) -> Result<(), DecodeError> {
    for (i, (name, &start)) in names.iter().zip(starts).enumerate() {
        if name.is_empty() {
            return Err(DecodeError::at(
                start,
                &format!("header field {} is empty", i + 1),
            ));
        }
        if let Some(first) = names[..i].iter().position(|earlier| earlier == name) {
            let Pos { line, column } = starts[first];
            return Err(DecodeError::at(
                start,
                &format!(
                    "header field {} repeats {} from line {line}, column {column}",
                    i + 1,
                    quoted(name)
                ),
            ));
        }
    }
    Ok(())
}

/// `text`'s rows, with `first_row` run over the first row's fields and where each starts
/// before any later row is read, so its fault is reported in the text's order.
fn read(
    text: &str,
    sep: char,
    first_row: impl Fn(&[String], &[Pos]) -> Result<(), DecodeError>,
) -> Result<Vec<Vec<String>>, DecodeError> {
    let start = Pos { line: 1, column: 1 };
    if text.len() > MAX_TEXT {
        return Err(DecodeError {
            message: format!("the text is {} bytes, over the 16 MiB limit", text.len()),
            line: start.line,
            column: start.column,
        });
    }
    let mut cursor = Cursor {
        rest: text.strip_prefix(BOM).unwrap_or(text),
        at: start,
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    while !cursor.rest.is_empty() {
        let row_start = cursor.at;
        let mut row = Vec::new();
        let mut starts = Vec::new();
        loop {
            starts.push(cursor.at);
            row.push(field(&mut cursor, sep)?);
            if cursor.rest.starts_with(sep) {
                cursor.bump();
            } else {
                cursor.line_break();
                break;
            }
        }
        match rows.first() {
            None => first_row(&row, &starts)?,
            Some(first) if first.len() != row.len() => {
                let fields = if row.len() == 1 { "field" } else { "fields" };
                return Err(DecodeError::at(
                    row_start,
                    &format!(
                        "the row has {} {fields}, where the first row has {}",
                        row.len(),
                        first.len()
                    ),
                ));
            }
            Some(_) => {}
        }
        rows.push(row);
    }
    Ok(rows)
}

/// The field at the cursor, read up to the separator, the line break or the end after it.
fn field(cursor: &mut Cursor<'_>, sep: char) -> Result<String, DecodeError> {
    let mut text = String::new();
    if cursor.peek() != Some('"') {
        while !cursor.at_field_end(sep) {
            if cursor.peek() == Some('"') {
                return Err(DecodeError::at(
                    cursor.at,
                    "a stray \" in an unquoted field; quote the whole field and write \"\" for \
                     each \"",
                ));
            }
            text.extend(cursor.bump());
        }
        return Ok(text);
    }
    let open = cursor.at;
    cursor.bump();
    loop {
        if let Some(brk) = cursor.line_break() {
            text.push_str(brk);
            continue;
        }
        let quote = cursor.at;
        match cursor.bump() {
            None => return Err(DecodeError::at(open, "a quoted field is not closed")),
            Some('"') if cursor.peek() == Some('"') => {
                cursor.bump();
                text.push('"');
            }
            Some('"') if cursor.at_field_end(sep) => return Ok(text),
            Some('"') => {
                return Err(DecodeError::at(
                    quote,
                    "a stray \" in a quoted field; write \"\" for a \" inside it",
                ))
            }
            Some(c) => text.push(c),
        }
    }
}

/// `rows` as CSV text, each row ending in `\n`.
#[must_use]
pub fn encode(rows: &[Vec<String>], sep: char) -> String {
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        for (j, field) in row.iter().enumerate() {
            if j > 0 {
                out.push(sep);
            }
            // Quote a first field that starts with a byte order mark, or a reader would drop
            // the mark.
            let leads = i == 0 && j == 0 && field.starts_with(BOM);
            if leads || field.contains([sep, '"', '\r', '\n']) {
                out.push('"');
                out.push_str(&field.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(field);
            }
        }
        out.push('\n');
    }
    out
}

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

    /// `rows` as owned rows.
    fn owned(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(|&field| field.to_owned()).collect())
            .collect()
    }

    /// The error `what` at `line` and `column`.
    fn fault(line: i64, column: i64, what: &str) -> DecodeError {
        DecodeError::at(Pos { line, column }, what)
    }

    #[test]
    fn decode_follows_rfc_4180() {
        for (text, sep, rows) in [
            ("", ',', &[][..]),
            ("\u{feff}", ',', &[]),
            ("a", ',', &[&["a"][..]]),
            ("a\n", ',', &[&["a"]]),
            ("a\r\n", ',', &[&["a"]]),
            ("a\n\n", ',', &[&["a"], &[""]]),
            ("\n", ',', &[&[""]]),
            ("a,b\r\nc,d\r\n", ',', &[&["a", "b"], &["c", "d"]]),
            ("a,b\nc,d", ',', &[&["a", "b"], &["c", "d"]]),
            (",", ',', &[&["", ""]]),
            ("\"\",\"\"", ',', &[&["", ""]]),
            // A quoted field holds the separator, a doubled quote and line breaks as written.
            (
                "\"Åsa, öre\",\"say \"\"hej\"\"\"\n\"two\nlines\",\"crlf\r\nkept\"\n",
                ',',
                &[
                    &["Åsa, öre", "say \"hej\""],
                    &["two\nlines", "crlf\r\nkept"],
                ],
            ),
            // Spaces are data, and a lone `\r` is too.
            (" a , b \n", ',', &[&[" a ", " b "]]),
            ("a\rb,c\n", ',', &[&["a\rb", "c"]]),
            // The mark is dropped at the start only.
            (
                "\u{feff}id;日本\n1;\u{feff}✓\n",
                ';',
                &[&["id", "日本"], &["1", "\u{feff}✓"]],
            ),
            ("a\tb,c\n", '\t', &[&["a", "b,c"]]),
            ("x日y日\"日\"\n", '日', &[&["x", "y", "日"]]),
        ] {
            assert_eq!(decode_rows(text, sep), Ok(owned(rows)), "{text:?}");
        }
    }

    #[test]
    fn decode_maps_each_row_by_the_header() {
        let text = "\u{feff}vara;öre;note\r\nkaffe — 日本;1250;\"a; b\"\r\nte;87;\r\n";
        let maps = decode(text, ';').unwrap();
        let row = |fields: [(&str, &str); 3]| {
            fields
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            maps,
            [
                row([("vara", "kaffe — 日本"), ("öre", "1250"), ("note", "a; b")]),
                row([("vara", "te"), ("öre", "87"), ("note", "")]),
            ]
        );
        assert_eq!(decode("", ','), Ok(Vec::new()));
        assert_eq!(decode("id,name\n", ','), Ok(Vec::new()), "a header alone");
    }

    #[test]
    fn decode_errors_name_where_they_start() {
        // Line 1 holds a quoted break, so line 2 and 3 count it; `日本` is two characters.
        let lead = "\"日本\n✓\",b,c\n";
        let after = |rest: &str| format!("{lead}{rest}");
        for (text, err) in [
            (
                after("x,\"open,y\nz"),
                fault(3, 3, "a quoted field is not closed"),
            ),
            (
                after("日本\"x,b,c\n"),
                fault(
                    3,
                    3,
                    "a stray \" in an unquoted field; quote the whole field and write \"\" for \
                     each \"",
                ),
            ),
            (
                after(" \"x\",b,c\n"),
                fault(
                    3,
                    2,
                    "a stray \" in an unquoted field; quote the whole field and write \"\" for \
                     each \"",
                ),
            ),
            (
                after("ö,\"日本\"x,c\n"),
                fault(
                    3,
                    6,
                    "a stray \" in a quoted field; write \"\" for a \" inside it",
                ),
            ),
            (
                after("1,2,3\n4,5\n"),
                fault(4, 1, "the row has 2 fields, where the first row has 3"),
            ),
            (
                after("1,2,3,4\n"),
                fault(3, 1, "the row has 4 fields, where the first row has 3"),
            ),
            (
                after("1,2,3\n\n"),
                fault(4, 1, "the row has 1 field, where the first row has 3"),
            ),
        ] {
            assert_eq!(decode_rows(&text, ','), Err(err.clone()), "{text:?}");
            assert_eq!(decode(&text, ','), Err(err), "{text:?}");
        }
        let ragged = "a\nb,c\n";
        assert_eq!(
            decode_rows(ragged, ','),
            Err(fault(
                2,
                1,
                "the row has 2 fields, where the first row has 1"
            ))
        );
        // A quote that closes with no break after it at the end of the text is closed.
        assert_eq!(decode_rows("\"a\"", ','), Ok(owned(&[&["a"]])));
        assert_eq!(
            decode_rows("\"a", ','),
            Err(fault(1, 1, "a quoted field is not closed"))
        );
    }

    #[test]
    fn decode_refuses_a_header_with_an_empty_or_repeated_name() {
        assert_eq!(
            decode("\u{feff}id,,öre\n1,2,3\n", ','),
            Err(fault(1, 4, "header field 2 is empty"))
        );
        assert_eq!(
            decode("\"日本\nid\";öre;\"日本\nid\"\n", ';'),
            Err(fault(
                2,
                9,
                "header field 3 repeats \"日本\\nid\" from line 1, column 1"
            ))
        );
        // The header is checked before the rows after it.
        assert_eq!(
            decode("id,id\n1\n", ','),
            Err(fault(
                1,
                4,
                "header field 2 repeats \"id\" from line 1, column 1"
            ))
        );
        // A header field may be empty or repeated when the rows are read as rows.
        assert_eq!(
            decode_rows("id,,id\n", ','),
            Ok(owned(&[&["id", "", "id"]]))
        );
    }

    #[test]
    fn the_size_limit_is_json_s() {
        let over = "a".repeat(MAX_TEXT + 1);
        let refused = DecodeError {
            message: format!("the text is {} bytes, over the 16 MiB limit", MAX_TEXT + 1),
            line: 1,
            column: 1,
        };
        assert_eq!(decode_rows(&over, ','), Err(refused.clone()));
        assert_eq!(decode(&over, ','), Err(refused));
        let full = "a".repeat(MAX_TEXT);
        assert_eq!(decode_rows(&full, ',').map(|rows| rows.len()), Ok(1));
    }

    #[test]
    fn encode_quotes_what_a_reader_would_split() {
        for (rows, sep, text) in [
            (&[][..], ',', ""),
            (&[&["a", "b"][..], &["c", "d"]], ',', "a,b\nc,d\n"),
            (&[&["a,b", "c;d"]], ',', "\"a,b\",c;d\n"),
            (&[&["a,b", "c;d"]], ';', "a,b;\"c;d\"\n"),
            (&[&["say \"hej\""]], ',', "\"say \"\"hej\"\"\"\n"),
            (
                &[&["a\rb", "c\nd", "e\r\nf"]],
                ',',
                "\"a\rb\",\"c\nd\",\"e\r\nf\"\n",
            ),
            (&[&[" Åsa ", "日本 ✓"]], '\t', " Åsa \t日本 ✓\n"),
            (&[&["x日y", "z"]], '日', "\"x日y\"日z\n"),
            (&[&[""]], ',', "\n"),
            (&[&[], &["a"]], ',', "\na\n"),
            (
                &[&["\u{feff}id", "\u{feff}n"], &["\u{feff}1", "2"]],
                ',',
                "\"\u{feff}id\",\u{feff}n\n\u{feff}1,2\n",
            ),
        ] {
            assert_eq!(encode(&owned(rows), sep), text, "{rows:?}");
        }
    }

    #[test]
    fn round_trip_holds_for_every_rectangular_row_set() {
        // Every 1×1, 1×2, 2×1 and 2×2 table over these fields comes back from the reader.
        let alphabet = [
            "",
            "a",
            ",",
            ";",
            "\"",
            "\r",
            "\n",
            "\r\n",
            " x ",
            "日本",
            "\u{feff}a",
            "\t",
        ];
        for sep in [',', ';', '\t', '日'] {
            for (height, width) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
                let cells = height * width;
                let count = alphabet.len().pow(cells as u32);
                for n in 0..count {
                    let mut k = n;
                    let fields: Vec<String> = (0..cells)
                        .map(|_| {
                            let field = alphabet[k % alphabet.len()];
                            k /= alphabet.len();
                            field.to_owned()
                        })
                        .collect();
                    let rows: Vec<Vec<String>> =
                        fields.chunks(width).map(<[String]>::to_vec).collect();
                    let text = encode(&rows, sep);
                    assert_eq!(decode_rows(&text, sep), Ok(rows), "{text:?} over {sep:?}");
                }
            }
        }
        // A row of no fields is an empty line, which reads back as one empty field.
        let text = encode(&[Vec::new()], ',');
        assert_eq!(text, "\n");
        assert_eq!(decode_rows(&text, ','), Ok(owned(&[&[""]])));
    }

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
