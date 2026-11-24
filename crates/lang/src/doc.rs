//! A proc's description (reference §1.2): the `///` lines directly above a proc, read in
//! the one plain-text form a described proc takes. A summary of one or more lines comes
//! first, up to the first blank line. After a blank line a line `Parameters:` opens the
//! block of items, one `name : text` line for each parameter at two spaces, a line that
//! wraps indented deeper. After a blank line a last paragraph starts with the word
//! `Returns` and says what the proc gives back. Any spaces before an item's colon are
//! fine, so `name: text` and `name   : text` read the same.
//!
//! [`ProcDoc::read`] reads the lines as written and keeps what the checker and the lint
//! ask of them: the errors where a line is wrong, [`ProcDoc::faults`], and the parts a
//! described proc leaves out, [`ProcDoc::findings`].

use crate::ast::{doc_text, Trivia};
use crate::diag::Span;
use crate::resolve::and_list;
use crate::suggest::nearest;

/// What a proc's `///` lines say of it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcDoc {
    /// The lines before the first blank line, `Parameters:` line or `Returns` paragraph,
    /// joined with line breaks; `None` when there is no such line.
    pub(crate) summary: Option<String>,
    /// Each item of the `Parameters:` block, in order.
    pub(crate) params: Vec<ParamItem>,
    /// The paragraph that starts with `Returns`.
    pub(crate) returns: Option<Paragraph>,
    /// Whether any `///` line holds text: only a described proc is held to the lint.
    pub(crate) described: bool,
    /// Whether a blank line comes before the `Parameters:` line; `None` with no such line.
    block_after_blank: Option<bool>,
    /// The `///` line of each line of the block that is no item and goes on none.
    malformed: Vec<Span>,
}

/// One item of the `Parameters:` block: the name it gives, its text with wrapped lines
/// joined by single spaces, and the `///` line it starts on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParamItem {
    pub(crate) name: String,
    pub(crate) text: String,
    pub(crate) span: Span,
}

/// The paragraph that starts with `Returns`: its lines as written, joined with line
/// breaks, and where it stands.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Paragraph {
    pub(crate) text: String,
    /// Whether a blank line comes before it.
    after_blank: bool,
    /// Whether nothing follows it.
    last: bool,
}

/// A line of the description that is wrong: where, and the error's message and hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineFault {
    pub(crate) span: Span,
    pub(crate) message: String,
    pub(crate) hint: String,
}

/// A part a described proc leaves out or misplaces: the lint's message and hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) message: String,
    pub(crate) hint: String,
}

/// What the lines being read are part of, once the summary is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Text,
    Block,
    Returns,
}

impl ProcDoc {
    /// Reads the `///` lines leading a proc, `trivia` its declaration's (reference §1.2).
    pub(crate) fn read(trivia: &Trivia) -> Self {
        let comments = trivia.doc_lines();
        let lines: Vec<&str> = comments.iter().map(doc_text).collect();
        let summary = summary_end(&lines);
        let mut doc = Self {
            summary: joined(&lines[..summary]),
            described: lines.iter().any(|line| !line.is_empty()),
            ..Self::default()
        };
        let mut part = Part::Text;
        // Whether an item is open for a deeper line to go on with.
        let mut open = false;
        // Where the `Returns` paragraph starts and ends, and whether a blank line is before it.
        let mut returns: Option<(usize, usize, bool)> = None;
        for (at, &line) in lines.iter().enumerate().skip(summary) {
            let span = comments[at].span;
            let after_blank = at == 0 || lines[at - 1].is_empty();
            let opens_block = line == "Parameters:" && doc.block_after_blank.is_none();
            if part == Part::Returns {
                if line.is_empty() || opens_block {
                    part = Part::Text;
                } else {
                    if let Some((_, end, _)) = &mut returns {
                        *end = at + 1;
                    }
                    continue;
                }
            }
            if part == Part::Block {
                let indent = line.len() - line.trim_start_matches(' ').len();
                if line.is_empty() {
                    part = Part::Text;
                    continue;
                }
                if indent > 0 {
                    match (indent, item(line)) {
                        (2, Some((name, text))) => {
                            doc.params.push(ParamItem {
                                name: name.to_owned(),
                                text: text.to_owned(),
                                span,
                            });
                            open = true;
                        }
                        (3.., _) if open => {
                            if let Some(last) = doc.params.last_mut() {
                                if !last.text.is_empty() {
                                    last.text.push(' ');
                                }
                                last.text.push_str(line.trim());
                            }
                        }
                        _ => doc.malformed.push(span),
                    }
                    continue;
                }
                part = Part::Text;
            }
            if opens_block {
                doc.block_after_blank = Some(after_blank);
                part = Part::Block;
                open = false;
            } else if at > 0 && returns.is_none() && starts_returns(line) {
                returns = Some((at, at + 1, after_blank));
                part = Part::Returns;
            }
        }
        doc.returns = returns.map(|(start, end, after_blank)| Paragraph {
            text: lines[start..end].join("\n"),
            after_blank,
            last: lines[end..].iter().all(|line| line.is_empty()),
        });
        doc
    }

