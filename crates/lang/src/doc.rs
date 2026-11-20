//! A proc's description and its tags (reference §1.2): the `///` lines directly above a proc,
//! read into the text that describes it, what each `@param <name> <text>` line says of a
//! parameter and what an `@return <text>` line says the proc returns, as Javadoc writes
//! them. A tag is a line that starts with `@` and a word of ASCII letters, then a space or
//! the end of the line, so `/// @local/inbox/triage` is text. A line after a tag that is no
//! tag continues it, as description lines continue one another.

use crate::ast::{doc_text, Trivia};
use crate::diag::Span;
use crate::resolve::and_list;
use crate::suggest::nearest;

/// The tags a proc's `///` lines take.
const TAGS: [&str; 2] = ["param", "return"];

/// What a proc's `///` lines say of it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcDoc {
    /// The lines before the first tag, joined with line breaks, without the empty lines that
    /// end them; `None` when there is no such line.
    pub(crate) description: Option<String>,
    /// Each `@param`, in order.
    pub(crate) params: Vec<ParamTag>,
    /// Each `@return`, in order: more than one is a fault.
    pub(crate) returns: Vec<Tag>,
    /// What is wrong with a tag as written, whatever the proc declares.
    faults: Vec<TagFault>,
}

/// One `@param` line: the parameter it names and what it says of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParamTag {
    /// The parameter's name.
    pub(crate) name: String,
    /// The tag's text and line.
    pub(crate) tag: Tag,
}

/// One tag's text, its continuation lines joined to it with line breaks, and the `///` line
/// it starts on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tag {
    pub(crate) text: String,
    pub(crate) span: Span,
}

/// A tag that is wrong: where, and the error's message and hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TagFault {
    pub(crate) span: Span,
    pub(crate) message: String,
    pub(crate) hint: String,
}

/// A tag being read: its word, what follows it on its line, its continuation lines and
/// where it starts.
struct Open<'c> {
    word: &'c str,
    rest: &'c str,
    lines: Vec<&'c str>,
    span: Span,
}

impl ProcDoc {
    /// Reads the `///` lines leading a proc, `trivia` its declaration's (reference §1.2), the
    /// proc's name being `proc` for the faults' words.
    pub(crate) fn read(trivia: &Trivia, proc: &str) -> Self {
        let mut doc = Self::default();
        let mut description: Vec<&str> = Vec::new();
        let mut open: Option<Open<'_>> = None;
        for comment in trivia.doc_lines() {
            let line = doc_text(comment);
            match tag_word(line) {
                Some((word, rest)) => {
                    if let Some(done) = open.take() {
                        doc.close(done, proc);
                    }
                    open = Some(Open {
                        word,
                        rest,
                        lines: Vec::new(),
                        span: comment.span,
                    });
                }
                None => match &mut open {
                    Some(tag) => tag.lines.push(line),
                    None => description.push(line),
                },
            }
        }
        if let Some(done) = open {
            doc.close(done, proc);
        }
        doc.description = joined(&description);
        doc
    }

    /// The faults of these tags on proc `proc`, whose parameters are `params` and which
    /// returns a value when `returns`: each tag as written, an `@param` naming no
    /// parameter, a second `@param` for one, a second `@return`, and `@return` on a proc
    /// that returns nothing.
    pub(crate) fn faults(&self, proc: &str, params: &[&str], returns: bool) -> Vec<TagFault> {
        let mut faults = self.faults.clone();
        for (i, param) in self.params.iter().enumerate() {
            let name = param.name.as_str();
            if !params.contains(&name) {
                let hint = match nearest(name, params) {
                    Some(near) => format!("did you mean \"{near}\"?"),
                    None if params.is_empty() => {
                        format!("{proc} takes no parameters: drop the @param line")
                    }
                    None => format!("its parameters are {}", and_list(params)),
                };
                faults.push(TagFault {
                    span: param.tag.span,
                    message: format!("@param \"{name}\" names no parameter of {proc}"),
                    hint,
                });
            } else if self.params[..i].iter().any(|p| p.name == name) {
                faults.push(TagFault {
                    span: param.tag.span,
                    message: format!("@param \"{name}\" is written twice for {proc}"),
                    hint: "keep one".to_owned(),
                });
            }
        }
        for tag in self.returns.iter().skip(1) {
            faults.push(TagFault {
                span: tag.span,
                message: format!("@return is written twice for {proc}"),
                hint: "keep one".to_owned(),
            });
        }
        if let (false, Some(tag)) = (returns, self.returns.first()) {
            faults.push(TagFault {
                span: tag.span,
                message: format!("@return on {proc}, which returns nothing"),
                hint: "drop the @return line, or declare what it returns: -> T".to_owned(),
            });
        }
        faults.sort_by_key(|fault| fault.span.start);
        faults
    }

