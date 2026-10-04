//! The fence scanner: the code of a doc block as tokens, read without the parser so a
//! fragment that does not parse on its own is still read. Three readers sit on it: the
//! [`frame_imports`] and [`frame_definitions`] a partial block's frame brings, and the
//! [`define_before_use`] house-style scan the manuals test runs over `llms.txt` and
//! `examples/`.

use std::collections::{BTreeMap, BTreeSet};

use crate::collection::PACKAGES;

/// One code token of a fence, as the two scanners below read it: an identifier or a
/// punctuation mark, with its 1-based line within the body and its byte column.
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

/// The punctuation marks longer than one character, longest first, so `::` is never read
/// as two `:` and `==` never as two `=`.
const MULTI_CHAR_MARKS: &[&str] = &[
    "..<", "::", ":=", "<-", "->", "==", "!=", "<=", ">=", "+=", "-=", "??", "&&", "||",
];

/// The code of `source` as tokens: what a reader meets as the language rather than as
/// text. Left out are comments (`//` to end of line, and `/* */`, nesting, across lines),
/// the contents of `"…"` strings and backtick-fenced strings, the raw rest of a `$`
/// command — a `$` line, or a `$` right after `:=`, `=` or `return` — and its `\`
/// continuations, a `#!` first line, and numbers and durations. Each `#{…}`
/// interpolation inside a string or a `$` command **is** code and is read as such, while
/// `##{` stays text (lang-v2 §2.2, §2.6, §7.11).
///
/// Identifiers are ASCII (lang-v2 §2.4), so a non-ASCII character is punctuation here and
/// never starts a name.
fn code_tokens(source: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut comment_depth = 0;
    let mut fence: Option<usize> = None;
    let mut shell_continues = false;
    for (idx, text) in source.lines().enumerate() {
        let line = idx + 1;
        if let Some(width) = fence {
            let closer = text.trim();
            if closer.len() == width && closer.bytes().all(|b| b == b'`') {
                fence = None;
            } else {
                interpolations(text, line, 0, &mut tokens);
            }
            continue;
        }
        if shell_continues || (comment_depth == 0 && text.trim_start().starts_with('$')) {
            interpolations(text, line, 0, &mut tokens);
            shell_continues = text.trim_end().ends_with('\\');
            continue;
        }
        if idx == 0 && text.starts_with("#!") {
            continue;
        }
        match code_segment(text, line, 0, &mut comment_depth, &mut tokens) {
            Some(Segment::Fence(width)) => fence = Some(width),
            Some(Segment::Shell { continues }) => shell_continues = continues,
            None => {}
        }
    }
    tokens
}

/// Where a line's code stops before its end.
enum Segment {
    /// A backtick fence opens, this many backticks wide.
    Fence(usize),
    /// A `$` command takes the rest of the line, and the next one too if it `continues`
    /// with a trailing `\`.
    Shell { continues: bool },
}