    /// The errors of the `Parameters:` block of proc `proc`, whose parameters, a `_` left
    /// out, are `params`: an item that names no parameter or one a second time, an item
    /// without text and a line that is no item and goes on none, each at its line.
    pub(crate) fn faults(&self, proc: &str, params: &[&str]) -> Vec<LineFault> {
        let mut faults = Vec::new();
        for (at, item) in self.params.iter().enumerate() {
            let name = item.name.as_str();
            let (message, hint) = if !params.contains(&name) {
                let hint = match nearest(name, params) {
                    Some(near) => format!("did you mean \"{near}\"?"),
                    None if params.is_empty() => {
                        format!("{proc} takes no parameters: drop the Parameters block")
                    }
                    None => format!("its parameters are {}", and_list(params)),
                };
                (
                    format!("\"{name}\" in the Parameters block names no parameter of {proc}"),
                    hint,
                )
            } else if self.params[..at].iter().any(|before| before.name == name) {
                (
                    format!("\"{name}\" has two items in the Parameters block of {proc}"),
                    "keep one".to_owned(),
                )
            } else if item.text.is_empty() {
                (
                    format!("the item for {name} in the Parameters block of {proc} has no text"),
                    format!("write ///   {name} : <what it is>"),
                )
            } else {
                continue;
            };
            faults.push(LineFault {
                span: item.span,
                message,
                hint,
            });
        }
        for &span in &self.malformed {
            faults.push(LineFault {
                span,
                message: format!(
                    "an item of the Parameters block of {proc} is a name, a colon and its text"
                ),
                hint: "write ///   name : <what it is>, or indent a wrapped line deeper than \
                       two spaces"
                    .to_owned(),
            });
        }
        faults.sort_by_key(|fault| fault.span.start);
        faults
    }

