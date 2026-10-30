//! Diagnostics: the lang-v2 §18.1 error shape, as text and as JSON.
//!
//! A [`Diagnostic`] names a byte [`Span`] of one file and carries its message and any
//! `hint:`/`note:` [`Label`]s. It holds no path or line numbers of its own: those come
//! from the [`SourceFile`] it is rendered against, so the lexer (and later the parser
//! and checker) can raise diagnostics from nothing but offsets.
//!
//! The text form is the spec's, line for line:
//!
//! ```text
//! afkd/selfdev.afkd:112:5: error: unknown name "buidler"
//!     buidler <- prompt(build)
//!     ^^^^^^^
//!   hint: did you mean "builder" (afkd/selfdev.afkd:41)?
//! ```
//!
//! The JSON form (`--log-format json`) is one object per diagnostic with the same
//! fields, read off the same [`Position`]s, so the two cannot disagree.

use unicode_width::UnicodeWidthChar;

/// A half-open byte range `start..end` into one file's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    /// Offset of the first byte.
    pub start: usize,
    /// Offset one past the last byte.
    pub end: usize,
}

impl Span {
    /// The span `start..end`.
    #[must_use]
    pub fn new(start: usize, end: usize) -> Self {
        debug_assert!(start <= end, "span {start}..{end} runs backwards");
        Self { start, end }
    }
}

/// How bad a diagnostic is. Warnings never change `validate`'s exit code (§18.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The file does not load.
    Error,
    /// The file loads; something in it is probably a mistake.
    Warning,
}

impl Severity {
    /// The word the text and JSON forms print.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Which of the two trailing line kinds a [`Label`] renders as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKind {
    /// `hint:` — what to write instead.
    Hint,
    /// `note:` — context, such as where a related definition lives.
    Note,
}

/// A `hint:` or `note:` line under a diagnostic, optionally pointing at a related
/// location in the same file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// `hint` or `note`.
    pub kind: LabelKind,
    /// The line's text, without the location.
    pub message: String,
    /// A related location, rendered as `(path:line)`.
    pub at: Option<Span>,
}

/// One error or warning about a span of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// The headline, lower-case and without a trailing period.
    pub message: String,
    /// What the caret line underlines.
    pub span: Span,
    /// The `hint:`/`note:` lines, in the order they render.
    pub labels: Vec<Label>,
}

