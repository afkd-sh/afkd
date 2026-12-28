//! The fence scanner: the code of a doc block as tokens, read without the parser so a
//! fragment that does not parse on its own is still read. Three readers sit on it: the
//! [`frame_imports`] and [`frame_definitions`] a partial block's frame brings, and the
//! `define_before_use` house-style scan the manuals test runs over `llms.txt` and
//! `examples/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::agent::AgentDecl;
use crate::collection;
use crate::diag::SourceFile;
use crate::lexer::{self, lex, Segment, TokenKind};
use crate::resolve::{is_reserved_word, UNCONFINED};
use crate::schema::INSTANCES_FORMS;
use crate::stdlib;

/// One code token of a fence, as the two scanners below read it: an identifier or a
/// punctuation mark, with its 1-based line within the body and its 0-based column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Token<'a> {
    line: usize,
    column: usize,
    text: &'a str,
}

impl Token<'_> {
    fn is_ident(&self) -> bool {
        self.text
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
    }
}

/// The code of `source` as tokens, as [`lex`] reads it: what a reader meets as the
/// language rather than as text. Left out are comments, a `#!` first line, the text of an
/// interpolated `"…"` string, of backtick-fenced strings and of `$` commands, numbers and
/// durations, and what does not lex. Each `#{…}` interpolation inside a string or a `$`
/// command **is** code and is read as such (reference §1.2, §1.8, §4.10). A `"…"` string with
/// no interpolation is one token, its quotes included, which no reader takes for a name: it is
/// how a daemon call names a service or a lane.
fn code_tokens(source: &str) -> Vec<Token<'_>> {
    let file = SourceFile::new("", source);
    let mut tokens = Vec::new();
    push_code(source, &file, &lex(source).tokens, &mut tokens);
    tokens
}

/// Appends the code among `lexed`, `source`'s tokens, to `tokens`, reading into every
/// `#{…}` of a string or a `$` command.
fn push_code<'a>(
    source: &'a str,
    file: &SourceFile,
    lexed: &[lexer::Token],
    tokens: &mut Vec<Token<'a>>,
) {
    for token in lexed {
        match &token.kind {
            TokenKind::Str(segments)
                if segments
                    .iter()
                    .all(|segment| matches!(segment, Segment::Text(_))) =>
            {
                let at = file.position(token.span.start);
                tokens.push(Token {
                    line: at.line,
                    column: at.col - 1,
                    text: &source[token.span.start..token.span.end],
                });
            }
            TokenKind::Str(segments) | TokenKind::Fenced(segments) | TokenKind::Shell(segments) => {
                for segment in segments {
                    if let Segment::Interp(interp) = segment {
                        push_code(source, file, &interp.tokens, tokens);
                    }
                }
            }
            // A number or a duration names nothing.
            TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Duration { .. }
            | TokenKind::Newline
            | TokenKind::Invalid
            | TokenKind::Eof => {}
            _ => {
                let at = file.position(token.span.start);
                tokens.push(Token {
                    line: at.line,
                    column: at.col - 1,
                    text: &source[token.span.start..token.span.end],
                });
            }
        }
    }
}

/// Every top-level name `tokens` declare, with the line it is first declared on: a
/// flush-left `name ::` (reference §5), or a proc's `name[A, B] ::` with its type parameters
/// (§6.7).
fn declarations<'a>(tokens: &[Token<'a>]) -> BTreeMap<&'a str, usize> {
    let mut declared = BTreeMap::new();
    for (index, token) in tokens.iter().enumerate() {
        if !token.is_ident() || token.column != 0 {
            continue;
        }
        let mut next = index + 1;
        if tokens.get(next).map(|t| t.text) == Some("[") {
            // Step over the type parameters, names and commas, to the closing bracket.
            next += 1 + tokens[next + 1..]
                .iter()
                .take_while(|t| t.is_ident() || t.text == ",")
                .count();
            if tokens.get(next).map(|t| t.text) != Some("]") {
                continue;
            }
            next += 1;
        }
        if tokens.get(next).map(|t| t.text) == Some("::") {
            declared.entry(token.text).or_insert(token.line);
        }
    }
    declared
}