    /// What proc `proc`, whose parameters, a `_` left out, are `params`, and which returns
    /// a value of type `returns` unless that is `None`, leaves out or misplaces in this
    /// description, in the order the lint reports them.
    pub(crate) fn findings(
        &self,
        proc: &str,
        params: &[&str],
        returns: Option<&str>,
    ) -> Vec<Finding> {
        let blank_line = |message: String| Finding {
            message,
            hint: "add a /// line above it".to_owned(),
        };
        let mut findings = Vec::new();
        if self.block_after_blank == Some(false) {
            findings.push(blank_line(format!(
                "Parameters: of {proc} has no blank /// line before it"
            )));
        }
        if let Some(paragraph) = &self.returns {
            if !paragraph.after_blank {
                findings.push(blank_line(format!(
                    "the Returns paragraph of {proc} has no blank /// line before it"
                )));
            }
            if !paragraph.last {
                findings.push(Finding {
                    message: format!(
                        "the Returns paragraph of {proc} is not its description's last"
                    ),
                    hint: "put it last, after the Parameters block".to_owned(),
                });
            }
        }
        for param in params {
            if self.params.iter().any(|item| item.name == *param) {
                continue;
            }
            let hint = if self.block_after_blank.is_some() {
                format!("add ///   {param} : <what it is> to its Parameters block")
            } else {
                format!(
                    "add a blank ///, then /// Parameters: and ///   {param} : <what it is>, \
                     after its summary"
                )
            };
            findings.push(Finding {
                message: format!("the description of {proc} has no item for {param}"),
                hint,
            });
        }
        if let (Some(ty), None) = (returns, &self.returns) {
            findings.push(Finding {
                message: format!(
                    "{proc} returns {ty}, and its description has no Returns paragraph"
                ),
                hint: "end it with a blank /// and /// Returns <what it gives>.".to_owned(),
            });
        }
        findings
    }
}

/// The summary a proc's `///` lines give it: the lines before the first blank line,
/// `Parameters:` line or `Returns` paragraph, joined with line breaks, as [`ProcDoc::read`]
/// reads them; `None` when there is no such line.
pub(crate) fn proc_description(trivia: &Trivia) -> Option<String> {
    let lines: Vec<&str> = trivia.doc_lines().iter().map(doc_text).collect();
    joined(&lines[..summary_end(&lines)])
}

/// How many of `lines`, a description's, are its summary: those before the first blank
/// line, the `Parameters:` line, or a line after the first that starts `Returns`.
fn summary_end(lines: &[&str]) -> usize {
    lines
        .iter()
        .enumerate()
        .position(|(at, line)| {
            line.is_empty() || *line == "Parameters:" || (at > 0 && starts_returns(line))
        })
        .unwrap_or(lines.len())
}