/// Tokenize one line's worth of code, `text` sitting at byte `offset` of line `line`,
/// carrying the block-comment depth across lines. Returns where the code stops early, if
/// a backtick fence or a `$` command takes the rest of the line.
fn code_segment<'a>(
    text: &'a str,
    line: usize,
    offset: usize,
    comment_depth: &mut usize,
    tokens: &mut Vec<Token<'a>>,
) -> Option<Segment> {
    let bytes = text.as_bytes();
    let first = tokens.len();
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if *comment_depth > 0 {
            if rest.starts_with("/*") {
                *comment_depth += 1;
                at += 2;
            } else if rest.starts_with("*/") {
                *comment_depth -= 1;
                at += 2;
            } else {
                at += rest.chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        if rest.starts_with("//") {
            break;
        }
        if rest.starts_with("/*") {
            *comment_depth += 1;
            at += 2;
            continue;
        }
        let c = rest.chars().next().expect("rest is not empty");
        if c == '`' {
            let width = rest.bytes().take_while(|&b| b == b'`').count();
            return Some(Segment::Fence(width));
        }
        let assigned = tokens[first..]
            .last()
            .is_some_and(|t| matches!(t.text, ":=" | "=" | "return"));
        if c == '$' && assigned {
            interpolations(rest, line, offset + at, tokens);
            let continues = rest.trim_end().ends_with('\\');
            return Some(Segment::Shell { continues });
        }
        if c == '"' {
            at += 1 + string_body(&text[at + 1..], line, offset + at + 1, tokens);
            continue;
        }
        if c.is_whitespace() {
            at += c.len_utf8();
            continue;
        }
        if c.is_ascii_alphanumeric() || c == '_' {
            let len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            // A number or a duration (`3`, `1_000`, `30s`) names nothing.
            if !bytes[at].is_ascii_digit() {
                tokens.push(Token {
                    line,
                    column: offset + at,
                    text: &rest[..len],
                });
            }
            at += len;
            continue;
        }
        let len = MULTI_CHAR_MARKS
            .iter()
            .find(|mark| rest.starts_with(**mark))
            .map_or(c.len_utf8(), |mark| mark.len());
        tokens.push(Token {
            line,
            column: offset + at,
            text: &rest[..len],
        });
        at += len;
    }
    None
}

/// Skip one `"…"` string's body — `text` starts just after its opening quote — reading
/// each `#{…}` inside it as code. Returns how many bytes the body and its closing quote
/// take; an unclosed string runs to the end of the line.
fn string_body<'a>(
    text: &'a str,
    line: usize,
    offset: usize,
    tokens: &mut Vec<Token<'a>>,
) -> usize {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => {
                interpolations(&text[..at], line, offset, tokens);
                return at + 1;
            }
            _ => at += 1,
        }
    }
    interpolations(text, line, offset, tokens);
    text.len()
}

/// Read every `#{…}` in `text` — string content or a `$` line's raw rest, at byte `offset`
/// of line `line` — as code, skipping the literal `##{`. An interpolation runs to the `}`
/// that balances its `{`.
fn interpolations<'a>(text: &'a str, line: usize, offset: usize, tokens: &mut Vec<Token<'a>>) {
    let bytes = text.as_bytes();
    let mut at = 0;
    while let Some(found) = text[at..].find("#{") {
        let open = at + found;
        if open > 0 && bytes[open - 1] == b'#' {
            at = open + 2;
            continue;
        }
        let start = open + 2;
        let mut depth = 1;
        let mut end = start;
        while end < bytes.len() {
            match bytes[end] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            end += 1;
        }
        code_segment(&text[start..end], line, offset + start, &mut 0, tokens);
        at = (end + 1).min(text.len());
    }
}

/// The index of the token that closes the bracket opened at `open`, if any.
fn closing_bracket(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "[" => depth += 1,
            "]" => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Every top-level name `tokens` declare, with the line it is first declared on: a
/// flush-left `name ::`, or a templated `name[…] ::` at any indent, since a template's
/// declarations sit inside its `for` (lang-v2 §4, §4.4).
fn declarations<'a>(tokens: &[Token<'a>]) -> BTreeMap<&'a str, usize> {
    let mut declared = BTreeMap::new();
    for (index, token) in tokens.iter().enumerate() {
        if !token.is_ident() {
            continue;
        }
        let next = tokens.get(index + 1).map(|t| t.text);
        let declares = match next {
            Some("::") => token.column == 0,
            Some("[") => closing_bracket(tokens, index + 1)
                .and_then(|close| tokens.get(close + 1))
                .is_some_and(|after| after.text == "::"),
            _ => false,
        };
        if declares {
            declared.entry(token.text).or_insert(token.line);
        }
    }
    declared
}

