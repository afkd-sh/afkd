//! Shared helpers for the lexer's golden tests: a token dump and the rendered
//! diagnostics, both over the path every fixture is "read from".

// Each test binary compiles this module and uses only part of it.
#![allow(dead_code)]

use afkd_lang::{lex, Segment, SourceFile, Token, TokenKind};

/// The path fixtures render their diagnostics against.
pub(crate) const PATH: &str = "kanban/main.conf";

/// Every diagnostic `lex` raises for `src`, in the §18.1 text form, back to back.
pub(crate) fn diagnostics(src: &str) -> String {
    let file = SourceFile::new(PATH, src);
    lex(src)
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect()
}

/// One line per token, `line:col Kind lexeme`, where the lexeme is the token's span
/// cut out of `src`. A string's segments follow it, indented, and a `#{…}`'s tokens
/// are indented under it the same way.
pub(crate) fn dump(src: &str) -> String {
    let file = SourceFile::new(PATH, src);
    let lexed = lex(src);
    let mut out = String::new();
    for token in &lexed.tokens {
        dump_token(&file, token, 0, &mut out);
    }
    out
}

/// The tokens of `src` without their spans, `Newline` and `Eof` included.
pub(crate) fn kinds(src: &str) -> Vec<TokenKind> {
    lex(src).tokens.into_iter().map(|t| t.kind).collect()
}

/// The text of a string-like token whose segments are all text.
pub(crate) fn text(kind: &TokenKind) -> String {
    let (TokenKind::Str(segments) | TokenKind::Fenced(segments) | TokenKind::Shell(segments)) =
        kind
    else {
        panic!("not a string-like token: {kind:?}");
    };
    segments
        .iter()
        .map(|segment| match segment {
            Segment::Text(text) => text.as_str(),
            Segment::Interp(interp) => panic!("unexpected interpolation {interp:?}"),
        })
        .collect()
}

fn dump_token(file: &SourceFile, token: &Token, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth);
    let at = file.position(token.span.start);
    let lexeme = &file.text()[token.span.start..token.span.end];
    let (name, segments) = match &token.kind {
        TokenKind::Str(segments) => ("Str".to_string(), Some(segments)),
        TokenKind::Fenced(segments) => ("Fenced".to_string(), Some(segments)),
        TokenKind::Shell(segments) => ("Shell".to_string(), Some(segments)),
        TokenKind::Ident(name) => (format!("Ident({name})"), None),
        TokenKind::Kw(kw) => (format!("Kw({})", kw.as_str()), None),
        TokenKind::Int(value) => (format!("Int({value})"), None),
        TokenKind::Duration { value, unit } => {
            (format!("Duration({value}{})", unit.as_str()), None)
        }
        other => (format!("{other:?}"), None),
    };
    out.push_str(&format!("{pad}{}:{} {name} {lexeme:?}\n", at.line, at.col));
    for segment in segments.into_iter().flatten() {
        match segment {
            Segment::Text(text) => out.push_str(&format!("{pad}  text {text:?}\n")),
            Segment::Interp(interp) => {
                let span = &file.text()[interp.span.start..interp.span.end];
                out.push_str(&format!("{pad}  interp {span:?}\n"));
                for token in &interp.tokens {
                    dump_token(file, token, depth + 2, out);
                }
            }
        }
    }
}
