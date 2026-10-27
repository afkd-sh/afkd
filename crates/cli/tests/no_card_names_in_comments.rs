//! The comment contract: **no comment in `crates/` or `tools/` names a tracker card.**
//!
//! A comment says what the code does and why, as it stands. A card id, or a pointer to
//! the card a change came from, explains the code by its history on a board the reader
//! may never see, so the comment names the behaviour instead. The rest of that rule (no
//! "used to", no acceptance-criterion tags, no "before this change") needs a reader's
//! judgement and lives in `docs/agents/00-conventions.md` § *Comments*; only the three
//! card shapes are mechanical enough for a gate:
//!
//! - the words `this` and `card` side by side, as whole words, in any case;
//! - the word `card` followed by an 8-character short link ([`is_short_link`]);
//! - a tracker's card URL, `<tracker>.com/c/` ([`tracker_url`]).
//!
//! The walk covers every file `git ls-files` lists under `crates/` and `tools/`, this one
//! included, and exempts nothing. The comment part of a line is everything from its first
//! `//` that does not follow a `:`, which covers `//`, `///` and `//!` alike while a URL in a
//! string literal (`"https://…"`) opens no comment. It is a line-level reading, not a lexer:
//! a `//` inside some other string (an afkd fixture embedded in a test) is read as a
//! comment, which is what it is in the afkd source it holds. So every input below that must
//! be a hit is built at runtime, and no line of this file spells one whole.
//!
//! A short link mixes case or carries a digit (`MuLCI5WK`), while the domain word reads as
//! prose (`card metadata`). An all-lowercase token is therefore taken for prose, and an
//! all-lowercase short link is missed, about one in a thousand
//! ([`a_domain_card_word_a_string_url_and_a_lowercase_token_are_not_hits`] pins that limit).

use std::path::Path;
use std::process::Command;

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Path prefixes the walk covers.
const SCOPE_PREFIXES: &[&str] = &["crates/", "tools/"];

/// The domain word, joined from two halves so this file never spells a shape it forbids.
fn card() -> String {
    ["ca", "rd"].concat()
}

/// The tracker's card URL stem, joined the same way; its name is also one
/// `no_moved_plugin_names` refuses outside the docs.
fn tracker_url() -> String {
    format!("{}.com/c/", ["tre", "llo"].concat())
}

/// Whether `path` (repo-relative, `/`-separated) is under the contract.
fn in_scope(path: &str) -> bool {
    SCOPE_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

/// Whether `byte` would continue a word as `\b` reads one.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `token` has a tracker short link's shape: 8 ASCII letters or digits, not all
/// of them lowercase letters.
fn is_short_link(token: &[u8]) -> bool {
    token.len() == 8
        && token.iter().all(u8::is_ascii_alphanumeric)
        && !token.iter().all(u8::is_ascii_lowercase)
}

/// The comment part of `line`: everything from its first `//` that does not follow a `:`,
/// or `None` when it has none.
fn comment_part(line: &str) -> Option<&str> {
    line.match_indices("//")
        .find(|&(at, _)| !line[..at].ends_with(':'))
        .map(|(at, _)| &line[at..])
}

/// Whether `comment` names a card in one of the three shapes. ASCII lower-casing keeps
/// every byte offset, so a match found in the lowered text reads its token's case, and its
/// word boundaries, off the original bytes.
fn names_a_card(comment: &str) -> bool {
    let lowered = comment.to_ascii_lowercase();
    let bytes = comment.as_bytes();
    let card = card();
    let whole_word_at = |at: usize, len: usize| {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at + len).copied();
        !before.is_some_and(is_word_byte) && !after.is_some_and(is_word_byte)
    };
    let after_this = |at: usize| {
        let head = lowered[..at].trim_end_matches(|c: char| c.is_ascii_whitespace());
        head.len() < at && head.ends_with("this") && whole_word_at(head.len() - 4, 4)
    };
    let short_link_after = |at: usize| {
        let rest = &bytes[at + card.len()..];
        let gap = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let token = &rest[gap..];
        let len = token.iter().take_while(|&&b| is_word_byte(b)).count();
        gap > 0 && is_short_link(&token[..len])
    };
    lowered.contains(&tracker_url())
        || lowered
            .match_indices(card.as_str())
            .filter(|&(at, _)| whole_word_at(at, card.len()))
            .any(|(at, _)| after_this(at) || short_link_after(at))
}

/// Every line of `text` whose comment part names a card, with its 1-based number and its
/// trimmed text.
fn card_names(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| comment_part(line).is_some_and(names_a_card))
        .map(|(i, line)| (i + 1, line.trim().to_string()))
        .collect()
}

#[test]
fn no_comment_in_crates_or_tools_names_a_card() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {} — the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let files: Vec<&str> = listing.split('\0').filter(|p| !p.is_empty()).collect();
    assert!(
        files.contains(&"crates/engine/src/lib.rs"),
        "`git ls-files` listed {} paths but not crates/engine/src/lib.rs — the walk is not \
         reaching the tree",
        files.len()
    );

    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for path in files.iter().filter(|path| in_scope(path)) {
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // A binary (an image, a font): no comment to name anything in.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        scanned += 1;
        for (line, found) in card_names(&text) {
            hits.push(format!("{path}:{line}: {found}"));
        }
    }
    assert!(
        scanned > 100,
        "only {scanned} files scanned — the gate is not reaching the tree"
    );
    assert!(
        hits.is_empty(),
        "comments that name a tracker card, in crates/ or tools/:\n{}\n\nName the behaviour \
         the code has, not the card it came from: a reader may never see the board \
         (docs/agents/00-conventions.md § Comments).",
        hits.join("\n")
    );
}

#[test]
fn every_shape_is_found_in_any_case_at_its_line() {
    let card = card();
    let title = card[..1].to_ascii_uppercase() + &card[1..];
    let upper = card.to_ascii_uppercase();
    let url = format!("https://{}AbCd1234/some-title", tracker_url());
    let text = format!(
        "fn clean() {{}}\n/// This {title} keeps the lane\n\n//! the {upper} MuLCI5WK \
         rule\n    // a reset ({card} yZlEvcym).\nlet n = 1; // {card} 6M9aGUpK's total\n\n// \
         日本語 — this\t{card}\n/// see {url}\n"
    );
    assert_eq!(
        card_names(&text),
        vec![
            (2, format!("/// This {title} keeps the lane")),
            (4, format!("//! the {upper} MuLCI5WK rule")),
            (5, format!("// a reset ({card} yZlEvcym).")),
            (6, format!("let n = 1; // {card} 6M9aGUpK's total")),
            (8, format!("// 日本語 — this\t{card}")),
            (9, format!("/// see {url}")),
        ]
    );
}

#[test]
fn a_domain_card_word_a_string_url_and_a_lowercase_token_are_not_hits() {
    let url = format!("let u = \"https://{}AbCd1234\";", tracker_url());
    for miss in [
        "// the config-derived card metadata",
        "// a card carries its lane",
        url.as_str(),
        "// this cards table",
        "// card abcdefgh",
        "// scorecard AbCd1234",
        "// card AbCd12345",
        "let card = this; card AbCd1234",
        "",
    ] {
        assert!(card_names(miss).is_empty(), "{miss}");
    }
}
