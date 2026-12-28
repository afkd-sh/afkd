//! Diagnostics: the reference §16.2 error shape, as text and as JSON.
//!
//! A [`Diagnostic`] names a byte [`Span`] of one file and carries its message and any
//! `hint:`/`note:` [`Label`]s. It holds no path or line numbers of its own: those come
//! from the [`SourceFile`] it is rendered against, so the lexer (and later the parser
//! and checker) can raise diagnostics from nothing but offsets.
//!
//! The text form is the spec's, line for line:
//!
//! ```text
//! afkd/selfdev.afk:112:5: error: unknown name "buidler"
//!     buidler(prompt(build))
//!     ^^^^^^^
//!   hint: did you mean "builder" (afkd/selfdev.afk:41)?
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

/// The `afk lint` rule a warning breaks. Every warning names one, so a warning is a lint
/// finding and no load prints it (§18.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lint {
    /// A line longer than the limit.
    LineLength,
    /// A `// fmt: off` or `// fmt: on` that `afk fmt` reads as a plain comment.
    FmtMarker,
    /// An integer, or a float's whole part, of five or more digits with no `_` in it.
    DigitGrouping,
    /// A top-level constant whose whole value is a struct literal, which a settings body writes.
    StructConstantBody,
    /// A call's value, other than a `result`, that is neither used nor dropped with `_ =`. A
    /// `result` left unread is an error.
    UnusedValue,
    /// A statement after one that ends every path.
    NeverRuns,
    /// A `return` that ends a proc's body, or the branch or arm that ends it, which `afk fmt`
    /// takes out.
    NeedlessReturn,
    /// An `sh` or `exec` command that does what a std call does.
    ShDuplicatesStd,
    /// A `str.split` on the literal line end `"\n"` or `"\r\n"`, which `str.lines` covers.
    SplitDuplicatesLines,
    /// A list built by `list.push` in a `for` where one `list.map` or `list.filter` call gives it.
    PushLoop,
    /// A `match` arm that takes a member apart only to build the same value again, where a last
    /// `<name> => <name>` arm gives it back.
    RebuiltArm,
    /// A `#{…}` in a string an `sh` call runs, which `sh` pastes into the shell line unquoted.
    ShInterpolation,
    /// An `as` that renames an import to the name it binds anyway.
    RedundantAs,
    /// A proc or a proc type that takes more than three positional parameters.
    TooManyPositionals,
    /// A proc or a proc type alias that returns more than two values.
    TooManyReturns,
    /// A proc whose body holds more than 100 lines of code.
    TooManyLines,
    /// A local, a parameter or an arm's binding declared `mut` that nothing changes.
    UnusedMut,
    /// A proc's, a slot's or `main`'s parameter that the body never reads.
    UnusedParameter,
    /// A top-level constant, proc, struct, enum, type alias, jail or queue that nothing else in
    /// the loaded config names.
    UnusedDeclaration,
    /// An import whose binding nothing in its file names.
    UnusedImport,
    /// A `name := proc(…) { … }` that reads nothing of the code around it, which `::` declares
    /// the same.
    ProcReadsNoLocals,
    /// A described proc whose description lacks an item for a parameter or the `Returns`
    /// paragraph for its value, or has them out of order.
    ProcDescription,
    /// A sandbox that lists the run's scratch dir, which every sandbox binds.
    ScratchDirBound,
    /// A sandboxed service's `work_dir` outside every path its sandbox binds.
    WorkDirUnbound,
    /// A queue declared at capacity 0.
    PausedQueue,
    /// An `instances` pool of more than one copy where it cannot grow.
    InstancesPool,
    /// A `monthly` day some months lack.
    MonthlyDay,
    /// A webhook `secret` shorter than the minimum.
    ShortWebhookSecret,
    /// `password nil` on the TCP endpoint.
    PasswordNil,
    /// A skill no installed plugin provides.
    UnknownSkill,
    /// A plugin config file no installed plugin reads.
    UnreadFile,
    /// A service in a file with a `main` proc, which a run by hand skips.
    SkippedService,
    /// A claude agent's `model` the claude worker does not know.
    UnknownModel,
}

