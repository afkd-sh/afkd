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
//!     buidler <- fs.read_file("#{PROMPTS}/#{build}")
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
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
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
    pub fn hint(self, message: impl Into<String>) -> Self {
        self.label(LabelKind::Hint, message, None)
    }

    /// Adds a `hint:` line pointing at `at`.
    pub fn hint_at(self, message: impl Into<String>, at: Span) -> Self {
        self.label(LabelKind::Hint, message, Some(at))
    }

    /// Adds a `note:` line.
    pub fn note(self, message: impl Into<String>) -> Self {
        self.label(LabelKind::Note, message, None)
    }

    /// Adds a `note:` line pointing at `at`.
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
    pub fn to_json(&self, file: &SourceFile) -> String {
        let start = file.position(self.span.start);
        let end = file.position(self.span.end);
        let of_kind = |kind: LabelKind| -> Vec<String> {
            self.labels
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
            "severity": self.severity.as_str(),
            "message": self.message,
            "source": file.line_text(start.line),
            "hints": of_kind(LabelKind::Hint),
            "notes": of_kind(LabelKind::Note),
        })
        .to_string()
    }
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
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The file's text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where byte `offset` sits. An offset past the end resolves to the end; one inside
    /// a multi-byte character resolves to that character.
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