/// Whether the identifier at `index` is a **use** of the name it spells rather than a
/// field, a key or a parameter name that happens to share its spelling: not after a `.`
/// (a field, or a member of a namespace), not before a single `:` (a map key or a struct
/// field; `::` declares), and not before a single `=` (a named argument; `==` compares).
#[cfg(any(test, feature = "testutil"))]
fn is_use(tokens: &[Token<'_>], index: usize) -> bool {
    let before = index.checked_sub(1).map(|i| tokens[i].text);
    let after = tokens.get(index + 1).map(|t| t.text);
    tokens[index].is_ident() && before != Some(".") && !matches!(after, Some(":" | "="))
}

/// The names `tokens` bind in code rather than declare: a parameter (`a: claude.Agent`), a
/// local (`r := …`) and a loop variable (`for i, v in …`). A partial block that calls a
/// parameter has an agent already, and one the frame declared too would clash with it.
fn bound_names<'a>(tokens: &[Token<'a>]) -> BTreeSet<&'a str> {
    let mut bound = BTreeSet::new();
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map(|t| t.text);
        if token.is_ident() && matches!(next, Some(":" | ":=")) {
            bound.insert(token.text);
        }
        if token.text == "for" {
            bound.extend(
                tokens[index + 1..]
                    .iter()
                    .take_while(|t| t.text != "in")
                    .filter(|t| t.is_ident())
                    .map(|t| t.text),
            );
        }
    }
    bound
}

/// The std imports a **partial** block's frame brings, one line each: every std package,
/// `afkd` and the collections', the agent packages of `agents` among them, but one the block
/// imports itself, and one whose name the block declares, binds or imports something else
/// as, which would clash with it. A partial block is a fragment of a file whose imports sit
/// above it, so it does not write them; a complete block is a file, and writes its own.
#[must_use]
pub fn frame_imports(block: &str, agents: &'static [AgentDecl]) -> String {
    let tokens = code_tokens(block);
    let declared = declarations(&tokens);
    let bound = bound_names(&tokens);
    let mut imported: BTreeSet<&str> = BTreeSet::new();
    let mut aliases: BTreeSet<&str> = BTreeSet::new();
    for line in block.lines() {
        let Some(rest) = line.trim_start().strip_prefix("import ") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(path) =
            rest.strip_prefix('"')
                .and_then(|r| r.split_once('"'))
                .map(|(path, after)| {
                    if let Some(alias) = after.trim().strip_prefix("as ") {
                        aliases.insert(alias.trim());
                    }
                    path
                })
        else {
            continue;
        };
        imported.insert(path.rsplit('/').next().unwrap_or(path));
        imported.insert(path);
    }
    let mut out = String::new();
    for package in collection::all(agents) {
        let name = package.binds();
        let clashes = declared.contains_key(name)
            || bound.contains(name)
            || aliases.contains(name)
            || imported.contains(name);
        if !imported.contains(package.path()) && !clashes {
            let _ = writeln!(out, "import \"{}\"", package.path());
        }
    }
    out
}