    /// Ends tag `tag`: an `@param` or `@return` with its text, or a fault for one without
    /// its name or text, or for an unknown tag.
    fn close(&mut self, tag: Open<'_>, proc: &str) {
        let Open {
            word,
            rest,
            mut lines,
            span,
        } = tag;
        let fault = |message: String, hint: String| TagFault {
            span,
            message,
            hint,
        };
        match word {
            "param" => {
                let (name, first) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
                lines.insert(0, first.trim_start());
                match joined(&lines) {
                    Some(text) if !name.is_empty() => self.params.push(ParamTag {
                        name: name.to_owned(),
                        tag: Tag { text, span },
                    }),
                    _ => self.faults.push(fault(
                        format!("@param on {proc} needs a parameter's name and its text"),
                        "write /// @param name <what it is>".to_owned(),
                    )),
                }
            }
            "return" => {
                lines.insert(0, rest);
                match joined(&lines) {
                    Some(text) => self.returns.push(Tag { text, span }),
                    None => self.faults.push(fault(
                        format!("@return on {proc} needs its text"),
                        "write /// @return <what it gives>".to_owned(),
                    )),
                }
            }
            _ => {
                let hint = match nearest(word, &TAGS) {
                    Some(near) => format!("write @{near}"),
                    None => {
                        "a proc's /// lines take @param <name> <text> and @return <text>".to_owned()
                    }
                };
                self.faults
                    .push(fault(format!("unknown tag @{word} on {proc}"), hint));
            }
        }
    }
}

/// The description a proc's `///` lines give it: the lines before the first tag, joined with
/// line breaks, as [`ProcDoc::read`] reads them; `None` when there is no such line.
pub(crate) fn proc_description(trivia: &Trivia) -> Option<String> {
    let lines: Vec<&str> = trivia
        .doc_lines()
        .iter()
        .map(doc_text)
        .take_while(|line| tag_word(line).is_none())
        .collect();
    joined(&lines)
}

/// The tag `line` starts, as its word and the rest of the line with the blanks before it
/// dropped; `None` for a line that starts no tag.
fn tag_word(line: &str) -> Option<(&str, &str)> {
    let after = line.strip_prefix('@')?;
    let end = after
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(after.len());
    let (word, rest) = after.split_at(end);
    let ends = rest.is_empty() || rest.starts_with([' ', '\t']);
    (!word.is_empty() && ends).then(|| (word, rest.trim_start()))
}