impl Lint {
    /// Every rule, in the order `afk lint` prints their findings within a file.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 33] = [
        Self::LineLength,
        Self::FmtMarker,
        Self::DigitGrouping,
        Self::StructConstantBody,
        Self::UnusedValue,
        Self::NeverRuns,
        Self::NeedlessReturn,
        Self::ShDuplicatesStd,
        Self::SplitDuplicatesLines,
        Self::PushLoop,
        Self::RebuiltArm,
        Self::ShInterpolation,
        Self::RedundantAs,
        Self::TooManyPositionals,
        Self::TooManyReturns,
        Self::TooManyLines,
        Self::UnusedMut,
        Self::UnusedParameter,
        Self::UnusedDeclaration,
        Self::UnusedImport,
        Self::ProcReadsNoLocals,
        Self::ProcDescription,
        Self::ScratchDirBound,
        Self::WorkDirUnbound,
        Self::PausedQueue,
        Self::InstancesPool,
        Self::MonthlyDay,
        Self::ShortWebhookSecret,
        Self::PasswordNil,
        Self::UnknownSkill,
        Self::UnreadFile,
        Self::SkippedService,
        Self::UnknownModel,
    ];

    /// The rule's kebab-case name, which leads every finding it makes.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::LineLength => "line-length",
            Self::FmtMarker => "fmt-marker",
            Self::DigitGrouping => "digit-grouping",
            Self::StructConstantBody => "struct-constant-body",
            Self::UnusedValue => "unused-value",
            Self::NeverRuns => "never-runs",
            Self::NeedlessReturn => "needless-return",
            Self::ShDuplicatesStd => "sh-duplicates-std",
            Self::SplitDuplicatesLines => "split-duplicates-lines",
            Self::PushLoop => "push-loop",
            Self::RebuiltArm => "rebuilt-arm",
            Self::ShInterpolation => "sh-interpolation",
            Self::RedundantAs => "redundant-as",
            Self::TooManyPositionals => "too-many-positionals",
            Self::TooManyReturns => "too-many-returns",
            Self::TooManyLines => "too-many-lines",
            Self::UnusedMut => "unused-mut",
            Self::UnusedParameter => "unused-parameter",
            Self::UnusedDeclaration => "unused-declaration",
            Self::UnusedImport => "unused-import",
            Self::ProcReadsNoLocals => "proc-reads-no-locals",
            Self::ProcDescription => "proc-description",
            Self::ScratchDirBound => "scratch-dir-bound",
            Self::WorkDirUnbound => "work-dir-unbound",
            Self::PausedQueue => "paused-queue",
            Self::InstancesPool => "instances-pool",
            Self::MonthlyDay => "monthly-day",
            Self::ShortWebhookSecret => "short-webhook-secret",
            Self::PasswordNil => "password-nil",
            Self::UnknownSkill => "unknown-skill",
            Self::UnreadFile => "unread-file",
            Self::SkippedService => "skipped-service",
            Self::UnknownModel => "unknown-model",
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

impl LabelKind {
    /// The word the text form prints before the colon.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hint => "hint",
            Self::Note => "note",
        }
    }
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
    /// The `afk lint` rule a warning breaks; `None` on an error.
    pub lint: Option<Lint>,
}

impl Diagnostic {
    /// An error about `span`.
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, None, span, message)
    }

    /// A warning about `span`, a finding of the `afk lint` rule `lint`.
    pub fn warning(lint: Lint, span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, Some(lint), span, message)
    }

    fn new(severity: Severity, lint: Option<Lint>, span: Span, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            span,
            labels: Vec::new(),
            lint,
        }
    }

    /// The diagnostic as `afk lint` prints it: its rule's name and `: ` lead the message.
    /// A diagnostic that breaks no rule is returned as it is.
    #[must_use]
    pub fn named(mut self) -> Self {
        if let Some(lint) = self.lint {
            self.message = format!("{}: {}", lint.name(), self.message);
        }
        self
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
            out.push_str(label.kind.as_str());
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
    /// The message with its location, if any, as `(path:line)`. The location goes
    /// before closing sentence punctuation, so a question reads
    /// `did you mean "builder" (afkd/selfdev.afk:41)?` as §18.1 shows.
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

/// What a run of a rendered diagnostic's text is, for a writer that styles each kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The headline's `file:line:col`.
    Location,
    /// The headline's `error:` or `warning:`, colon included.
    Severity(Severity),
    /// The headline's message.
    Message,
    /// The caret run under the span, in its diagnostic's severity.
    Carets(Severity),
    /// A label's `hint:` or `note:`, colon included.
    Label(LabelKind),
    /// Everything else: separators, the source line, indents, label text and newlines.
    Plain,
}

/// One run of a rendered diagnostic's text and its role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part<'a> {
    /// What the run is.
    pub role: Role,
    /// The run itself, a slice of the text it was split from.
    pub text: &'a str,
}