/// The definitions a **partial** block's frame must bring: one minimal definition per name
/// the block asks as an agent (`ask critic(…)`), a jail it enters or sets, a lane it joins,
/// or a lane it resizes or a service it starts, stops, restarts or runs by a literal name,
/// the base of a copy's (`"develop.1"`) — deduplicated in first-seen order, and never for
/// a name the block declares or `bound_names` binds itself.
///
/// A partial fence is explicitly a fragment — the harness already synthesizes the
/// service around a `steps` block — so the definitions that frame would have to
/// carry come with it. A **complete** fence gets none: it is a file a reader copies, so an
/// undefined name there is the fence's own bug (pinned by the manuals test's
/// `a_partial_fence_gets_frame_definitions_but_a_complete_one_does_not`). A proc is never
/// synthesized, since its signature cannot be guessed: a fence that calls one declares it,
/// so a plain name with `ask` before it and `(` after it is an agent, of the first kind
/// `agents` declares, and is left undefined when it declares none; a plain name called
/// without `ask` is a proc's, or an error the fence shows, and frames nothing.
/// An `n` or `on` called on an `instances` line is a form, `n(3)` or `on({"*": n(1)})`, and
/// frames nothing.
///
/// Names come from `code_tokens`, so a prompt, a comment or a `$` line that mentions
/// `jailed x` frames nothing, and neither does the built-in jail `unconfined`.
#[must_use]
pub fn frame_definitions(block: &str, agents: &[AgentDecl]) -> String {
    let tokens = code_tokens(block);
    let declared = declarations(&tokens);
    let bound = bound_names(&tokens);
    let text = |index: usize| tokens.get(index).map_or("", |t| t.text);
    // A plain name: a qualified one (`shared.develop`) is defined where its package is,
    // and an indexed one (`SITES[name]`) reads a map.
    let plain = |index: usize| {
        tokens.get(index).is_some_and(Token::is_ident) && !matches!(text(index + 1), "." | "[")
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut out = String::new();
    for (index, token) in tokens.iter().enumerate() {
        if !token.is_ident() || text(index.wrapping_sub(1)) == "." {
            continue;
        }
        // An `n`, `each` or `on` called on an `instances` line is a form, `n(3)`,
        // `each(["a"])` or `on({"*": n(1)})`, not an agent call.
        let in_instances = INSTANCES_FORMS.contains(&token.text)
            && text(index + 1) == "("
            && tokens[..index]
                .iter()
                .rev()
                .take_while(|t| t.line == token.line)
                .any(|t| t.text == "instances");
        if in_instances {
            continue;
        }
        // A setting line is its key and one name, alone on the line.
        let setting = || {
            index
                .checked_sub(1)
                .is_none_or(|i| tokens[i].line < token.line)
                && tokens.get(index + 1).is_some_and(|t| t.line == token.line)
                && tokens.get(index + 2).is_none_or(|t| t.line > token.line)
        };
        let (name, definition) = match (token.text, text(index + 1)) {
            // The built-in jail is no definition's to bring: defining it is an error.
            ("jailed" | "jail", UNCONFINED) => continue,
            ("jailed", name) if plain(index + 1) => {
                (name, format!("{name} :: jail {{ network [] }}\n"))
            }
            ("jail", name) if setting() && plain(index + 1) => {
                (name, format!("{name} :: jail {{ network [] }}\n"))
            }
            ("queue" | "unqueue", "(") if plain(index + 2) => {
                let name = text(index + 2);
                (name, format!("{name} :: queue\n"))
            }
            ("queue", name) if setting() && plain(index + 1) => {
                (name, format!("{name} :: queue\n"))
            }
            ("afkd", ".") if text(index + 3) == "(" => {
                let Some(literal) = text(index + 4)
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                else {
                    continue;
                };
                // A qualified name is defined where its package is.
                let named = |name: &str| lexer::is_identifier(name);
                match text(index + 2) {
                    "get_capacity" | "set_capacity" | "reset_capacity" if named(literal) => {
                        (literal, format!("{literal} :: queue\n"))
                    }
                    "start" | "stop" | "restart" | "run" => {
                        let name = match literal.rsplit_once('.') {
                            Some((base, copy))
                                if !copy.is_empty() && copy.bytes().all(|b| b.is_ascii_digit()) =>
                            {
                                base
                            }
                            _ => literal,
                        };
                        if !named(name) {
                            continue;
                        }
                        (
                            name,
                            format!(
                                "{name} :: service(manual) {{\n  on_run proc(_run) {{ }}\n}}\n"
                            ),
                        )
                    }
                    _ => continue,
                }
            }
            // An agent is asked (§7.3), so a name with `ask` before it and `(` after it is
            // one; any other name called is a proc's, which a fence declares. An agent is
            // `lower_snake`, so a name written as a type's before its `(` is an enum member
            // that carries values, `Failed(str, int)`, not a call.
            (name, "(")
                if text(index.wrapping_sub(1)) == "ask"
                    && name != "queue"
                    && !name.starts_with(|c: char| c.is_ascii_uppercase())
                    && !is_reserved_word(name)
                    && stdlib::lookup(None, name).is_none() =>
            {
                let Some(decl) = agents.first() else {
                    continue;
                };
                (name, format!("{name} :: agent({})\n", decl.kind))
            }
            _ => continue,
        };
        if !declared.contains_key(name) && !bound.contains(name) && !seen.contains(&name) {
            seen.push(name);
            out.push_str(&definition);
        }
    }
    out
}

/// What [`define_before_use`] found in one fence body.
#[cfg(any(test, feature = "testutil"))]
#[derive(Debug, Default)]
pub struct DefineBeforeUse {
    /// One `(use line, name, declaration line)` per use of a name declared *lower* in the
    /// same body.
    pub violations: Vec<(usize, String, usize)>,
    /// How many uses resolved to a name this body declares.
    pub resolved: usize,
}

/// Scans one fence body for uses that precede their declaration. Lines are 1-based
/// **within the body**, so the caller adds the fence's own line to report a file line (a
/// body's first line is the opening fence + 1).
///
/// The language has one declaration form (`name :: …`) and a bare word is always a name (reference
/// §1.4), so a use is any `code_tokens` identifier spelling a declared name, on any line
/// but its declaration's, that `is_use` reads as one. A name the body does not declare is
/// ignored: a fence is read on its own, and a name it never shows is illustrative rather
/// than out of order.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn define_before_use(source: &str) -> DefineBeforeUse {
    let tokens = code_tokens(source);
    let declared = declarations(&tokens);
    let mut found = DefineBeforeUse::default();
    for (index, token) in tokens.iter().enumerate() {
        let Some(&line) = declared.get(token.text) else {
            continue;
        };
        if token.line == line || !is_use(&tokens, index) {
            continue;
        }
        found.resolved += 1;
        if line > token.line {
            found
                .violations
                .push((token.line, token.text.to_owned(), line));
        }
    }
    found
}