/// `lines` joined with line breaks, without the empty lines that end them; `None` when no
/// line holds anything.
fn joined(lines: &[&str]) -> Option<String> {
    let end = lines.iter().rposition(|line| !line.is_empty())?;
    Some(lines[..=end].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    /// The doc of the proc `src` declares first.
    fn doc_of(src: &str) -> ProcDoc {
        let parsed = parse(src, crate::agent::fixture());
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let crate::ast::Item::Decl(decl) = &parsed.file.items[0] else {
            panic!("no declaration first");
        };
        ProcDoc::read(&decl.trivia, &decl.name.name)
    }

    fn messages(faults: &[TagFault]) -> Vec<(&str, &str)> {
        faults
            .iter()
            .map(|f| (f.message.as_str(), f.hint.as_str()))
            .collect()
    }

    #[test]
    fn splits_the_description_from_its_tags() {
        let doc = doc_of(
            "/// Runs one make target — 日本 ✓.\n\
             /// It says whether it passed.\n\
             ///\n\
             /// @param name The make target,\n\
             ///   such as lint or test.\n\
             /// @param dir Where to run it.\n\
             /// @return Whether it passed,\n\
             /// and what it printed.\n\
             run_check :: proc(name: str, dir: str) -> bool { true }\n",
        );
        assert_eq!(
            doc.description.as_deref(),
            Some("Runs one make target — 日本 ✓.\nIt says whether it passed."),
            "{doc:?}"
        );
        let params: Vec<(&str, &str)> = doc
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.tag.text.as_str()))
            .collect();
        assert_eq!(
            params,
            [
                ("name", "The make target,\n  such as lint or test."),
                ("dir", "Where to run it.")
            ],
            "{doc:?}"
        );
        let returns: Vec<&str> = doc.returns.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            returns,
            ["Whether it passed,\nand what it printed."],
            "{doc:?}"
        );
        assert_eq!(
            doc.faults("run_check", &["name", "dir"], true),
            [],
            "{doc:?}"
        );
    }

    #[test]
    fn a_word_after_an_at_that_is_no_tag_is_text() {
        let doc = doc_of(
            "/// @local/inbox/triage takes it.\n\
             /// @ alone, and an @email.example address.\n\
             //// @param plain comment\n\
             triage :: proc() { }\n",
        );
        assert_eq!(
            doc.description.as_deref(),
            None,
            "a //// line ends the run of /// lines: {doc:?}"
        );
        let doc = doc_of(
            "/// @local/inbox/triage takes it.\n\
             /// @ alone, and an @email.example address.\n\
             triage :: proc() { }\n",
        );
        assert_eq!(
            doc.description.as_deref(),
            Some("@local/inbox/triage takes it.\n@ alone, and an @email.example address."),
            "{doc:?}"
        );
        assert!(doc.params.is_empty() && doc.returns.is_empty(), "{doc:?}");
    }

    #[test]
    fn a_blank_line_or_crlf_reads_as_the_description_does() {
        let doc = doc_of("/// @param x Lost.\n\n/// Kept.\r\nf :: proc(x: int) { }\n");
        assert_eq!(doc.description.as_deref(), Some("Kept."), "{doc:?}");
        assert!(doc.params.is_empty(), "{doc:?}");
        let doc = doc_of("/// @return One.\r\n/// Two.\r\nf :: proc() -> int { 1 }\n");
        let returns: Vec<&str> = doc.returns.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(returns, ["One.\nTwo."], "{doc:?}");
    }

    #[test]
    fn a_procs_description_is_what_its_doc_reads() {
        for src in [
            "/// Runs one make target — 日本 ✓.\n\
             /// It says whether it passed.\n\
             ///\n\
             /// @param name The make target,\n\
             ///   such as lint or test.\n\
             /// @param dir Where to run it.\n\
             /// @return Whether it passed,\n\
             /// and what it printed.\n\
             run_check :: proc(name: str, dir: str) -> bool { true }\n",
            "/// @param x Lost.\n\n/// Kept.\r\nf :: proc(x: int) { }\n",
            "/// @return One.\r\n/// Two.\r\nf :: proc() -> int { 1 }\n",
        ] {
            let parsed = parse(src, crate::agent::fixture());
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let crate::ast::Item::Decl(decl) = &parsed.file.items[0] else {
                panic!("no declaration first");
            };
            assert_eq!(
                proc_description(&decl.trivia),
                ProcDoc::read(&decl.trivia, &decl.name.name).description,
                "{src}"
            );
        }
    }

    #[test]
    fn a_tag_without_its_text_or_an_unknown_one_is_a_fault() {
        let doc = doc_of(
            "/// Checks.\n\
             /// @param\n\
             /// @param name\n\
             /// @return\n\
             /// @returns The count.\n\
             /// @since 1.0\n\
             f :: proc(name: str) -> int { 1 }\n",
        );
        assert_eq!(
            messages(&doc.faults("f", &["name"], true)),
            [
                (
                    "@param on f needs a parameter's name and its text",
                    "write /// @param name <what it is>"
                ),
                (
                    "@param on f needs a parameter's name and its text",
                    "write /// @param name <what it is>"
                ),
                (
                    "@return on f needs its text",
                    "write /// @return <what it gives>"
                ),
                ("unknown tag @returns on f", "write @return"),
                (
                    "unknown tag @since on f",
                    "a proc's /// lines take @param <name> <text> and @return <text>"
                ),
            ]
        );
    }

    #[test]
    fn a_tag_must_fit_the_procs_signature() {
        let doc = doc_of(
            "/// Checks.\n\
             /// @param nmae The target.\n\
             /// @param name The target.\n\
             /// @param name Again.\n\
             /// @param zzz What.\n\
             /// @return One.\n\
             /// @return Two.\n\
             f :: proc(name: str, dir: str) { }\n",
        );
        assert_eq!(
            messages(&doc.faults("f", &["name", "dir"], false)),
            [
                (
                    "@param \"nmae\" names no parameter of f",
                    "did you mean \"name\"?"
                ),
                ("@param \"name\" is written twice for f", "keep one"),
                (
                    "@param \"zzz\" names no parameter of f",
                    "its parameters are name and dir"
                ),
                (
                    "@return on f, which returns nothing",
                    "drop the @return line, or declare what it returns: -> T"
                ),
                ("@return is written twice for f", "keep one"),
            ]
        );
        let doc = doc_of("/// @param x What.\nf :: proc() { }\n");
        assert_eq!(
            messages(&doc.faults("f", &[], false)),
            [(
                "@param \"x\" names no parameter of f",
                "f takes no parameters: drop the @param line"
            )]
        );
    }

    #[test]
    fn each_fault_is_at_its_tags_line() {
        let src = "/// Checks.\n/// @param zzz What.\nf :: proc(name: str) { }\n";
        let doc = doc_of(src);
        let faults = doc.faults("f", &["name"], false);
        let span = faults[0].span;
        assert_eq!(
            &src[span.start..span.end],
            "/// @param zzz What.",
            "{faults:?}"
        );
    }
}
