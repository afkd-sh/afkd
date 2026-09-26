//! Log-text hygiene: the **one** transform every surface that renders a captured log
//! line runs over it, so a line's bytes can never be a write primitive on the reader's
//! terminal.
//!
//! A log line is not always afkd's own text. A forge trigger narrates a work item's
//! title (`[kanban] claimed card "<title>"`), a service's child streams whatever it
//! prints, and both are attacker-influenced input on a public board or in a dependency's
//! output. Rendering that verbatim hands the producer the terminal: ANSI escapes repaint
//! the screen, `OSC` sets the window title (and, on terminals honouring `OSC 52`, the
//! system clipboard), and a Unicode bidi override makes a title read as text it is not.
//!
//! This module lives in `engine` — below every consumer — because the transform has to be
//! reachable from **both** ends of the [`LogSink`](crate::log::LogSink) seam: the default
//! [`StdioSink`](crate::log::StdioSink) applies it on its way to the real console, and the
//! front-end's capturing sinks (the tui crate's `ChannelLogSink`, the app crate's on-attach
//! backfill and its served-backfill reader) apply it on their way to a ring. One function,
//! so the console and the TUI cannot drift — asserted in `app::parity`.

/// Turn one already-trailing-trimmed logical line into printable, single-logical-line
/// text so every surviving char is a renderable cell. A pure `&str → String` transform
/// (one allocation), total over its input, so it preserves ADR-0027's best-effort,
/// no-panic semantics:
///
/// - **ANSI CSI/SGR**: an `ESC` (`\x1b`) followed by `[` opens a CSI; the whole sequence
///   is dropped up to and including its final byte in `@`..=`~` (0x40–0x7E), covering SGR
///   `…m` and every other CSI form. An unterminated CSI is dropped to end of line.
/// - **Other escapes / lone `ESC`**: any other `\x1b` drops just the `ESC` byte (no
///   OSC/DCS state machine); its payload, if any, is then handled per-char below. So
///   `ESC ] 0 ; t BEL` leaves the inert printable residue `]0;t` — no escape reaches the
///   terminal, which is the property that matters.
/// - **Tab** (`\t`) becomes a single space.
/// - **All other C0 controls** (0x00–0x1F) **and DEL** (0x7F) are dropped — this is where
///   an *embedded* `\r` is neutralized in place, so `foo\rbar` renders as `foobar`.
/// - **Unicode format characters** (`General_Category=Cf`, see [`is_format_char`]) are
///   dropped: bidi overrides/embeddings (`U+202E` and its family), the zero-width
///   characters and joiner, the BOM, and the tag block. These are invisible by
///   construction, so a title carrying them can display as text that reads differently
///   from what it is — the reason an operator cannot trust what a claim narration says.
/// - Every other char — all printable Unicode, including multi-byte — passes unchanged.
///
/// **Public** because the live capture is not the only producer of ring text: the on-attach
/// backfill reads a run's persisted `run.log` — raw child bytes, escapes and all — straight off
/// disk, and must produce the *same* text the capture sink would have produced for the same
/// source line. Sharing this one transform is what makes the paths byte-identical (asserted by
/// the `app::parity` log-text assertions) and is what lets the tui ring's backfill↔live seam key
/// its overlap on content at all.
pub fn sanitize_log_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // A CSI (`ESC [`) runs to its final byte in 0x40–0x7E; consume the
                // whole sequence, including an unterminated one (to end of line). Any
                // other escape drops just the `ESC`, leaving its payload to fall through.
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
            // other C0 controls + DEL + the invisible `Cf` block: drop
            c if (c as u32) < 0x20 || c == '\x7f' || is_format_char(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Whether `c` is a Unicode **format character** (`General_Category=Cf`), per UCD 16.0.
///
/// A range table rather than a dependency: `engine` is the vendor-blind core and carries
/// two dependencies on purpose, `char::is_control` covers `Cc` only, and `unicode-width`
/// cannot separate `Cf` (0-width, must be dropped) from `Mn` (0-width, must be kept — a
/// combining accent and `U+FE0F` VS16 are both `Mn`). ~20 documented ranges is the cheaper
/// trade; the table is pinned by a per-range test.
///
/// Unassigned codepoints *inside* a range are matched too. Deliberate: an unassigned
/// codepoint renders as nothing useful, and the ranges are the blocks Unicode assigns `Cf`
/// from, so a later assignment lands already covered.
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

/// The byte-level console adapter over [`sanitize_log_line`]: render one sink write's
/// bytes as printable cells, keeping the line framing exactly as it arrived.
///
/// Splits on every `\n`, decodes each physical line lossily (non-UTF-8 child bytes become
/// `U+FFFD`), sanitizes the body, and re-pushes the terminator — so a multi-line write
/// stays multi-line, an unterminated tail stays unterminated, and an empty input yields an
/// empty output. It builds **one** buffer, so [`StdioSink`](crate::log::StdioSink) still
/// issues exactly one `write_all` per `write_line` and a line stays atomic against the
/// other service threads sharing the handle.
///
/// This composes to exactly what the tui's `ChannelLogSink` produces for the same source
/// line: that path trims a trailing `\n` then a trailing `\r` before sanitizing, this one
/// strips the `\n` and lets the sanitizer drop the `\r` as a C0. Same input, same text —
/// the byte-identity `app::parity` asserts across the two surfaces.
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

    #[test]
    fn console_bytes_drop_escapes_and_controls_keeping_the_terminator() {
        // The hostile shapes a tracker title can carry, on one line — an SGR pair, an
        // unterminated CSI, an OSC introducer with its BEL, an embedded `\r`, a DEL and a
        // tab. Nothing that can move a cursor or repaint a cell may survive; the readable
        // residue must.
        let input = "[kanban] claimed card \"\x1b[31mRED\x1b[0m \x1b]0;pwned\x07 a\rb \x7f x\ty\x1b[38;2;1;2;3\"\n";
        let out = sanitize_console_bytes(input.as_bytes());
        let text = String::from_utf8(out).expect("sanitized console bytes stay UTF-8");

        assert!(!text.contains('\x1b'), "no ESC survives: {text:?}");
        assert!(
            !text[..text.len() - 1]
                .chars()
                .any(|c| (c as u32) < 0x20 || c == '\x7f'),
            "no C0/DEL survives except the terminator: {text:?}",
        );
        assert!(text.ends_with('\n'), "the terminator is kept: {text:?}");
        // The residue reads: the CSI parameters are gone wholesale, the OSC payload is left
        // as inert printable text, the embedded `\r` collapses, the tab is one space, and
        // the unterminated CSI takes the rest of the line.
        assert_eq!(text, "[kanban] claimed card \"RED ]0;pwned ab  x y\n");
    }

    #[test]
    fn console_bytes_are_one_buffer_with_every_terminator_kept() {
        // Framing is preserved exactly — a multi-line write stays multi-line, a
        // `\r\n` terminator loses only the `\r` (a C0), an unterminated tail stays
        // unterminated, and an empty write stays a zero-byte write.
        assert_eq!(
            sanitize_console_bytes(b"[web] a\n\x1b[32mb\x1b[0m\nc"),
            b"[web] a\nb\nc".to_vec(),
        );
        assert_eq!(sanitize_console_bytes(b"crlf\r\n"), b"crlf\n".to_vec());
        assert_eq!(sanitize_console_bytes(b""), Vec::<u8>::new());
        assert_eq!(sanitize_console_bytes(b"\n\n"), b"\n\n".to_vec());
        // Non-UTF-8 child bytes decode lossily rather than panicking or passing through.
        assert_eq!(
            sanitize_console_bytes(&[b'a', 0xFF, b'b', b'\n']),
            "a\u{fffd}b\n".as_bytes().to_vec(),
        );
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

    #[test]
    fn printable_unicode_survives_sanitizing() {
        // The transform must not become a mojibake generator. RTL
        // *script* is not an RTL *override*, a combining mark and VS16 are `Mn` (not `Cf`),
        // and a long line is passed through whole.
        let long = "x".repeat(4096);
        for s in [
            "日本語テキスト",
            "مرحبا بالعالم",
            "e\u{0301}clair",                // combining acute
            "warning \u{26A0}\u{FE0F} disk", // VS16 (Mn, kept)
            "shipped 🚀 ok",
            &long,
        ] {
            assert_eq!(sanitize_log_line(s), s, "printable text passes unchanged");
        }
    }
}