impl Diagnostic {
    /// An error about `span`.
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, span, message)
    }

    /// A warning about `span`.
    pub fn warning(span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, span, message)
    }

    fn new(severity: Severity, span: Span, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            span,
            labels: Vec::new(),
        }
    }

    /// Adds a `hint:` line.
    #[must_use]
    pub fn hint(self, message: impl Into<String>) -> Self {
        self.label(LabelKind::Hint, message, None)
    }

    /// Adds a `hint:` line pointing at `at`.
    #[must_use]
    pub fn hint_at(self, message: impl Into<String>, at: Span) -> Self {
        self.label(LabelKind::Hint, message, Some(at))
    }

    /// Adds a `note:` line.
    #[must_use]
    pub fn note(self, message: impl Into<String>) -> Self {
        self.label(LabelKind::Note, message, None)
    }

    /// Adds a `note:` line pointing at `at`.
    #[must_use]
    pub fn note_at(self, message: impl Into<String>, at: Span) -> Self {
        self.label(LabelKind::Note, message, Some(at))
    }

    fn label(mut self, kind: LabelKind, message: impl Into<String>, at: Option<Span>) -> Self {
        self.labels.push(Label {
            kind,
            message: message.into(),
            at,
        });
        self
    }

    /// The §18.1 text form: the `file:line:col: severity: message` headline, the source
    /// line, a caret line under the span, then one line per label. Ends in a newline.
    ///
    /// The carets sit under the span as a terminal shows it: a tab before the span is
    /// reproduced as a tab and every other character is padded by its display width, so
    /// a CJK glyph or an emoji ahead of the span does not shift them. A span that runs
    /// past its first line is underlined to the end of that line; an empty span (a
    /// point, such as end of file) still gets one caret.
    #[must_use]
    pub fn render(&self, file: &SourceFile) -> String {
        let start = file.position(self.span.start);
        let source = file.line_text(start.line);
        // A span that starts on a stripped `\r` points just past the shown line.
        let col_byte = (start.byte - file.line_start(start.line)).min(source.len());
        let under_start = file.line_start(start.line) + col_byte;
        let under_end = self
            .span
            .end
            .clamp(under_start, file.line_start(start.line) + source.len());
        let (before, under) = (&source[..col_byte], &file.text[under_start..under_end]);

        let mut out = format!(
            "{}:{}:{}: {}: {}\n{source}\n",
            file.path,
            start.line,
            start.col,
            self.severity.as_str(),
            self.message
        );
        for c in before.chars() {
            match c {
                '\t' => out.push('\t'),
                c => out.extend(std::iter::repeat_n(' ', display_width(c))),
            }
        }
        let carets: usize = under
            .chars()
            .map(|c| if c == '\t' { 1 } else { display_width(c) })
            .sum();
        out.extend(std::iter::repeat_n('^', carets.max(1)));
        out.push('\n');
        for label in &self.labels {
            out.push_str("  ");
            out.push_str(label.kind_str());
            out.push_str(": ");
            out.push_str(&label.text(file));
            out.push('\n');
        }
        out
    }

    /// The JSON form: one compact object with the text form's fields — `file`, the
    /// span's `line`/`col` and `end_line`/`end_col`, `severity`, `message`, the `source`
    /// line, and the rendered `hints` and `notes` (locations included).
    ///
    /// Written by hand, keys sorted and strings escaped as `serde_json` writes them: a
    /// file of a hundred thousand errors prints a hundred thousand of these, and building
    /// a `serde_json::Value` for each cost five times this in a debug build.
    #[must_use]
    pub fn to_json(&self, file: &SourceFile) -> String {
        use std::fmt::Write as _;

        let start = file.position(self.span.start);
        let end = file.position(self.span.end);
        let mut out = String::with_capacity(256);
        let labels = |out: &mut String, kind: LabelKind| {
            out.push('[');
            let texts = self.labels.iter().filter(|label| label.kind == kind);
            for (i, label) in texts.enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_str(out, &label.text(file));
            }
            out.push(']');
        };
        let _ = write!(
            out,
            "{{\"col\":{},\"end_col\":{},\"end_line\":{},\"file\":",
            start.col, end.col, end.line
        );
        push_json_str(&mut out, &file.path);
        out.push_str(",\"hints\":");
        labels(&mut out, LabelKind::Hint);
        let _ = write!(out, ",\"line\":{},\"message\":", start.line);
        push_json_str(&mut out, &self.message);
        out.push_str(",\"notes\":");
        labels(&mut out, LabelKind::Note);
        out.push_str(",\"severity\":");
        push_json_str(&mut out, self.severity.as_str());
        out.push_str(",\"source\":");
        push_json_str(&mut out, file.line_text(start.line));
        out.push('}');
        out
    }
}

/// Appends `text` to `out` as a JSON string, escaped as `serde_json` escapes it: the
/// short escapes where JSON has one, `\u00xx` for any other control character, and
/// everything else as it is.
fn push_json_str(out: &mut String, text: &str) {
    use std::fmt::Write as _;

    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl Label {
    fn kind_str(&self) -> &'static str {
        match self.kind {
            LabelKind::Hint => "hint",
            LabelKind::Note => "note",
        }
    }

    /// The message with its location, if any, as `(path:line)`. The location goes
    /// before closing sentence punctuation, so a question reads
    /// `did you mean "builder" (afkd/selfdev.afkd:41)?` as §18.1 shows.
    fn text(&self, file: &SourceFile) -> String {
        let Some(at) = self.at else {
            return self.message.clone();
        };
        let location = format!("({}:{})", file.path, file.position(at.start).line);
        let body = self.message.trim_end_matches(['?', '.', '!']);
        let tail = &self.message[body.len()..];
        format!("{body} {location}{tail}")
    }
}