/// Splits one diagnostic's text into runs by [`Role`], for a writer that styles them.
///
/// `text` is a diagnostic as [`Diagnostic::render`] writes it, or its headline alone, with or
/// without the trailing newline. The parts' texts concatenate back to `text` exactly, and no
/// part is empty. A text whose first line is not a §18.1 headline comes back as one
/// [`Role::Plain`] part, so a writer that styles the parts prints any other line unchanged.
#[must_use]
pub fn rendered_parts(text: &str) -> Vec<Part<'_>> {
    let mut runs: Vec<(Role, usize, usize)> = Vec::new();
    let mut push = |role: Role, start: usize, end: usize| {
        if start == end {
            return;
        }
        match runs.last_mut() {
            Some((Role::Plain, _, last_end)) if role == Role::Plain => *last_end = end,
            _ => runs.push((role, start, end)),
        }
    };
    let mut lines = text.split_inclusive('\n');
    let headline = lines.next().unwrap_or_default();
    let line = headline.strip_suffix('\n').unwrap_or(headline);
    let Some((location_end, severity)) = headline_severity(line) else {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![Part {
                role: Role::Plain,
                text,
            }]
        };
    };
    let word_start = location_end + 2;
    let word_end = word_start + severity.as_str().len() + 1;
    push(Role::Location, 0, location_end);
    push(Role::Plain, location_end, word_start);
    push(Role::Severity(severity), word_start, word_end);
    push(Role::Plain, word_end, word_end + 1);
    push(Role::Message, word_end + 1, line.len());
    push(Role::Plain, line.len(), headline.len());

    let mut at = headline.len();
    for (index, line) in lines.enumerate() {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let indent = content.len() - content.trim_start_matches([' ', '\t']).len();
        let carets = &content[indent..];
        let label = [LabelKind::Hint, LabelKind::Note]
            .into_iter()
            .filter(|_| index >= 2)
            .find(|kind| {
                content
                    .strip_prefix("  ")
                    .and_then(|rest| rest.strip_prefix(kind.as_str()))
                    .is_some_and(|rest| rest.starts_with(": "))
            });
        if index == 1 && !carets.is_empty() && carets.bytes().all(|b| b == b'^') {
            push(Role::Plain, at, at + indent);
            push(Role::Carets(severity), at + indent, at + content.len());
            push(Role::Plain, at + content.len(), at + line.len());
        } else if let Some(kind) = label {
            let word_end = at + 2 + kind.as_str().len() + 1;
            push(Role::Plain, at, at + 2);
            push(Role::Label(kind), at + 2, word_end);
            push(Role::Plain, word_end, at + line.len());
        } else {
            push(Role::Plain, at, at + line.len());
        }
        at += line.len();
    }
    runs.into_iter()
        .map(|(role, start, end)| Part {
            role,
            text: &text[start..end],
        })
        .collect()
}

