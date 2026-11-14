//! `// fmt: off` and `// fmt: on`, each a line comment alone on its line: the lines between
//! them are written back as they stand. A marker is read in the comments before a
//! line-level node, a list item or a map entry, or before its container's closer, and the
//! pairs are found per container, so `canon` and the printer agree on what is kept.
//!
//! In one container, a `// fmt: off` opens a stretch, and the first `// fmt: on` after it
//! closes it. Every node from the one the `off` leads up to the one the `on` leads is
//! kept, and so is everything inside them, markers included. A stretch with no
//! `// fmt: on` runs to the container's closer, or to the end of the file. A
//! `// fmt: on` with no stretch open is a plain comment.

use std::ops::Range;

use crate::ast::{Comment, Trivia};
use crate::diag::Span;
use crate::lexer::lex;

/// The comment that turns formatting off.
pub(super) const OFF: &str = "// fmt: off";

/// The comment that turns formatting back on.
pub(super) const ON: &str = "// fmt: on";

/// Which marker a comment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Marker {
    Off,
    On,
}

/// Every marker of a file, by where it starts.
#[derive(Debug, Default)]
pub(super) struct Markers {
    at: Vec<(usize, Marker)>,
}

impl Markers {
    /// The markers of `src`.
    pub(super) fn new(src: &str) -> Self {
        Self::from_spans(src, &lex(src).comments)
    }

    /// The markers among `comments`, the spans of every comment in `src`, in order.
    pub(super) fn from_spans(src: &str, comments: &[Span]) -> Self {
        let at = comments
            .iter()
            .filter(|span| own_line(src, **span))
            .filter_map(|span| {
                let text = src[span.start..span.end].trim_end_matches([' ', '\t', '\r']);
                let marker = match text {
                    OFF => Marker::Off,
                    ON => Marker::On,
                    _ => return None,
                };
                Some((span.start, marker))
            })
            .collect();
        Self { at }
    }

    /// The marker `comment` is, if it is one.
    pub(super) fn of(&self, comment: &Comment) -> Option<Marker> {
        let at = self
            .at
            .binary_search_by_key(&comment.span.start, |(start, _)| *start)
            .ok()?;
        Some(self.at[at].1)
    }

    /// The stretches of one container, whose `slots` are the comments leading each of its
    /// nodes, in order, and last the comments before its closer.
    pub(super) fn scan(&self, slots: &[&[Comment]]) -> Scan {
        let mut scan = Scan::default();
        let mut open: Option<At> = None;
        if !self.at.is_empty() {
            for (slot, comments) in slots.iter().enumerate() {
                for (index, comment) in comments.iter().enumerate() {
                    let at = At {
                        slot,
                        index,
                        span: comment.span,
                    };
                    match (self.of(comment), open) {
                        (Some(Marker::Off), None) => open = Some(at),
                        (Some(Marker::On), Some(off)) => {
                            scan.stretches.push(Stretch { off, on: Some(at) });
                            open = None;
                        }
                        (Some(Marker::On), None) => scan.stray.push(comment.span.start),
                        _ => {}
                    }
                }
            }
        }
        if let Some(off) = open {
            scan.stretches.push(Stretch { off, on: None });
        }
        scan
    }

    /// Every marker, as where it starts and which it is, in order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, Marker)> + '_ {
        self.at.iter().copied()
    }
}

/// The stretches found in one container, in order, and where each `// fmt: on` with no
/// stretch open there starts.
#[derive(Debug, Default)]
pub(super) struct Scan {
    pub(super) stretches: Vec<Stretch>,
    pub(super) stray: Vec<usize>,
}

impl Scan {
    /// Whether it reads no marker.
    pub(super) fn is_empty(&self) -> bool {
        self.stretches.is_empty() && self.stray.is_empty()
    }

