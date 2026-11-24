//! Writing the wants `afkd test --update` found into a file (reference §19.5): each
//! [`WantEdit`] puts what its `inspect` wrote in the `want` of the call, as a string literal,
//! and nothing else in the file changes but the lines of a statement that stands alone, which
//! `afkd fmt`'s printer lays out again.

use std::collections::HashMap;

use crate::agent::AgentDecl;
use crate::ast::{ExprKind, Item, Stmt, StmtKind};
use crate::consts::Value;
use crate::diag::Span;
use crate::lexer::lex;
use crate::package::add_examples;
use crate::parser::parse;
use crate::printer::format_stmt;
use crate::report::WantEdit;

/// Where an `inspect` call is written, as the tree of its file says.
struct Call {
    /// The statement that is the call: its span is the call's own.
    stmt: Span,
    /// Where its callee ends.
    callee_end: usize,
    /// Whether a `|>` hands it its first argument, which is written before the callee.
    piped: bool,
    /// Where the last argument written inside its parentheses ends, if it writes one.
    last_arg_end: Option<usize>,
}

/// `src` with each of `edits`, the wants of the `inspect` calls in it, written (§19.5): the
/// value of the call's `want` argument replaced by what the call wrote as a string literal, or
/// `want="…"` added after its last argument written inside the parentheses, or right after the
/// `(` when there is none, so a call `x |> inspect()` takes it too, and `(want="…")` after one
/// written with no parentheses. A call in a `///` example changes in the same way, inside the
/// comment.
///
/// When the statement that is the call stands alone on its lines, with no comment on them, its
/// lines are then replaced by what `afkd fmt` prints for it. Nothing else changes.
///
/// `agents` are the agent kinds of the load that found the edits, which the file is read with.
#[must_use]
pub fn write_wants(src: &str, edits: &[WantEdit], agents: &'static [AgentDecl]) -> String {
    let calls = calls_in(src, agents);
    let comments = lex(src).comments;
    let mut ordered: Vec<&WantEdit> = edits.iter().collect();
    // Last to first, so the offsets of the edits yet to make stay those of `src`.
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.call.start));
    ordered.dedup_by_key(|edit| edit.call);
    let mut out = src.to_owned();
    for edit in ordered {
        let literal = Value::Str(edit.text.clone()).to_string();
        let call = calls.get(&edit.call);
        let (at, replacement) = match (edit.want, call) {
            (Some(want), _) => (want, literal),
            (None, Some(call)) => match inserted(src, call, &literal) {
                Some(insertion) => insertion,
                None => continue,
            },
            (None, None) => continue,
        };
        out.replace_range(at.start..at.end, &replacement);
        let Some(call) = call else {
            continue;
        };
        if !alone(src, call.stmt, &comments) {
            continue;
        }
        let end = call.stmt.end + replacement.len() - (at.end - at.start);
        if let Some(text) = format_stmt(&out, Span::new(call.stmt.start, end), agents) {
            let line = src[..call.stmt.start].rfind('\n').map_or(0, |at| at + 1);
            out.replace_range(line..end, &text);
        }
    }
    out
}

/// What `call` takes to write `literal` as its `want`: where, and the text there. `None` for a
/// call that writes no argument for `x`, which no test holds.
fn inserted(src: &str, call: &Call, literal: &str) -> Option<(Span, String)> {
    if let Some(end) = call.last_arg_end {
        return Some((Span::new(end, end), format!(", want={literal}")));
    }
    if !call.piped {
        return None;
    }
    let after = &src[call.callee_end..];
    let open = after.find(|c: char| c != ' ' && c != '\t');
    Some(match open {
        Some(at) if after[at..].starts_with('(') => {
            let at = call.callee_end + at + 1;
            (Span::new(at, at), format!("want={literal}"))
        }
        _ => (
            Span::new(call.callee_end, call.callee_end),
            format!("(want={literal})"),
        ),
    })
}

/// Whether `stmt` starts its first line and ends its last, but for blanks, and no comment is on
/// those lines.
fn alone(src: &str, stmt: Span, comments: &[Span]) -> bool {
    let start = src[..stmt.start].rfind('\n').map_or(0, |at| at + 1);
    let end = src[stmt.end..]
        .find('\n')
        .map_or(src.len(), |at| stmt.end + at);
    let blank = |text: &str| text.chars().all(|c| matches!(c, ' ' | '\t' | '\r'));
    blank(&src[start..stmt.start])
        && blank(&src[stmt.end..end])
        && !comments
            .iter()
            .any(|comment| comment.start < end && start < comment.end)
}