/// Where a §18.1 headline's location ends and which severity follows it: the first
/// `: error: ` or `: warning: ` whose left side is a non-empty path then `:line:col`.
fn headline_severity(line: &str) -> Option<(usize, Severity)> {
    line.match_indices(": ").find_map(|(at, _)| {
        let rest = &line[at + 2..];
        let severity = [Severity::Error, Severity::Warning]
            .into_iter()
            .find(|severity| {
                rest.strip_prefix(severity.as_str())
                    .is_some_and(|rest| rest.starts_with(": "))
            })?;
        let mut fields = line[..at].rsplitn(3, ':');
        let numeric = |field: Option<&str>| {
            field
                .is_some_and(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
        };
        let (col, line_no, path) = (fields.next(), fields.next(), fields.next());
        (numeric(col) && numeric(line_no) && path.is_some_and(|path| !path.is_empty()))
            .then_some((at, severity))
    })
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
        let line = self.line(byte);
        let col = self.text[self.line_start(line)..byte].chars().count() + 1;
        Position { line, col, byte }
    }

    /// The 1-based line byte `offset` sits on. An offset past the end is on the last line.
    #[must_use]
    pub fn line(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|&start| start <= offset)
    }

    /// [`line`](Self::line) of `offset`, found by walking on from `from`, the line of an offset
    /// before it. A walk over offsets in order, as a file's tokens are, costs a step for each
    /// line it passes and not a search of every line for each offset. An offset before the
    /// line `from` starts is searched for as `line` does.
    pub(crate) fn line_from(&self, from: usize, offset: usize) -> usize {
        let mut line = from.clamp(1, self.line_starts.len());
        if self.line_start(line) > offset {
            return self.line(offset);
        }
        while self
            .line_starts
            .get(line)
            .is_some_and(|&next| next <= offset)
        {
            line += 1;
        }
        line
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
        let file = SourceFile::new(format!("app/{hostile}.afk"), text.as_str());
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
            Diagnostic::warning(
                Lint::NeverRuns,
                Span::new(text.len(), text.len()),
                "at the end",
            ),
            Diagnostic::error(Span::new(1, 1), "no labels"),
        ];
        for diagnostic in &diagnostics {
            assert_eq!(diagnostic.to_json(&file), by_serde(diagnostic, &file));
        }
    }

    #[test]
    fn line_from_walks_on_from_a_line_and_agrees_with_line() {
        // Lines start at bytes 0, 2, 5 and 6; the text ends at byte 9.
        let file = SourceFile::new("a.afk", "a\nbb\n\nccc");
        // A walk forward across lines, from the line the offset is on or an earlier one.
        assert_eq!(file.line_from(1, 0), 1);
        assert_eq!(file.line_from(1, 3), 2);
        assert_eq!(file.line_from(2, 5), 3);
        assert_eq!(file.line_from(1, 8), 4);
        assert_eq!(file.line_from(4, 9), 4);
        // An offset before the line `from` starts falls back to `line`.
        assert_eq!(file.line_from(4, 0), 1);
        assert_eq!(file.line_from(3, 3), 2);
        // A `from` past the last line, or before the first, is clamped.
        assert_eq!(file.line_from(99, 8), 4);
        assert_eq!(file.line_from(99, 1), 1);
        assert_eq!(file.line_from(0, 6), 4);
        // Every offset, from every line, is on the line `line` gives.
        for from in 0..=6 {
            for offset in 0..=file.text().len() + 1 {
                assert_eq!(file.line_from(from, offset), file.line(offset));
            }
        }
    }

    /// `parts`' texts joined, which must give back the text they were split from.
    fn joined(parts: &[Part<'_>]) -> String {
        parts.iter().map(|part| part.text).collect()
    }

    fn part(role: Role, text: &str) -> Part<'_> {
        Part { role, text }
    }

    #[test]
    fn rendered_parts_splits_a_diagnostic_by_role() {
        let file = SourceFile::new("app/日本.afk", "x :: 1\n\t名前 := f(1) // ok\n");
        let span_start = file.text().find("f(1)").unwrap();
        let rendered = Diagnostic::error(Span::new(span_start, span_start + 4), "bad call: f")
            .note_at("f is declared here", Span::new(0, 1))
            .hint("write `g(1)`: error: is not a label")
            .render(&file);
        let parts = rendered_parts(&rendered);
        assert_eq!(
            parts,
            [
                part(Role::Location, "app/日本.afk:2:8"),
                part(Role::Plain, ": "),
                part(Role::Severity(Severity::Error), "error:"),
                part(Role::Plain, " "),
                part(Role::Message, "bad call: f"),
                part(Role::Plain, "\n\t名前 := f(1) // ok\n\t        "),
                part(Role::Carets(Severity::Error), "^^^^"),
                part(Role::Plain, "\n  "),
                part(Role::Label(LabelKind::Note), "note:"),
                part(Role::Plain, " f is declared here (app/日本.afk:1)\n  "),
                part(Role::Label(LabelKind::Hint), "hint:"),
                part(Role::Plain, " write `g(1)`: error: is not a label\n"),
            ],
            "{rendered:?}"
        );
        assert_eq!(
            joined(&parts),
            rendered,
            "the parts join back to the render"
        );
    }

    #[test]
    fn rendered_parts_splits_a_warning_and_a_headline_alone() {
        let file = SourceFile::new("x.afk", "stray :: queue { capacity 0 }\n");
        let rendered = Diagnostic::warning(
            Lint::PausedQueue,
            Span::new(0, 5),
            "queue \"stray\" is paused",
        )
        .render(&file);
        let parts = rendered_parts(&rendered);
        assert_eq!(
            parts,
            [
                part(Role::Location, "x.afk:1:1"),
                part(Role::Plain, ": "),
                part(Role::Severity(Severity::Warning), "warning:"),
                part(Role::Plain, " "),
                part(Role::Message, "queue \"stray\" is paused"),
                part(Role::Plain, "\nstray :: queue { capacity 0 }\n"),
                part(Role::Carets(Severity::Warning), "^^^^^"),
                part(Role::Plain, "\n"),
            ],
            "{rendered:?}"
        );
        assert_eq!(
            joined(&parts),
            rendered,
            "the parts join back to the render"
        );

        let headline = "x.afk:7:1: warning: hello is a service and is skipped";
        assert_eq!(
            rendered_parts(headline),
            [
                part(Role::Location, "x.afk:7:1"),
                part(Role::Plain, ": "),
                part(Role::Severity(Severity::Warning), "warning:"),
                part(Role::Plain, " "),
                part(Role::Message, "hello is a service and is skipped"),
            ],
        );
    }

    #[test]
    fn named_leads_a_warnings_message_with_its_rule() {
        let file = SourceFile::new("服务/daemon.afk", "idle :: queue { capacity 0 }\n");
        let span = Span::new(25, 26);
        let warning = Diagnostic::warning(Lint::PausedQueue, span, "queue \"idle\" is paused")
            .note("every run on it waits")
            .hint_at("give it capacity", Span::new(0, 4));
        let named = warning.clone().named();
        assert_eq!(named.message, "paused-queue: queue \"idle\" is paused");
        assert_eq!(
            (named.span, &named.labels, named.lint),
            (span, &warning.labels, Some(Lint::PausedQueue)),
            "only the message changes"
        );
        assert!(
            named
                .render(&file)
                .starts_with("服务/daemon.afk:1:26: warning: paused-queue: queue \"idle\""),
            "{}",
            named.render(&file)
        );

        let error = Diagnostic::error(span, "unknown name \"idel\"");
        assert_eq!(error.lint, None, "an error breaks no rule");
        assert_eq!(error.clone().named(), error, "an error is not renamed");
    }

    #[test]
    fn every_rule_has_its_own_kebab_case_name() {
        let names: Vec<&str> = Lint::ALL.iter().map(|lint| lint.name()).collect();
        for name in &names {
            assert!(
                name.split('-')
                    .all(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase())),
                "{name} is kebab-case"
            );
        }
        let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "names are unique: {names:?}");
    }

    #[test]
    fn rendered_parts_of_any_other_text_is_one_plain_part() {
        for text in [
            "afk fmt: x.afk: permission denied\n",
            "... and 3 more in x.afk",
            "warning: workflow \"w\" is never run",
            "a: error: b.afk: the path holds the word",
            "x.afk:1: error: no column",
            ":1:2: error: no path",
            "x.afk:1:2:error: no space",
            "  ✗ x.afk:3  unknown name  → did you mean y",
        ] {
            assert_eq!(rendered_parts(text), [part(Role::Plain, text)], "{text:?}");
        }
        assert_eq!(rendered_parts(""), [], "an empty text has no parts");
    }

    #[test]
    fn a_headline_location_is_the_first_numeric_one() {
        let headline = "a: error: b.afk:1:2: error: m";
        let parts = rendered_parts(headline);
        assert_eq!(parts[0], part(Role::Location, "a: error: b.afk:1:2"));
        assert_eq!(parts[4], part(Role::Message, "m"));
    }

    #[test]
    fn every_real_diagnostic_splits_back_to_itself() {
        let sources = [
            "x :: 1 +\n",
            "s :: \"unterminated\n",
            "n :: 1__0x\n",
            "main :: proc() {\n\tio.println(\"日本 #{\")\n}\n",
            "w :: workflow {\n  steps [a, b\n",
            "🦀 :: 1\n",
        ];
        let mut seen = 0;
        for source in sources {
            let file = SourceFile::new("t/x.afk", source);
            for diagnostic in crate::parse(source, crate::agent::fixture()).diagnostics {
                let rendered = diagnostic.render(&file);
                let parts = rendered_parts(&rendered);
                assert_eq!(
                    joined(&parts),
                    rendered,
                    "the parts join back to the render"
                );
                let count = |role: Role| parts.iter().filter(|part| part.role == role).count();
                let severity = diagnostic.severity;
                assert_eq!(count(Role::Location), 1, "{rendered:?}");
                assert_eq!(count(Role::Severity(severity)), 1, "{rendered:?}");
                assert_eq!(count(Role::Carets(severity)), 1, "{rendered:?}");
                let labels = parts
                    .iter()
                    .filter(|part| matches!(part.role, Role::Label(_)))
                    .count();
                assert_eq!(labels, diagnostic.labels.len(), "{rendered:?}");
                seen += 1;
            }
        }
        assert!(
            seen >= sources.len(),
            "every source gives a diagnostic, saw {seen}"
        );
    }
}
