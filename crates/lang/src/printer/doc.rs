//! A small document IR and its renderer, after Wadler's "prettier printer" as
//! Prettier runs it: the printer says where a line may break, and the renderer decides,
//! outer group first and left to right, which groups stay on one line.
//!
//! - A [`Doc::Group`] prints flat when it, and the rest of its line up to the next place
//!   that line may break, fits in [`WIDTH`] columns; otherwise each of its own
//!   [`Doc::Line`]s breaks. A group holding a [`Doc::HardLine`], a
//!   [`Doc::BreakParent`] or multi-line [`Doc::Raw`] text is broken, and so is every
//!   group around it.
//! - The renderer never prints a blank line or trailing blanks of its own: a break on a
//!   line holding nothing yet only moves its indentation, and blanks at the start of a
//!   line are dropped. Blank lines are the block printer's.
//! - A [`Doc::Fenced`] backtick string ends its line at its closing fence, but is not a
//!   break: whatever follows it goes on the next line, at the indent of the line its
//!   opening fence is on, and the group around it lays out as if the string were one
//!   line. Measuring a group, the string adds its opening fence and then starts that
//!   follower line, so a group holding one fits when each line it makes fits.
//!
//! - A [`Doc::Verbatim`] stretch, lines a `// fmt: off` keeps, starts a line of its own
//!   at column 0 and is copied as written, trailing blanks included.
//!
//! Widths are display columns.

use unicode_width::UnicodeWidthStr;

/// The column limit.
pub(super) const WIDTH: usize = 100;

/// What one indent level adds.
pub(super) const INDENT: usize = 2;

/// A document.
#[derive(Debug, Clone)]
pub(super) enum Doc {
    /// Text on one line.
    Text(String),
    /// A space, or a line break when its group breaks.
    Line,
    /// Nothing, or a line break when its group breaks.
    SoftLine,
    /// Always a line break; breaks every group around it.
    HardLine,
    /// Prints nothing; breaks every group around it.
    BreakParent,
    /// Text printed only when its group breaks: a trailing comma.
    IfBreak(&'static str),
    /// Documents one after another.
    Concat(Vec<Self>),
    /// Its document one level deeper: the lines it breaks start [`INDENT`] further in.
    Indent(Box<Self>),
    /// Its document aligned: the lines it breaks start this many columns further in.
    Align(usize, Box<Self>),
    /// A choice between one line and breaking its own lines.
    Group(Box<Group>),
    /// A backtick string.
    Fenced(Box<Fence>),
    /// Text printed as it is, line breaks included: a `$` line, a multi-line block
    /// comment, a block the block printer has laid out.
    Raw(String),
    /// Lines kept as written, each ending in its line break but a last one that ends
    /// at its container's closer: printed from column 0 of a line of their own, and
    /// nothing when there are none.
    Verbatim(String),
}

/// A group: its document, and whether something in it forces it to break.
#[derive(Debug, Clone)]
pub(super) struct Group {
    doc: Doc,
    hard: bool,
}

/// A backtick string, as written.
#[derive(Debug, Clone)]
pub(super) struct Fence {
    /// The opening backticks.
    pub(super) open: String,
    /// The content lines, each as written, its `\r` dropped.
    pub(super) lines: Vec<String>,
    /// The closing fence's line: its indentation and backticks.
    pub(super) close: String,
    /// The width of the indentation the closing fence and content lines share, when the
    /// line holding the opening fence and the closing fence are indented with spaces
    /// only, so the string can move by whole spaces; `None` copies it as written.
    pub(super) shift: Option<Shift>,
}

/// What a re-indented backtick string moves relative to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Shift {
    /// The indent, in spaces, of the source line holding the opening fence.
    pub(super) opener_line: usize,
    /// The closing fence's indent, in spaces.
    pub(super) fence: usize,
}

impl Doc {
    pub(super) fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub(super) fn indent(doc: Self) -> Self {
        Self::Indent(Box::new(doc))
    }

