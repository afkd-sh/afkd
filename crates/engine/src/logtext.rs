//! Log-text hygiene: the one transform every surface that renders a captured log line
//! runs over it. A line may carry attacker-influenced text, a tracker title or a child's
//! output, and rendered verbatim it would hand the producer the reader's terminal:
//! escapes repaint the screen, `OSC 52` writes the clipboard, a bidi override makes a
//! title read as something it is not. It lives here so both ends of the
//! [`LogSink`](crate::log::LogSink) seam share it and cannot drift.

/// Turns one trailing-trimmed logical line into printable single-line text. Total and
/// infallible:
///
/// - an `ESC [` CSI is dropped up to its final byte in `@`..=`~`, or to end of line;
/// - any other `ESC` drops just itself, leaving an inert printable residue such as
///   `]0;t`;
/// - a tab becomes a space;
/// - every other C0 control and DEL is dropped, which neutralizes an embedded `\r`;
/// - Unicode format characters ([`is_format_char`]) are dropped, the invisible ones that
///   make a title display as text that reads differently from what it is;
/// - everything else passes unchanged.
///
/// Public because the on-attach backfill reads raw `run.log` bytes and must produce the
/// same text the live capture would, which lets the ring key its overlap on content.
#[must_use]
pub fn sanitize_log_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // Any escape other than a CSI drops just the `ESC`.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for p in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&p) {
                            break;
                        }
                    }
                }
            }
            '\t' => out.push(' '),
            c if (c as u32) < 0x20 || c == '\x7f' || is_format_char(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Whether `c` is a Unicode format character (`General_Category=Cf`, UCD 16.0). A range
/// table rather than a dependency: `char::is_control` covers only `Cc`, and
/// `unicode-width` cannot tell `Cf`, which must go, from `Mn`, which must stay. Unassigned
/// codepoints inside a range match too, so a later assignment lands already covered.
pub(crate) fn is_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD                  // SOFT HYPHEN
        | 0x0600..=0x0605       // Arabic subtending marks
        | 0x061C                // ARABIC LETTER MARK
        | 0x06DD                // ARABIC END OF AYAH
        | 0x070F                // SYRIAC ABBREVIATION MARK
        | 0x0890..=0x0891       // Arabic pound/piastre marks
        | 0x08E2                // ARABIC DISPUTED END OF AYAH
        | 0x180E                // MONGOLIAN VOWEL SEPARATOR
        | 0x200B..=0x200F       // zero-width space/joiners, LRM, RLM
        | 0x202A..=0x202E       // bidi embeddings and overrides (RLO is 202E)
        | 0x2060..=0x2064       // word joiner, invisible operators
        | 0x2066..=0x206F       // bidi isolates, deprecated formatting
        | 0xFEFF                // ZERO WIDTH NO-BREAK SPACE (BOM)
        | 0xFFF9..=0xFFFB       // interlinear annotation
        | 0x110BD | 0x110CD     // KAITHI NUMBER SIGN (above)
        | 0x13430..=0x1343F     // Egyptian hieroglyph format controls
        | 0x1BCA0..=0x1BCA3     // shorthand format controls
        | 0x1D173..=0x1D17A     // musical notation beam/slur/phrase controls
        | 0xE0001               // LANGUAGE TAG
        | 0xE0020..=0xE007F // the tag block
    )
}