/// Each call that is a statement of a test block of `src`, or of a `///` example, by its span.
fn calls_in(src: &str, agents: &'static [AgentDecl]) -> HashMap<Span, Call> {
    let mut parsed = parse(src, agents);
    add_examples(src, "", &mut parsed, agents);
    let mut calls = HashMap::new();
    let mut note = |stmt: &Stmt| {
        let StmtKind::Expr(expr) = &stmt.kind else {
            return;
        };
        let ExprKind::Call { callee, args } = &expr.kind else {
            return;
        };
        let piped = args.first().is_some_and(|arg| arg.pipe.is_some());
        calls.insert(
            expr.span,
            Call {
                stmt: stmt.span,
                callee_end: callee.span.end,
                piped,
                last_arg_end: args
                    .iter()
                    .skip(usize::from(piped))
                    .last()
                    .map(|a| a.span.end),
            },
        );
    };
    for item in &parsed.file.items {
        if let Item::Test(test) = item {
            test.body.each(&mut note);
        }
    }
    calls
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::format;

    fn agents() -> &'static [AgentDecl] {
        crate::agent::fixture()
    }

    /// An edit for the call that is `call`, the text `needle` of `src` the first time, with the
    /// value of its `want` being the text `want` of `src` when it writes one.
    fn edit(src: &str, call: &str, want: Option<&str>, text: &str) -> WantEdit {
        let start = src.find(call).expect("the call is in the source");
        let want = want.map(|want| {
            let at = start + call.find(want).expect("the want is in the call");
            Span::new(at, at + want.len())
        });
        WantEdit {
            file: "x.afk".into(),
            call: Span::new(start, start + call.len()),
            want,
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_missing_and_a_changed_want_leave_every_other_byte() {
        let src = "// kept  as   written\nreview :: proc( x:int ) {\n}\n\ntest \"t\"  {\n    items := [ \"a\",\"b\" ]  // trailing\n    inspect(items)   // no want yet\n    inspect( items , want=\"old\" )   // changed\n}\n";
        let edits = [
            edit(src, "inspect(items)", None, "[ \"a\", \"b\" ]"),
            edit(
                src,
                "inspect( items , want=\"old\" )",
                Some("\"old\""),
                "[ \"a\", \"b\" ]",
            ),
        ];
        let want = "// kept  as   written\nreview :: proc( x:int ) {\n}\n\ntest \"t\"  {\n    items := [ \"a\",\"b\" ]  // trailing\n    inspect(items, want=\"[ \\\"a\\\", \\\"b\\\" ]\")   // no want yet\n    inspect( items , want=\"[ \\\"a\\\", \\\"b\\\" ]\" )   // changed\n}\n";
        assert_eq!(write_wants(src, &edits, agents()), want);
    }

    #[test]
    fn a_statement_alone_on_its_lines_is_laid_out_as_fmt_prints_it() {
        let src = "test \"t\" {\n  names := [ \"a\" ]\n  inspect( names )\n}\n";
        let edits = [edit(src, "inspect( names )", None, "[ \"a\" ]")];
        let out = write_wants(src, &edits, agents());
        assert_eq!(
            out,
            "test \"t\" {\n  names := [ \"a\" ]\n  inspect(names, want=\"[ \\\"a\\\" ]\")\n}\n"
        );
        assert_eq!(format(&out, agents()).unwrap(), out);
    }

    #[test]
    fn a_long_snapshot_in_a_clean_file_comes_out_as_fmt_prints_it() {
        let src = "test \"t\" {\n  commit := [ \"one\" ]\n  inspect(commit, want=\"\")\n}\n";
        assert_eq!(format(src, agents()).unwrap(), src);
        let text = format!(
            "[ {} ]",
            "\"a long item of the list\", ".repeat(5) + "\"end\""
        );
        let edits = [edit(src, "inspect(commit, want=\"\")", Some("\"\""), &text)];
        let out = write_wants(src, &edits, agents());
        assert!(out.lines().count() > 4, "a long call wraps: {out}");
        assert_eq!(format(&out, agents()).unwrap(), out);
    }

    #[test]
    fn a_piped_call_takes_its_want_inside_its_parentheses() {
        let src = "test \"t\" {\n  [ 1, 2 ] |> inspect()\n  [ 3 ] |> inspect\n  [ 4 ] |> inspect(want=nil)\n}\n";
        let edits = [
            edit(src, "[ 1, 2 ] |> inspect()", None, "[ 1, 2 ]"),
            edit(src, "[ 3 ] |> inspect", None, "[ 3 ]"),
            edit(src, "[ 4 ] |> inspect(want=nil)", Some("nil"), "[ 4 ]"),
        ];
        let out = write_wants(src, &edits, agents());
        assert_eq!(
            out,
            "test \"t\" {\n  [ 1, 2 ] |> inspect(want=\"[ 1, 2 ]\")\n  [ 3 ] |> inspect(want=\"[ 3 ]\")\n  [ 4 ] |> inspect(want=\"[ 4 ]\")\n}\n"
        );
    }

    #[test]
    fn a_comment_line_example_changes_only_its_literal() {
        let src = "/// Adds.\n///\n/// ```afk test\n/// x := [ 1,2 ]\n/// inspect( x )\n/// inspect(x, want=\"old\")\n/// ```\nadd :: proc(a: int) -> int {\n  return a\n}\n";
        let edits = [
            edit(src, "inspect( x )", None, "[ 1, 2 ]"),
            edit(src, "inspect(x, want=\"old\")", Some("\"old\""), "[ 1, 2 ]"),
        ];
        let out = write_wants(src, &edits, agents());
        assert_eq!(
            out,
            "/// Adds.\n///\n/// ```afk test\n/// x := [ 1,2 ]\n/// inspect( x, want=\"[ 1, 2 ]\" )\n/// inspect(x, want=\"[ 1, 2 ]\")\n/// ```\nadd :: proc(a: int) -> int {\n  return a\n}\n"
        );
    }

    #[test]
    fn edits_for_no_call_change_nothing() {
        let src = "test \"t\" {\n}\n";
        let edits = [WantEdit {
            file: "x.afk".into(),
            call: Span::new(3, 5),
            want: None,
            text: "1".to_owned(),
        }];
        assert_eq!(write_wants(src, &edits, agents()), src);
    }
}