/// Whether the identifier at `index` is a **use** of the name it spells rather than a
/// field, a key or a parameter name that happens to share its spelling: not after a `.`
/// (a field, or a member of a namespace), not before a single `:` (a map key or a struct
/// field; `::` declares), and not before a single `=` (a named argument; `==` compares).
fn is_use(tokens: &[Token<'_>], index: usize) -> bool {
    let before = index.checked_sub(1).map(|i| tokens[i].text);
    let after = tokens.get(index + 1).map(|t| t.text);
    tokens[index].is_ident() && before != Some(".") && !matches!(after, Some(":" | "="))
}

/// The names `tokens` bind in code rather than declare: a parameter (`a: claude.Agent`), a
/// local (`r := …`) and a loop variable (`for i, v in …`). A partial block that sends to a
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
/// of the core and vendor collections, but one the block imports itself, and one whose
/// name the block declares, binds or imports something else as, which would clash with
/// it. A partial block is a fragment of a file whose imports sit above it, so it does not
/// write them; a complete block is a file, and writes its own.
pub fn frame_imports(block: &str) -> String {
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
    for package in &PACKAGES {
        let clashes = package.binds.is_some_and(|name| {
            declared.contains_key(name)
                || bound.contains(name)
                || aliases.contains(name)
                || imported.contains(name)
        });
        if !imported.contains(package.path) && !clashes {
            out.push_str(&format!("import \"{}\"\n", package.path));
        }
    }
    out
}

/// The definitions a **partial** block's frame must bring: one minimal definition per name
/// the block uses as an agent it sends to, a sandbox it enters or sets, a lane it joins or
/// resizes, or a service it starts, stops, restarts or runs — deduplicated in first-seen
/// order, and never for a name the block declares or `bound_names` binds itself.
///
/// A partial fence is explicitly a fragment — the harness already synthesizes the
/// service around a `steps` block — so the definitions that frame would have to
/// carry come with it. A **complete** fence gets none: it is a file a reader copies, so an
/// undefined name there is the fence's own bug (pinned by the manuals test's
/// `a_partial_fence_gets_frame_definitions_but_a_complete_one_does_not`). A proc is never
/// synthesized, since its signature cannot be guessed: a fence that calls one declares it.
///
/// Names come from `code_tokens`, so a prompt, a comment or a `$` line that mentions
/// `sandbox(x)` frames nothing.
pub fn frame_definitions(block: &str) -> String {
    let tokens = code_tokens(block);
    let declared = declarations(&tokens);
    let bound = bound_names(&tokens);
    let text = |index: usize| tokens.get(index).map_or("", |t| t.text);
    // A plain name: a qualified or indexed one (`shared.develop`, `hooks[name]`) is
    // defined where its package or template is.
    let plain = |index: usize| {
        tokens.get(index).is_some_and(Token::is_ident) && !matches!(text(index + 1), "." | "[")
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut out = String::new();
    for (index, token) in tokens.iter().enumerate() {
        if !token.is_ident() || text(index.wrapping_sub(1)) == "." {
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
            (name, "<-") => (name, format!("{name} :: agent(claude) {{ }}\n")),
            ("sandbox", "(") if plain(index + 2) => {
                let name = text(index + 2);
                (name, format!("{name} :: sandbox {{ network none }}\n"))
            }
            ("sandbox", name) if setting() && plain(index + 1) => {
                (name, format!("{name} :: sandbox {{ network none }}\n"))
            }
            ("queue", name) if setting() && plain(index + 1) => {
                (name, format!("{name} :: queue\n"))
            }
            ("daemon", ".") if text(index + 3) == "(" && plain(index + 4) => {
                let name = text(index + 4);
                match text(index + 2) {
                    "set_slots" | "reset_slots" => (name, format!("{name} :: queue\n")),
                    "start" | "stop" | "restart" | "run" if name != "self" => (
                        name,
                        format!(
                            "{name} :: service(manual) {{\n  on_run(run: core.Run) {{ }}\n}}\n"
                        ),
                    ),
                    _ => continue,
                }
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
#[derive(Debug, Default)]
pub struct DefineBeforeUse {
    /// One `(use line, name, declaration line)` per use of a name declared *lower* in the
    /// same body.
    pub violations: Vec<(usize, String, usize)>,
    /// How many uses resolved to a name this body declares.
    pub resolved: usize,
}

/// Scan one fence body for uses that precede their declaration. Lines are 1-based
/// **within the body**, so the caller adds the fence's own line to report a file line (a
/// body's first line is the opening fence + 1).
///
/// v2 has one declaration form (`name :: …`) and a bare word is always a name (lang-v2
/// §1.1), so a use is any `code_tokens` identifier spelling a declared name, on any line
/// but its declaration's, that `is_use` reads as one. A name the body does not declare is
/// ignored: a fence is read on its own, and a name it never shows is illustrative rather
/// than out of order.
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
                .push((token.line, token.text.to_string(), line));
        }
    }
    found
}