    /// Whether node `node` of the container lies in a stretch.
    pub(super) fn kept(&self, node: usize) -> bool {
        self.stretches
            .iter()
            .any(|s| s.off.slot <= node && s.on.is_none_or(|on| node < on.slot))
    }
}

/// A run of kept lines: the `// fmt: off` that opens it, and the `// fmt: on` that closes
/// it, if one does.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stretch {
    pub(super) off: At,
    pub(super) on: Option<At>,
}

impl Stretch {
    /// Where its kept lines are in `src`: from the line after the `// fmt: off` to the
    /// start of the `// fmt: on`'s line. With no `// fmt: on`, they run to `closer`, the
    /// container's `}` or the end of the file: to the start of the closer's line when only
    /// blanks come before it there, otherwise to the closer itself, the blanks before it
    /// left out.
    pub(super) fn kept(&self, src: &str, closer: usize) -> Range<usize> {
        let off = self.off.span.end;
        let start = src[off..].find('\n').map_or(src.len(), |i| off + i + 1);
        let end = match self.on {
            Some(on) => line_start(src, on.span.start),
            None if closer == src.len() => closer,
            None => {
                let line = line_start(src, closer);
                let before = src[..closer].trim_end_matches([' ', '\t']).len();
                if before <= line {
                    line
                } else {
                    before
                }
            }
        };
        start..end.max(start)
    }
}

/// How the printer read the markers of a file, so `afkd lint` can tell the ones it reads
/// as plain comments.
#[derive(Debug, Default)]
pub(super) struct Reading {
    /// Where each marker read as one starts: a `// fmt: off` that opens a stretch and a
    /// `// fmt: on` that closes one.
    pub(super) read: Vec<usize>,
    /// Where each `// fmt: on` read in a container with no stretch open starts.
    pub(super) stray: Vec<usize>,
    /// The lines each stretch keeps, which are not read.
    pub(super) kept: Vec<Range<usize>>,
}

impl Reading {
    /// Records `scan`, of a container of `src` whose closer is at `closer`.
    pub(super) fn record(&mut self, src: &str, scan: &Scan, closer: usize) {
        for stretch in &scan.stretches {
            self.read.push(stretch.off.span.start);
            self.read.extend(stretch.on.map(|on| on.span.start));
            self.kept.push(stretch.kept(src, closer));
        }
        self.stray.extend(&scan.stray);
    }
}

/// A marker's place in a container: its slot, its index among the slot's comments, and
/// its span.
#[derive(Debug, Clone, Copy)]
pub(super) struct At {
    pub(super) slot: usize,
    pub(super) index: usize,
    pub(super) span: Span,
}

/// The slots of a list's items or a map's entries, each one's comments read by `trivia`:
/// those leading each, and last those after the last, which sit before the closer. None
/// for no items.
pub(super) fn list_slots<'t, T>(
    nodes: &'t [T],
    trivia: impl Fn(&'t T) -> &'t Trivia,
) -> Vec<&'t [Comment]> {
    let end = nodes.last().map(|last| trivia(last).trailing());
    nodes
        .iter()
        .map(|node| trivia(node).leading())
        .chain(end)
        .collect()
}

/// The kept lines spanning `range` of `src` as the printer writes them: every line end a
/// `\n`, the last line's included. Empty for no lines.
pub(super) fn kept_text(src: &str, range: Range<usize>) -> String {
    src[range].replace("\r\n", "\n")
}

/// Whether the comment at `span` was written alone on its lines.
pub(super) fn own_line(src: &str, span: Span) -> bool {
    let blank = |text: &str| text.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r'));
    let line_end = src[span.end..]
        .find('\n')
        .map_or(src.len(), |i| span.end + i);
    blank(&src[line_start(src, span.start)..span.start]) && blank(&src[span.end..line_end])
}

/// Where the line holding `pos` starts.
fn line_start(src: &str, pos: usize) -> usize {
    src[..pos].rfind('\n').map_or(0, |i| i + 1)
}
