//! The examples in `///` comments (reference §19): a fenced block written ```` ```afk test ````
//! in the description of a top-level declaration is the body of a test of its package. Each
//! is read out of a masked copy of its file, so the test it parses to, and every diagnostic of
//! its syntax, point at the lines of the comment.

use crate::ast::{doc_text, Comment};

/// One fenced example of a declaration's description.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Example {
    /// The line of the opening fence, from 1.
    pub(crate) line: usize,
    /// The file's text with everything but the example's code blanked, which parses as the
    /// test `test "" { … }`: see [`examples`].
    pub(crate) masked: String,
}

/// What a line of a description is to the fences in it.
enum Fence {
    /// Opens a test example: ```` ```afk test ````.
    Test,
    /// Opens or closes any other fenced block.
    Other,
    /// Neither.
    None,
}

fn fence(line: &str) -> Fence {
    let line = line.trim();
    let Some(info) = line.strip_prefix("```") else {
        return Fence::None;
    };
    if info.split_whitespace().eq(["afk", "test"]) {
        Fence::Test
    } else {
        Fence::Other
    }
}

/// The test examples in `run`, the `///` lines of a description read from `src`, in order.
///
/// An example's masked text is `src` with every byte outside its code lines a space, line
/// breaks kept, so that every offset in it is the file's own. Each code line keeps what it
/// holds after its `///`, which is blanked. The opening fence's line starts `test "" {` and
/// the closing fence's line `}`, or, when the comment run ends before a closing fence, the
/// line break after its last line is the `}`. A block of any other kind is skipped whole,
/// so a ```` ```afk ```` block shown in a description is shown only.
pub(crate) fn examples(src: &str, run: &[Comment]) -> Vec<Example> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < run.len() {
        match fence(doc_text(&run[at])) {
            Fence::Test => {
                let open = at;
                // A line that is only the fence closes it; any other line is code.
                let close = run[open + 1..]
                    .iter()
                    .position(|line| doc_text(line).trim() == "```")
                    .map(|n| open + 1 + n);
                let end = close.unwrap_or(run.len());
                if let Some(masked) = mask(src, &run[open..end], close.map(|n| &run[n])) {
                    let line = src[..run[open].span.start].matches('\n').count() + 1;
                    found.push(Example { line, masked });
                }
                at = close.map_or(run.len(), |n| n + 1);
            }
            Fence::Other => {
                // Skip to the line that closes it.
                let close = run[at + 1..]
                    .iter()
                    .position(|line| doc_text(line).trim() == "```");
                at = close.map_or(run.len(), |n| at + 1 + n + 1);
            }
            Fence::None => at += 1,
        }
    }
    found
}

/// `src` masked down to the example `lines`, whose first is the opening fence, closed by
/// `close` when the run holds a closing fence.
fn mask(src: &str, lines: &[Comment], close: Option<&Comment>) -> Option<String> {
    let mut out: Vec<u8> = src
        .bytes()
        .map(|b| if matches!(b, b'\n' | b'\r') { b } else { b' ' })
        .collect();
    let (open, code) = lines.split_first()?;
    let put = |out: &mut Vec<u8>, at: usize, text: &str| {
        out[at..at + text.len()].copy_from_slice(text.as_bytes());
    };
    put(&mut out, open.span.start, "test \"\" {");
    for line in code {
        // The `///` is blank; what follows it is the code, as written.
        let (start, end) = (line.span.start + "///".len(), line.span.end);
        out[start..end].copy_from_slice(&src.as_bytes()[start..end]);
    }
    if let Some(close) = close {
        put(&mut out, close.span.start, "}");
    } else {
        // The run ends first: the line break after its last line closes the block.
        let end = lines.last()?.span.end;
        match out.get_mut(end) {
            Some(byte) => *byte = b'}',
            None => out.push(b'}'),
        }
    }
    String::from_utf8(out).ok()
}