/// A resolved offset: its 1-based line and column (in characters) and the byte offset
/// itself, clamped into the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// 1-based line.
    pub line: usize,
    /// 1-based column, counted in characters.
    pub col: usize,
    /// The byte offset, clamped to the text and to a character boundary.
    pub byte: usize,
}

/// One file's path and text, with the line index diagnostics are rendered against.
#[derive(Debug, Clone)]
pub struct SourceFile {
    path: String,
    text: String,
    /// Byte offset of the start of each line; `line_starts[0]` is 0.
    line_starts: Vec<usize>,
}

impl SourceFile {
    /// Indexes `text`, read from `path`. Only `\n` ends a line.
    pub fn new(path: impl Into<String>, text: impl Into<String>) -> Self {
        let text = text.into();
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            path: path.into(),
            text,
            line_starts,
        }
    }

    /// The path diagnostics print.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The file's text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where byte `offset` sits. An offset past the end resolves to the end; one inside
    /// a multi-byte character resolves to that character.
    #[must_use]
    pub fn position(&self, offset: usize) -> Position {
        let mut byte = offset.min(self.text.len());
        while !self.text.is_char_boundary(byte) {
            byte -= 1;
        }
        let line = self.line_starts.partition_point(|&start| start <= byte);
        let col = self.text[self.line_starts[line - 1]..byte].chars().count() + 1;
        Position { line, col, byte }
    }

    fn line_start(&self, line: usize) -> usize {
        self.line_starts[line - 1]
    }

    /// Line `line` (1-based) without its `\n`, or a `\r` before it.
    fn line_text(&self, line: usize) -> &str {
        let start = self.line_start(line);
        let end = self
            .line_starts
            .get(line)
            .map_or(self.text.len(), |next| next - 1);
        let text = &self.text[start..end];
        text.strip_suffix('\r').unwrap_or(text)
    }
}

/// Columns `c` takes in a terminal. A control character other than tab (handled by the
/// caller) takes none.
fn display_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The JSON form as `serde_json` builds it, the writer's oracle.
    fn by_serde(diagnostic: &Diagnostic, file: &SourceFile) -> String {
        let start = file.position(diagnostic.span.start);
        let end = file.position(diagnostic.span.end);
        let of_kind = |kind: LabelKind| -> Vec<String> {
            diagnostic
                .labels
                .iter()
                .filter(|label| label.kind == kind)
                .map(|label| label.text(file))
                .collect()
        };
        serde_json::json!({
            "file": file.path,
            "line": start.line,
            "col": start.col,
            "end_line": end.line,
            "end_col": end.col,
            "severity": diagnostic.severity.as_str(),
            "message": diagnostic.message,
            "source": file.line_text(start.line),
            "hints": of_kind(LabelKind::Hint),
            "notes": of_kind(LabelKind::Note),
        })
        .to_string()
    }

    #[test]
    fn the_json_form_is_what_serde_json_writes() {
        // Every control character, the two JSON escapes, DEL, a bidi override, a
        // zero-width space, CJK and an emoji, in every string the object holds.
        let hostile: String = (0u8..0x20)
            .map(char::from)
            .chain([
                '"', '\\', '\u{7f}', '\u{202e}', '\u{200b}', '日', '本', '🦀',
            ])
            .collect();
        let line = hostile.replace('\n', " ");
        let text = format!("X :: \"{line}\"\r\n{line}\nY :: 1");
        let file = SourceFile::new(format!("app/{hostile}.afkd"), text.as_str());
        let tail = text.len() - 1;
        let diagnostics = [
            Diagnostic::error(Span::new(5, tail), format!("bad {hostile}"))
                .hint(hostile.clone())
                .hint_at(
                    format!("did you mean {hostile}?"),
                    Span::new(tail, tail + 1),
                )
                .note(hostile.clone())
                .note_at("declared here", Span::new(0, 1)),
            Diagnostic::warning(Span::new(text.len(), text.len()), "at the end"),
            Diagnostic::error(Span::new(1, 1), "no labels"),
        ];
        for diagnostic in &diagnostics {
            assert_eq!(diagnostic.to_json(&file), by_serde(diagnostic, &file));
        }
    }
}