/// Whether `line` starts with the word `Returns`, the start of the paragraph that says
/// what a proc returns.
fn starts_returns(line: &str) -> bool {
    line.strip_prefix("Returns")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// The name and the text of `line`, a line of the block indented two spaces: an
/// identifier, any spaces, a colon and the text, trimmed; `None` for any other line.
fn item(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("  ")?;
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (name, after) = rest.split_at(end);
    let starts = name.chars().next().is_some_and(|c| !c.is_ascii_digit());
    let text = after.trim_start_matches([' ', '\t']).strip_prefix(':')?;
    starts.then(|| (name, text.trim()))
}

/// `lines` joined with line breaks; `None` when there are none.
fn joined(lines: &[&str]) -> Option<String> {
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    /// The doc of the proc `src` declares first.
    fn doc_of(src: &str) -> ProcDoc {
        ProcDoc::read(&decl_of(src).trivia)
    }

    fn decl_of(src: &str) -> crate::ast::Decl {
        let parsed = parse(src, crate::agent::fixture());
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let crate::ast::Item::Decl(decl) = parsed.file.items.into_iter().next().unwrap() else {
            panic!("no declaration first");
        };
        decl
    }

    fn messages(faults: &[LineFault]) -> Vec<(&str, &str)> {
        faults
            .iter()
            .map(|f| (f.message.as_str(), f.hint.as_str()))
            .collect()
    }

    fn items(doc: &ProcDoc) -> Vec<(&str, &str)> {
        doc.params
            .iter()
            .map(|p| (p.name.as_str(), p.text.as_str()))
            .collect()
    }

    const FETCH: &str = "/// Fetches a page over HTTP — 日本 ✓.\n\
        ///\n\
        /// Parameters:\n\
        ///   url     : The address to fetch.\n\
        ///   timeout : How long to wait,\n\
        ///             in seconds, before giving up.\n\
        ///\n\
        /// Returns the page's body,\n\
        /// or why it failed.\n\
        fetch :: proc(url: str, timeout: int?) -> str { url }\n";

    #[test]
    fn reads_the_summary_the_items_and_the_returns_paragraph() {
        let doc = doc_of(FETCH);
        assert_eq!(
            doc.summary.as_deref(),
            Some("Fetches a page over HTTP — 日本 ✓."),
            "{doc:?}"
        );
        assert_eq!(
            items(&doc),
            [
                ("url", "The address to fetch."),
                ("timeout", "How long to wait, in seconds, before giving up.")
            ],
            "{doc:?}"
        );
        let returns = doc.returns.as_ref().expect("a Returns paragraph");
        assert_eq!(returns.text, "Returns the page's body,\nor why it failed.");
        assert!(
            doc.described && returns.after_blank && returns.last,
            "{doc:?}"
        );
        assert_eq!(doc.faults("fetch", &["url", "timeout"]), []);
        assert_eq!(doc.findings("fetch", &["url", "timeout"], Some("str")), []);
    }

    #[test]
    fn an_item_is_at_its_line() {
        let doc = doc_of(FETCH);
        let at = |span: Span| &FETCH[span.start..span.end];
        assert_eq!(
            at(doc.params[0].span),
            "///   url     : The address to fetch."
        );
        assert_eq!(at(doc.params[1].span), "///   timeout : How long to wait,");
    }

    #[test]
    fn a_summary_may_take_several_lines() {
        let doc = doc_of(
            "/// Converts every webm under a folder,\n\
             /// one at a time.\n\
             /// A video that fails is in the errors.\n\
             ///\n\
             /// Parameters:\n\
             ///   root : The folder.\n\
             f :: proc(root: str) { }\n",
        );
        assert_eq!(
            doc.summary.as_deref(),
            Some(
                "Converts every webm under a folder,\none at a time.\n\
                 A video that fails is in the errors."
            ),
            "{doc:?}"
        );
        assert_eq!(items(&doc), [("root", "The folder.")]);
        assert!(doc.returns.is_none(), "{doc:?}");
    }

    #[test]
    fn a_colon_with_no_space_before_it_reads_the_same() {
        let tight = doc_of(
            "/// Fetches.\n///\n/// Parameters:\n///   url: The address.\n///   timeout: How long.\n\
             f :: proc(url: str, timeout: int) { }\n",
        );
        let spaced = doc_of(
            "/// Fetches.\n///\n/// Parameters:\n///   url     : The address.\n\
             ///   timeout   :   How long.\n\
             f :: proc(url: str, timeout: int) { }\n",
        );
        assert_eq!(
            items(&tight),
            [("url", "The address."), ("timeout", "How long.")]
        );
        assert_eq!(items(&tight), items(&spaced));
    }

    #[test]
    fn a_wrapped_line_at_two_spaces_is_an_item_and_deeper_it_goes_on() {
        let src = "/// Fetches.\n///\n/// Parameters:\n\
                   ///   url     : The address.\n\
                   ///   timeout : How long to wait.\n\
                   ///   Default: 30 when nil.\n\
                   f :: proc(url: str, timeout: int?) { }\n";
        let doc = doc_of(src);
        let faults = doc.faults("f", &["url", "timeout"]);
        assert_eq!(
            messages(&faults),
            [(
                "\"Default\" in the Parameters block names no parameter of f",
                "its parameters are url and timeout"
            )]
        );
        assert_eq!(
            &src[faults[0].span.start..faults[0].span.end],
            "///   Default: 30 when nil."
        );
        let deeper = doc_of(&src.replace("///   Default", "///             Default"));
        assert_eq!(deeper.faults("f", &["url", "timeout"]), []);
        assert_eq!(
            items(&deeper),
            [
                ("url", "The address."),
                ("timeout", "How long to wait. Default: 30 when nil.")
            ]
        );
    }

    #[test]
    fn an_item_must_fit_the_procs_parameters() {
        let doc = doc_of(
            "/// Checks.\n\
             ///\n\
             /// Parameters:\n\
             ///   nmae : The target.\n\
             ///   name : The target.\n\
             ///   name : Again.\n\
             ///   zzz : What.\n\
             f :: proc(name: str, dir: str) { }\n",
        );
        assert_eq!(
            messages(&doc.faults("f", &["name", "dir"])),
            [
                (
                    "\"nmae\" in the Parameters block names no parameter of f",
                    "did you mean \"name\"?"
                ),
                (
                    "\"name\" has two items in the Parameters block of f",
                    "keep one"
                ),
                (
                    "\"zzz\" in the Parameters block names no parameter of f",
                    "its parameters are name and dir"
                ),
            ]
        );
        let doc = doc_of("/// Checks.\n///\n/// Parameters:\n///   x : What.\nf :: proc() { }\n");
        assert_eq!(
            messages(&doc.faults("f", &[])),
            [(
                "\"x\" in the Parameters block names no parameter of f",
                "f takes no parameters: drop the Parameters block"
            )]
        );
        let doc =
            doc_of("/// Checks.\n///\n/// Parameters:\n///   _ : What.\nf :: proc(_: int) { }\n");
        assert_eq!(doc.faults("f", &[]).len(), 1, "an item for _ names none");
    }

    #[test]
    fn an_item_without_text_or_a_line_that_is_no_item_is_a_fault() {
        let src = "/// Checks.\n\
             ///\n\
             /// Parameters:\n\
             ///     stray : Before any item.\n\
             ///   x :\n\
             ///   y : Fine.\n\
             ///  one space\n\
             ///   no colon here\n\
             ///   1st : Starts with a digit.\n\
             ///   y2 : Fine, and\n\
             ///        goes on.\n\
             f :: proc(x: int, y: int, y2: int) { }\n";
        let doc = doc_of(src);
        let faults = doc.faults("f", &["x", "y", "y2"]);
        let shown: Vec<_> = faults
            .iter()
            .map(|f| {
                (
                    &src[f.span.start..f.span.end],
                    f.message.as_str(),
                    f.hint.as_str(),
                )
            })
            .collect();
        let malformed = (
            "an item of the Parameters block of f is a name, a colon and its text",
            "write ///   name : <what it is>, or indent a wrapped line deeper than two spaces",
        );
        assert_eq!(
            shown,
            [
                ("///     stray : Before any item.", malformed.0, malformed.1),
                (
                    "///   x :",
                    "the item for x in the Parameters block of f has no text",
                    "write ///   x : <what it is>"
                ),
                ("///  one space", malformed.0, malformed.1),
                ("///   no colon here", malformed.0, malformed.1),
                ("///   1st : Starts with a digit.", malformed.0, malformed.1),
            ]
        );
        assert_eq!(items(&doc)[2], ("y2", "Fine, and goes on."));
    }

    #[test]
    fn a_blank_line_ends_the_block_and_crlf_reads_as_a_line_break() {
        let doc = doc_of(
            "/// Checks.\r\n\
             ///\r\n\
             /// Parameters:\r\n\
             ///   x : One,\r\n\
             ///       two.\r\n\
             ///\r\n\
             /// A note.\r\n\
             /// Returns it.\r\n\
             f :: proc(x: int) -> int { x }\r\n",
        );
        assert_eq!(doc.summary.as_deref(), Some("Checks."), "{doc:?}");
        assert_eq!(items(&doc), [("x", "One, two.")], "{doc:?}");
        assert_eq!(doc.faults("f", &["x"]), []);
        let returns = doc.returns.as_ref().expect("a Returns paragraph");
        assert_eq!(returns.text, "Returns it.");
        assert!(!returns.after_blank && returns.last, "{doc:?}");
    }

    #[test]
    fn a_blank_source_line_ends_the_description() {
        let doc = doc_of("/// Lost.\n\n/// Kept.\r\nf :: proc(x: int) { }\n");
        assert_eq!(doc.summary.as_deref(), Some("Kept."), "{doc:?}");
        let doc = doc_of("//// not a doc line\nf :: proc() { }\n");
        assert!(!doc.described, "{doc:?}");
    }

    #[test]
    fn a_proc_with_no_description_is_not_described() {
        let doc = doc_of("f :: proc(x: int) -> int { x }\n");
        assert!(!doc.described && doc.summary.is_none(), "{doc:?}");
    }

    #[test]
    fn a_procs_description_is_the_summary_its_doc_reads() {
        for src in [
            FETCH,
            "/// Lost.\n\n/// Kept.\r\nf :: proc(x: int) { }\n",
            "/// One.\r\n/// Two.\r\n///\r\n/// Returns it.\r\nf :: proc() -> int { 1 }\n",
            "/// One.\n/// Returns it.\nf :: proc() -> int { 1 }\n",
            "/// Returns the one.\nf :: proc() -> int { 1 }\n",
            "/// Parameters:\n///   x : What.\nf :: proc(x: int) { }\n",
            "f :: proc() { }\n",
        ] {
            let decl = decl_of(src);
            assert_eq!(
                proc_description(&decl.trivia),
                ProcDoc::read(&decl.trivia).summary,
                "{src}"
            );
        }
        let doc = doc_of("/// One.\n/// Returns it.\nf :: proc() -> int { 1 }\n");
        assert_eq!(doc.summary.as_deref(), Some("One."), "{doc:?}");
        let doc = doc_of("/// Returns the one.\nf :: proc() -> int { 1 }\n");
        assert_eq!(doc.summary.as_deref(), Some("Returns the one."), "{doc:?}");
        assert!(doc.returns.is_none(), "{doc:?}");
    }

    #[test]
    fn a_described_proc_is_asked_for_each_part() {
        let doc = doc_of("/// Checks it.\nf :: proc(name: str, dir: str) -> bool { true }\n");
        assert_eq!(
            doc.findings("f", &["name", "dir"], Some("bool"))
                .iter()
                .map(|f| (f.message.as_str(), f.hint.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    "the description of f has no item for name",
                    "add a blank ///, then /// Parameters: and ///   name : <what it is>, \
                     after its summary"
                ),
                (
                    "the description of f has no item for dir",
                    "add a blank ///, then /// Parameters: and ///   dir : <what it is>, \
                     after its summary"
                ),
                (
                    "f returns bool, and its description has no Returns paragraph",
                    "end it with a blank /// and /// Returns <what it gives>."
                ),
            ]
        );
        let doc = doc_of(
            "/// Checks it.\n/// Parameters:\n///   name : The name.\n\
             /// Returns it.\n/// Parameters again.\n///\n/// Last.\n\
             f :: proc(name: str, dir: str) { }\n",
        );
        assert_eq!(
            doc.findings("f", &["name", "dir"], None)
                .iter()
                .map(|f| (f.message.as_str(), f.hint.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    "Parameters: of f has no blank /// line before it",
                    "add a /// line above it"
                ),
                (
                    "the Returns paragraph of f has no blank /// line before it",
                    "add a /// line above it"
                ),
                (
                    "the Returns paragraph of f is not its description's last",
                    "put it last, after the Parameters block"
                ),
                (
                    "the description of f has no item for dir",
                    "add ///   dir : <what it is> to its Parameters block"
                ),
            ]
        );
    }

    #[test]
    fn a_returns_paragraph_before_the_block_is_not_last() {
        let doc = doc_of(
            "/// Checks it.\n///\n/// Returns it.\n///\n/// Parameters:\n///   x : What.\n\
             f :: proc(x: int) -> int { x }\n",
        );
        let found: Vec<_> = doc
            .findings("f", &["x"], Some("int"))
            .into_iter()
            .map(|f| f.message)
            .collect();
        assert_eq!(
            found,
            ["the Returns paragraph of f is not its description's last"]
        );
        assert_eq!(items(&doc), [("x", "What.")]);
    }
}