    /// A group around `doc`, broken if anything in it forces a break.
    pub(super) fn group(doc: Self) -> Self {
        let hard = doc.is_hard();
        Self::Group(Box::new(Group { doc, hard }))
    }

    /// Whether `self` holds a line break of its own: a [`Doc::HardLine`] or multi-line
    /// [`Doc::Raw`] text, in any group.
    pub(super) fn breaks_line(&self) -> bool {
        match self {
            Self::HardLine | Self::Verbatim(_) => true,
            Self::Raw(text) => text.contains('\n'),
            Self::Concat(docs) => docs.iter().any(Self::breaks_line),
            Self::Indent(doc) | Self::Align(_, doc) => doc.breaks_line(),
            Self::Group(group) => group.hard && group.doc.breaks_line(),
            Self::Text(_)
            | Self::Line
            | Self::SoftLine
            | Self::BreakParent
            | Self::IfBreak(_)
            | Self::Fenced(_) => false,
        }
    }

    /// Whether `self`, outside any group of its own, forces a break.
    pub(super) fn is_hard(&self) -> bool {
        match self {
            Self::HardLine | Self::BreakParent | Self::Verbatim(_) => true,
            Self::Raw(text) => text.contains('\n'),
            Self::Concat(docs) => docs.iter().any(Self::is_hard),
            Self::Indent(doc) | Self::Align(_, doc) => doc.is_hard(),
            Self::Group(group) => group.hard,
            Self::Text(_) | Self::Line | Self::SoftLine | Self::IfBreak(_) | Self::Fenced(_) => {
                false
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Flat,
    Break,
}

/// One pending piece of work: a document at an indent, in a mode.
type Cmd<'d> = (usize, Mode, &'d Doc);

/// Renders `doc` as the code of one line-level item whose first line is indented by
/// `indent`: the text after that first indentation, later lines indented in full, with
/// no trailing blanks or line break.
pub(super) fn render(doc: &Doc, indent: usize) -> String {
    let mut out = Out {
        text: String::new(),
        col: indent,
        line_indent: indent,
        floor: 0,
        fresh: true,
        follower: false,
        first: true,
    };
    let mut stack: Vec<Cmd<'_>> = vec![(indent, Mode::Break, doc)];
    while let Some((ind, mode, doc)) = stack.pop() {
        match doc {
            Doc::Text(text) => out.text(text),
            Doc::Line if mode == Mode::Flat => out.text(" "),
            Doc::SoftLine if mode == Mode::Flat => {}
            Doc::Line | Doc::SoftLine | Doc::HardLine => out.newline(ind),
            Doc::BreakParent => {}
            Doc::IfBreak(text) => {
                if mode == Mode::Break {
                    out.text(text);
                }
            }
            Doc::Concat(docs) => stack.extend(docs.iter().rev().map(|doc| (ind, mode, doc))),
            Doc::Indent(doc) => stack.push((ind + INDENT, mode, doc)),
            Doc::Align(n, doc) => stack.push((ind + n, mode, doc)),
            Doc::Group(group) => {
                let mode = match mode {
                    Mode::Flat => Mode::Flat,
                    Mode::Break if group.hard => Mode::Break,
                    Mode::Break => {
                        let left = WIDTH as isize - out.col as isize;
                        let measure = Measure {
                            left,
                            line_indent: out.line_indent,
                            follower: out.follower || out.fresh,
                        };
                        if measure.fits((ind, Mode::Flat, &group.doc), &stack) {
                            Mode::Flat
                        } else {
                            Mode::Break
                        }
                    }
                };
                stack.push((ind, mode, &group.doc));
            }
            Doc::Fenced(fence) => out.fence(fence),
            Doc::Raw(text) => out.raw(text),
            Doc::Verbatim(text) => out.verbatim(text),
        }
    }
    out.finish()
}

/// The text being rendered and where it is.
struct Out {
    text: String,
    /// The display column the next text starts at.
    col: usize,
    /// The indent of the current line.
    line_indent: usize,
    /// Text before this offset is copied, never trimmed.
    floor: usize,
    /// Nothing but indentation on the current line yet.
    fresh: bool,
    /// A backtick string's closing fence ended the last line: the next text starts a
    /// new one, at `line_indent`.
    follower: bool,
    /// Still on the first line, whose indentation is the caller's.
    first: bool,
}

impl Out {
    fn text(&mut self, text: &str) {
        let text = if self.fresh || self.follower {
            text.trim_start_matches(' ')
        } else {
            text
        };
        if text.is_empty() {
            return;
        }
        if self.follower {
            self.follower = false;
            self.break_line(self.line_indent);
        }
        self.text.push_str(text);
        self.col += text.width();
        self.fresh = false;
    }

    /// A line break, unless the line holds nothing yet, which then only takes
    /// `indent`.
    fn newline(&mut self, indent: usize) {
        self.follower = false;
        if self.fresh && self.first {
            return;
        }
        if self.fresh {
            let trimmed = self.text.trim_end_matches(' ').len().max(self.floor);
            self.text.truncate(trimmed);
            self.text.extend(std::iter::repeat_n(' ', indent));
            self.col = indent;
            self.line_indent = indent;
            return;
        }
        self.break_line(indent);
    }

    fn break_line(&mut self, indent: usize) {
        let trimmed = self.text.trim_end_matches(' ').len().max(self.floor);
        self.text.truncate(trimmed);
        self.text.push('\n');
        self.text.extend(std::iter::repeat_n(' ', indent));
        self.col = indent;
        self.line_indent = indent;
        self.fresh = true;
        self.first = false;
    }

    fn fence(&mut self, fence: &Fence) {
        self.text(&fence.open);
        let (shift, fence_line) = match fence.shift {
            Some(shift) => {
                let delta = self.line_indent as isize - shift.opener_line as isize;
                let moved = (shift.fence as isize + delta).max(0);
                let close = format!(
                    "{}{}",
                    " ".repeat(moved as usize),
                    fence.close.trim_start_matches(' ')
                );
                (moved - shift.fence as isize, close)
            }
            None => (0, fence.close.clone()),
        };
        for line in &fence.lines {
            self.text.push('\n');
            if line.trim_matches([' ', '\t']).is_empty() {
                continue;
            }
            match shift {
                0.. => {
                    self.text.extend(std::iter::repeat_n(' ', shift as usize));
                    self.text.push_str(line);
                }
                _ => self.text.push_str(&line[shift.unsigned_abs()..]),
            }
        }
        self.text.push('\n');
        self.text.push_str(&fence_line);
        self.first = false;
        self.floor = self.text.len();
        self.col = self.line_indent;
        self.fresh = false;
        self.follower = true;
    }

    fn raw(&mut self, text: &str) {
        if self.follower {
            self.follower = false;
            self.break_line(self.line_indent);
        }
        self.text.push_str(text);
        self.fresh = false;
        // A `$` line's trailing blanks are its command's.
        self.floor = self.text.len();
        match text.rsplit_once('\n') {
            Some((_, last)) => {
                self.first = false;
                self.col = last.width();
                self.line_indent = last.len() - last.trim_start_matches(' ').len();
            }
            None => self.col += text.width(),
        }
    }

    fn verbatim(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.fresh {
            self.break_line(0);
        }
        // Drop the indent the fresh line holds: kept lines carry their own.
        let trimmed = self.text.trim_end_matches(' ').len().max(self.floor);
        self.text.truncate(trimmed);
        let text = text.strip_suffix('\n').unwrap_or(text);
        self.text.push_str(text);
        self.floor = self.text.len();
        self.fresh = false;
        self.follower = false;
        self.first = false;
        let last = text.rsplit('\n').next().unwrap_or(text);
        self.col = last.width();
        self.line_indent = last.len() - last.trim_start_matches(' ').len();
    }

    fn finish(mut self) -> String {
        let trimmed = self
            .text
            .trim_end_matches([' ', '\n'])
            .len()
            .max(self.floor);
        self.text.truncate(trimmed);
        self.text
    }
}

/// A walk measuring whether a group fits, over the group flat and then the rest of its
/// line.
struct Measure {
    /// The columns left.
    left: isize,
    /// The indent of the line being measured.
    line_indent: usize,
    /// Blanks are dropped before the next text: the measure starts a line, or follows
    /// a closing fence.
    follower: bool,
}

impl Measure {
    fn fits(mut self, next: Cmd<'_>, rest: &[Cmd<'_>]) -> bool {
        let mut rest = rest.iter().rev();
        let mut cmds = vec![next];
        while self.left >= 0 {
            let Some((ind, mode, doc)) = cmds.pop() else {
                match rest.next() {
                    Some(&cmd) => {
                        cmds.push(cmd);
                        continue;
                    }
                    None => return true,
                }
            };
            match doc {
                Doc::Text(text) => self.text(text),
                Doc::Line | Doc::SoftLine if mode == Mode::Break => return true,
                Doc::Line => self.text(" "),
                Doc::SoftLine | Doc::BreakParent => {}
                Doc::HardLine => return true,
                Doc::IfBreak(text) => {
                    if mode == Mode::Break {
                        self.text(text);
                    }
                }
                Doc::Concat(docs) => cmds.extend(docs.iter().rev().map(|doc| (ind, mode, doc))),
                Doc::Indent(doc) => cmds.push((ind + INDENT, mode, doc)),
                Doc::Align(n, doc) => cmds.push((ind + n, mode, doc)),
                Doc::Group(group) => {
                    let mode = if group.hard { Mode::Break } else { mode };
                    cmds.push((ind, mode, &group.doc));
                }
                Doc::Fenced(fence) => {
                    self.text(&fence.open);
                    if self.left < 0 {
                        return false;
                    }
                    self.left = WIDTH as isize - self.line_indent as isize;
                    self.follower = true;
                }
                Doc::Raw(text) => {
                    let first = text.split('\n').next().unwrap_or_default();
                    self.text(first);
                    if text.contains('\n') {
                        return self.left >= 0;
                    }
                }
                // Kept lines start a line of their own, so the measured one ends here.
                Doc::Verbatim(_) => return self.left >= 0,
            }
        }
        false
    }

    fn text(&mut self, text: &str) {
        let text = if self.follower {
            text.trim_start_matches(' ')
        } else {
            text
        };
        if !text.is_empty() {
            self.follower = false;
            self.left -= text.width() as isize;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Doc {
        let mut inner = vec![Doc::Line];
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                inner.extend([Doc::text(","), Doc::Line]);
            }
            inner.push(Doc::text(*item));
        }
        inner.push(Doc::IfBreak(","));
        Doc::group(Doc::Concat(vec![
            Doc::text("["),
            Doc::indent(Doc::Concat(inner)),
            Doc::Line,
            Doc::text("]"),
        ]))
    }

    #[test]
    fn a_group_that_fits_in_exactly_the_width_stays_flat() {
        // `X :: [ ` is 7 columns and ` ]` 2, so a 91-column item makes 100.
        let item = "a".repeat(91);
        let doc = Doc::Concat(vec![Doc::text("X :: "), list(&[&item])]);
        assert_eq!(render(&doc, 0), format!("X :: [ {item} ]"));

        let item = "a".repeat(92);
        let doc = Doc::Concat(vec![Doc::text("X :: "), list(&[&item])]);
        assert_eq!(render(&doc, 0), format!("X :: [\n  {item},\n]"));
    }

    #[test]
    fn wide_glyphs_count_their_display_columns() {
        // 45 two-column glyphs are 90 columns but 135 bytes.
        let item = "名".repeat(45);
        let doc = Doc::Concat(vec![Doc::text("X :: "), list(&[&item])]);
        assert_eq!(render(&doc, 0), format!("X :: [ {item} ]"));
        let item = "名".repeat(47);
        let doc = Doc::Concat(vec![Doc::text("X :: "), list(&[&item])]);
        assert_eq!(render(&doc, 0), format!("X :: [\n  {item},\n]"));
    }

    #[test]
    fn a_hard_line_breaks_every_group_around_it_and_never_doubles() {
        let inner = Doc::Concat(vec![Doc::text("a"), Doc::text(" // why"), Doc::HardLine]);
        let doc = Doc::group(Doc::Concat(vec![
            Doc::text("f("),
            Doc::indent(Doc::Concat(vec![Doc::SoftLine, inner, Doc::SoftLine])),
            Doc::SoftLine,
            Doc::text(")"),
        ]));
        assert_eq!(render(&doc, 2), "f(\n    a // why\n  )");
    }

    #[test]
    fn an_aligned_group_breaks_its_lines_under_its_first_column() {
        // A settings list after `paths `: a break lands under its first item, 6 columns
        // past the line's indent, wide glyphs counting two columns toward the width.
        let item = |text: &str| Doc::text(format!("\"{text}\""));
        let list = |items: &[&str]| {
            let mut docs = Vec::new();
            for (i, text) in items.iter().enumerate() {
                if i > 0 {
                    docs.extend([Doc::text(","), Doc::Line]);
                }
                docs.push(item(text));
            }
            Doc::Concat(vec![
                Doc::text("paths "),
                Doc::Align(6, Box::new(Doc::group(Doc::Concat(docs)))),
            ])
        };
        assert_eq!(
            render(&list(&["docs", "設計"]), 2),
            "paths \"docs\", \"設計\""
        );
        let long = "設計".repeat(24);
        assert_eq!(
            render(&list(&["docs", &long, "README.md"]), 2),
            format!("paths \"docs\",\n        \"{long}\",\n        \"README.md\"")
        );
    }

    #[test]
    fn verbatim_text_starts_at_column_zero_and_keeps_its_blanks() {
        let kept = |text: &str| {
            Doc::Concat(vec![
                Doc::text("// fmt: off"),
                Doc::HardLine,
                Doc::Verbatim(text.into()),
            ])
        };
        let doc = |text: &str| {
            Doc::Concat(vec![
                Doc::text("X :: "),
                Doc::group(Doc::Concat(vec![
                    Doc::text("["),
                    Doc::indent(Doc::Concat(vec![Doc::Line, kept(text)])),
                    Doc::Line,
                    Doc::text("]"),
                ])),
            ])
        };
        // A tab, wide glyphs and trailing blanks come back as written, a last line
        // break dropped before the `]`.
        assert_eq!(
            render(&doc("\t[ \"高\",   1 ],   \n  [ \"低\", 2 ],\n"), 0),
            "X :: [\n  // fmt: off\n\t[ \"高\",   1 ],   \n  [ \"低\", 2 ],\n]"
        );
        // Lines that end at the closer keep the blanks inside them.
        assert_eq!(
            render(&doc("  1,  2   "), 2),
            "X :: [\n    // fmt: off\n  1,  2   \n  ]"
        );
        // A blank line is kept; no lines at all print nothing.
        assert_eq!(render(&doc("\n"), 0), "X :: [\n  // fmt: off\n\n]");
        assert_eq!(render(&doc(""), 0), "X :: [\n  // fmt: off\n]");
    }

    #[test]
    fn a_fence_hands_the_rest_of_its_line_to_a_follower_line() {
        let fence = Doc::Fenced(Box::new(Fence {
            open: "```".into(),
            lines: vec![
                "    echo hi".into(),
                String::new(),
                "    echo there  ".into(),
            ],
            close: "    ```".into(),
            shift: Some(Shift {
                opener_line: 4,
                fence: 4,
            }),
        }));
        let doc = Doc::Concat(vec![
            Doc::text("r := sh("),
            fence,
            Doc::text(", timeout=5m)"),
        ]);
        assert_eq!(
            render(&doc, 2),
            "r := sh(```\n  echo hi\n\n  echo there  \n  ```\n  , timeout=5m)"
        );
    }
}