/// The byte-level console adapter over [`sanitize_log_line`]: each physical line decoded
/// lossily and sanitized, its terminator kept, so the framing is unchanged. One buffer, so
/// [`StdioSink`](crate::log::StdioSink) still issues one `write_all` per line. It yields
/// exactly the text the tui's capture sink produces for the same line.
#[must_use]
pub fn sanitize_console_bytes(line: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    for chunk in line.split_inclusive(|&b| b == b'\n') {
        let (body, terminated) = match chunk.strip_suffix(b"\n") {
            Some(body) => (body, true),
            None => (chunk, false),
        };
        let text = String::from_utf8_lossy(body);
        out.extend_from_slice(sanitize_log_line(&text).as_bytes());
        if terminated {
            out.push(b'\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row per input shape. Nothing that can move a cursor or repaint a cell
    /// survives, the framing is kept exactly (a `\r\n` loses only the `\r`, a C0; an
    /// unterminated tail stays unterminated), non-UTF-8 decodes lossily, and printable text
    /// (RTL script, combining marks, VS16, emoji, a long line) passes through unchanged.
    #[test]
    fn console_bytes_drop_escapes_and_controls_and_keep_the_rest() {
        let long = "x".repeat(4096);
        let hostile: &[u8] = b"[kanban] claimed card \"\x1b[31mRED\x1b[0m \x1b]0;pwned\x07 a\rb \x7f x\ty\x1b[38;2;1;2;3\"\n";
        let rows: Vec<(&str, &[u8], Vec<u8>)> = vec![
            // The CSI parameters go wholesale, the OSC payload is left as inert text, the
            // embedded `\r` collapses, the tab is one space, and the unterminated CSI takes
            // the rest of the line.
            (
                "hostile title",
                hostile,
                b"[kanban] claimed card \"RED ]0;pwned ab  x y\n".to_vec(),
            ),
            (
                "multi-line",
                b"[web] a\n\x1b[32mb\x1b[0m\nc",
                b"[web] a\nb\nc".to_vec(),
            ),
            ("crlf", b"crlf\r\n", b"crlf\n".to_vec()),
            ("empty", b"", Vec::new()),
            ("blank lines", b"\n\n", b"\n\n".to_vec()),
            (
                "non-utf-8",
                &[b'a', 0xFF, b'b', b'\n'],
                "a\u{fffd}b\n".into(),
            ),
            ("cjk", "日本語テキスト".as_bytes(), "日本語テキスト".into()),
            (
                "rtl script",
                "مرحبا بالعالم".as_bytes(),
                "مرحبا بالعالم".into(),
            ),
            (
                "combining acute",
                "e\u{0301}clair".as_bytes(),
                "e\u{0301}clair".into(),
            ),
            (
                "vs16 (Mn, kept)",
                "warning \u{26A0}\u{FE0F} disk".as_bytes(),
                "warning \u{26A0}\u{FE0F} disk".into(),
            ),
            ("emoji", "shipped 🚀 ok".as_bytes(), "shipped 🚀 ok".into()),
            ("long", long.as_bytes(), long.clone().into()),
        ];
        for (label, input, expected) in rows {
            assert_eq!(
                String::from_utf8_lossy(&sanitize_console_bytes(input)),
                String::from_utf8_lossy(&expected),
                "{label}"
            );
        }
    }

    #[test]
    fn format_chars_are_dropped_across_every_cf_range() {
        // One codepoint per `Cf` range in the table, so a range dropped from
        // `is_format_char` is visible here rather than silently reopening the bidi hole.
        // Written as `\u{…}` escapes so this repo's sources stay free of literal `Cf`
        // characters.
        let per_range = [
            '\u{00AD}',
            '\u{0600}',
            '\u{061C}',
            '\u{06DD}',
            '\u{070F}',
            '\u{0890}',
            '\u{08E2}',
            '\u{180E}',
            '\u{200B}',
            '\u{200D}',
            '\u{202E}',
            '\u{2060}',
            '\u{2066}',
            '\u{FEFF}',
            '\u{FFF9}',
            '\u{110BD}',
            '\u{110CD}',
            '\u{13430}',
            '\u{1BCA0}',
            '\u{1D173}',
            '\u{E0001}',
            '\u{E0041}',
        ];
        for c in per_range {
            assert!(
                is_format_char(c),
                "U+{:04X} is General_Category=Cf",
                c as u32,
            );
            let line = format!("a{c}b");
            assert_eq!(
                sanitize_log_line(&line),
                "ab",
                "U+{:04X} must not reach a rendered cell",
                c as u32,
            );
        }
    }
}
