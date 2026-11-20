//! The comment contract: **no comment, and no Cargo `description`, cites the design record for
//! a rule.**
//!
//! The language reference states each rule of the afk language once; the design record is the
//! history of how the language was designed (`docs_link_the_reference.rs` holds that for the
//! docs and for the messages afkd prints). A comment that names the record's section for the
//! rule the code implements sends a reader to a page whose rule may not hold, and often to the
//! wrong number, since the reference numbers its sections differently. It cites the reference
//! section that states the rule (`reference §N.M`), the glossary or `docs/configuration.md`, or
//! no page where none states it.
//!
//! The walk covers every file `git ls-files` lists that ends in `.rs` or `.afk` or is named
//! `Cargo.toml`. A comment is read as text, not as a line:
//!
//! - In a Rust or afk file, a line's comment part is [`comment_part`]'s: everything from its
//!   first `//` that does not follow a `:`. In a `Cargo.toml` it is everything from a `#` outside
//!   a `"…"` string. A Cargo `description = "…"` line is also read, on its own.
//! - Each run of consecutive lines that have a comment part is joined into one text, each line's
//!   markers (`//`, `///`, `//!`, `#`) and surrounding whitespace stripped and one space between
//!   lines, so a citation wrapped between its name and its section number is one citation. Each
//!   offset in the text maps back to its line.
//!
//! Each name of the record in a text is a hit, whatever follows it (a section, the `.md` of its
//! file's path, `'s`, a code-span backtick), unless what follows cites a decision of its ledger,
//! which stays a citation of the record: `§22` and a non-digit, `22.` and a digit, or
//! `decision ` and a digit ([`cites_a_decision`]). A hit is reported at the line where the name
//! starts.
//!
//! A test that reads the record itself, and says in a comment what it reads, names it: that line
//! is allowed by a (file, fragment) entry in [`RECORD_READS`], in its own file only, and an entry
//! that matches no line fails the test, so the list never outlives the line.
//!
//! Two limits, both on purpose:
//!
//! - A bare `§N.M` in a comment that does not name the record is not read. It means the
//!   reference's section as often as the record's, and only a reader can tell which is meant, so
//!   the docs gate rules a bare `§N` out the same way.
//! - A block comment (`/* … */`) is not read, since none in the tree cites the record. Only a
//!   line's `//` and a manifest's `#` open a comment.
//!
//! The record's name is built at runtime from two halves, so no line of this file spells it.

use std::path::Path;
use std::process::Command;

use crate::no_card_names_in_comments::comment_part;

/// The repository root.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The lines of tests that read the record's own sections and name it to say what they read, as
/// `(path, fragment of the line)`: each is allowed in its own file only, on the line where the
/// name starts, and must still be there.
const RECORD_READS: &[(&str, &str)] = &[
    // The spec gate's module doc and the doc of the chapters it holds: they say which file
    // the conformance runner reads.
    (
        "crates/lang/tests/conformance.rs",
        "the case covers; each must be a heading there",
    ),
    (
        "crates/lang/tests/conformance.rs",
        "The spec gate holds every numbered section of",
    ),
    ("crates/lang/tests/conformance.rs", "The chapters of"),
    // The docs of the heading reader the conformance cases share.
    (
        "crates/lang/tests/conformance_cases.rs",
        "One numbered heading of",
    ),
    ("crates/lang/tests/conformance_cases.rs", "has headings for"),
    // The tests that read one section's example off the record.
    ("crates/lang/tests/naming.rs", "as a load reports it"),
    ("crates/lang/tests/diag.rs", "and the JSON form read back"),
    // `config_manuals.rs`: the reserved-words comparison, the tools comparison, the page
    // walk that skips the record, the bare-fence scan and the allow list of lines that
    // write `string` as a type.
    (
        "crates/cli/tests/config_manuals.rs",
        "names, and lists `field` exactly when the spec does",
    ),
    (
        "crates/cli/tests/config_manuals.rs",
        "says the bound and the way to take MCP tools away",
    ),
    (
        "crates/cli/tests/config_manuals.rs",
        "spec keep the history they describe",
    ),
    (
        "crates/cli/tests/config_manuals.rs",
        "bare fences and a file no fence test",
    ),
    (
        "crates/cli/tests/config_manuals.rs",
        "A fragment, not a line number",
    ),
];

/// The record's short name, joined from two halves so this file never spells it.
fn record() -> String {
    ["lang", "-v2"].concat()
}

/// How a file's comments are written.
#[derive(Clone, Copy)]
enum Kind {
    /// A `.rs` or `.afk` file: `//`, `///` and `//!`.
    Slashes,
    /// A `Cargo.toml`: `#`, and a `description` string.
    Manifest,
}

/// How the comments of the file at `path` are written, or `None` when the walk does not read it.
fn kind_of(path: &str) -> Option<Kind> {
    let path = Path::new(path);
    if path.file_name().is_some_and(|name| name == "Cargo.toml") {
        Some(Kind::Manifest)
    } else if path
        .extension()
        .is_some_and(|ext| ext == "rs" || ext == "afk")
    {
        Some(Kind::Slashes)
    } else {
        None
    }
}

/// The comment part of a `Cargo.toml` line: everything from its first `#` outside a `"…"`
/// string, or `None` when it has none.
fn manifest_comment(line: &str) -> Option<&str> {
    let mut in_string = false;
    let mut escaped = false;
    for (at, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '#' if !in_string => return Some(&line[at..]),
            _ => {}
        }
    }
    None
}

/// The text of `line`'s comment, markers and surrounding whitespace stripped, or `None` when
/// the line has no comment part.
fn comment_text(kind: Kind, line: &str) -> Option<&str> {
    match kind {
        Kind::Slashes => comment_part(line).map(|comment| {
            let comment = comment.trim_start_matches('/');
            comment.strip_prefix('!').unwrap_or(comment).trim()
        }),
        Kind::Manifest => {
            manifest_comment(line).map(|comment| comment.trim_start_matches('#').trim())
        }
    }
}

/// The string of a `description = "…"` line of a manifest, or `None` when `line` is no such
/// line.
fn description(line: &str) -> Option<&str> {
    let value = line
        .trim_start()
        .strip_prefix("description")?
        .trim_start()
        .strip_prefix('=')?
        .trim_start()
        .strip_prefix('"')?;
    Some(value.rsplit_once('"').map_or(value, |(string, _)| string))
}

/// One text to read: the joined comment lines of a run, or one description.
#[derive(Default)]
struct Text {
    /// The text itself.
    body: String,
    /// Where each line's part starts in `body`, with that line's 0-based index.
    starts: Vec<(usize, usize)>,
}

impl Text {
    /// Adds the line at `index` to the text, one space after the lines already in it.
    fn push(&mut self, index: usize, part: &str) {
        if !self.starts.is_empty() {
            self.body.push(' ');
        }
        self.starts.push((self.body.len(), index));
        self.body.push_str(part);
    }

    /// The 0-based index of the line that holds the byte at `offset` of the text.
    fn line_at(&self, offset: usize) -> usize {
        self.starts
            .iter()
            .take_while(|&&(start, _)| start <= offset)
            .last()
            .map_or(0, |&(_, index)| index)
    }
}

/// Every text of `source`, a file written as `kind`: each run of consecutive lines that have a
/// comment part, joined, and each manifest description on its own.
fn texts(kind: Kind, source: &str) -> Vec<Text> {
    let mut texts = Vec::new();
    let mut run = Text::default();
    for (index, line) in source.lines().enumerate() {
        match comment_text(kind, line) {
            Some(part) => run.push(index, part),
            None if !run.starts.is_empty() => texts.push(std::mem::take(&mut run)),
            None => {}
        }
        if let (Kind::Manifest, Some(string)) = (kind, description(line)) {
            let mut one = Text::default();
            one.push(index, string);
            texts.push(one);
        }
    }
    if !run.starts.is_empty() {
        texts.push(run);
    }
    texts
}

/// Whether `after`, the text that follows the record's name, cites a decision of its ledger:
/// after an optional `.md`, `'s` or backtick and whitespace, `§22` and a non-digit, `22.` and a
/// digit, or `decision ` and a digit.
fn cites_a_decision(after: &str) -> bool {
    let after = after
        .strip_prefix(".md")
        .or_else(|| after.strip_prefix("'s"))
        .or_else(|| after.strip_prefix('`'))
        .unwrap_or(after)
        .trim_start();
    let starts_with_digit = |rest: &str| rest.starts_with(|c: char| c.is_ascii_digit());
    after
        .strip_prefix("§22")
        .is_some_and(|rest| !starts_with_digit(rest))
        || after.strip_prefix("22.").is_some_and(starts_with_digit)
        || after
            .strip_prefix("decision ")
            .is_some_and(starts_with_digit)
}

/// Every line of `source`, the file at `path`, where a comment cites the record for anything
/// but a decision of its ledger, with its 1-based number and its trimmed text.
fn record_citations(path: &str, source: &str) -> Vec<(usize, String)> {
    let Some(kind) = kind_of(path) else {
        return Vec::new();
    };
    let name = record();
    let lines: Vec<&str> = source.lines().collect();
    let mut found: Vec<usize> = texts(kind, source)
        .iter()
        .flat_map(|text| {
            text.body
                .match_indices(&name)
                .filter(|&(at, _)| !cites_a_decision(&text.body[at + name.len()..]))
                .map(|(at, _)| text.line_at(at))
                .collect::<Vec<_>>()
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found
        .into_iter()
        .map(|index| (index + 1, lines[index].trim().to_owned()))
        .collect()
}

/// The citations in `files`, each `(path, source)`, that no entry of `reads` allows, as
/// `path:line: text`, and the entries of `reads` that no citation matched, as `path: fragment`.
fn refused(files: &[(&str, &str)], reads: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let mut seen = vec![false; reads.len()];
    let mut hits = Vec::new();
    for &(path, source) in files {
        for (line, found) in record_citations(path, source) {
            let allowed = reads
                .iter()
                .position(|&(file, fragment)| file == path && found.contains(fragment));
            match allowed {
                Some(i) => seen[i] = true,
                None => hits.push(format!("{path}:{line}: {found}")),
            }
        }
    }
    let unseen = reads
        .iter()
        .zip(&seen)
        .filter(|(_, seen)| !**seen)
        .map(|((path, fragment), _)| format!("{path}: {fragment}"))
        .collect();
    (hits, unseen)
}

#[test]
fn no_comment_cites_the_design_record_for_a_rule() {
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

    let mut sources = Vec::new();
    for path in files.iter().filter(|path| kind_of(path).is_some()) {
        match std::fs::read_to_string(root.join(path)) {
            Ok(source) => sources.push((*path, source)),
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("cannot read {path}: {e}"),
        }
    }
    assert!(
        sources.len() > 100,
        "only {} files scanned — the gate is not reaching the tree",
        sources.len()
    );
    let borrowed: Vec<(&str, &str)> = sources
        .iter()
        .map(|(path, source)| (*path, source.as_str()))
        .collect();
    let (hits, unseen) = refused(&borrowed, RECORD_READS);
    assert!(
        hits.is_empty(),
        "{} comments cite the design record, which is history, for a rule:\n{}\n\nCite the \
         section of the language reference that states the rule, as `reference §N.M` \
         (docs/language/reference.md), or the glossary or docs/configuration.md, or name what \
         the code does and cite nothing (docs/agents/10-code.md § Comments).",
        hits.len(),
        hits.join("\n")
    );
    assert!(
        unseen.is_empty(),
        "lines allowed to name the design record are no longer there; drop them from \
         RECORD_READS:\n{}",
        unseen.join("\n")
    );
}

#[test]
fn a_citation_wrapped_between_its_name_and_its_section_is_one_hit_at_its_first_line() {
    let name = record();
    let source = format!(
        "/// An alias ({name}\n/// §12.6) of a type.\ntype A = u8;\n\n/// Another\nfn f() {{}}\n"
    );
    assert_eq!(
        record_citations("crates/x/src/lib.rs", &source),
        vec![(1, format!("/// An alias ({name}"))]
    );
}

#[test]
fn a_whole_record_path_is_a_hit_in_a_module_doc_a_manifest_comment_and_a_description() {
    let name = record();
    let doc = format!("//! The afk language (`docs/{name}.md`, ADR-0083)\n");
    assert_eq!(
        record_citations("crates/x/src/lib.rs", &doc),
        vec![(1, doc.trim().to_owned())]
    );
    let comment =
        format!("members = [\n    \"crates/x\", # the afk language (docs/{name}.md)\n]\n");
    assert_eq!(
        record_citations("Cargo.toml", &comment),
        vec![(
            2,
            format!("\"crates/x\", # the afk language (docs/{name}.md)")
        )]
    );
    let description = format!("[package]\ndescription = \"The afk language (docs/{name}.md)\"\n");
    assert_eq!(
        record_citations("crates/x/Cargo.toml", &description),
        vec![(
            2,
            format!("description = \"The afk language (docs/{name}.md)\"")
        )]
    );
    let possessive = format!("// the {name}'s rule\n// the `{name}` page\n");
    assert_eq!(record_citations("crates/x.rs", &possessive).len(), 2);
}

#[test]
fn a_decision_of_the_ledger_is_not_a_hit_but_a_section_with_a_decision_is() {
    let name = record();
    for miss in [
        format!("// the text type ({name} §22.109)"),
        format!("// the text type ({name} 22.68)"),
        format!("// a rule ({name}\n// §22.5)"),
        format!("// a rule ({name}\n// decision 7)"),
        format!("// a rule ({name} decision 232)"),
        format!("// a rule ({name}.md §22.5)"),
        format!("// a rule ({name}'s decision 3)"),
        format!("// a rule (`{name}` §22)"),
    ] {
        assert_eq!(record_citations("crates/x.rs", &miss), vec![], "{miss}");
    }
    for hit in [
        format!("// a rule ({name} §2.1, decision 232)"),
        format!("// a rule ({name} §223.1)"),
        format!("// a rule ({name} 22)"),
        format!("// a rule ({name} decision)"),
        format!("// a rule ({name} §12.6)"),
        format!("// a rule ({name}\n// §2.1)"),
    ] {
        assert_eq!(record_citations("crates/x.rs", &hit).len(), 1, "{hit}");
    }
}

#[test]
fn a_string_with_no_comment_in_it_is_not_a_hit() {
    let name = record();
    let row = format!("let row = \"{name} §9.8: tools\";\n");
    assert_eq!(record_citations("crates/x.rs", &row), vec![]);
    let manifest = format!("name = \"{name}\"\nkeywords = [\"a # {name}\"]\n");
    assert_eq!(record_citations("Cargo.toml", &manifest), vec![]);
    let other = format!("// {name} §2.1\n");
    assert_eq!(record_citations("README.md", &other), vec![]);
}

#[test]
fn an_allow_list_entry_exempts_only_its_own_files_line_and_is_reported_when_unseen() {
    let name = record();
    let read = format!("//! Reads {name} §2.5 and compares it.\n");
    let other = format!("//! Cites {name} §2.5 for a rule.\n");
    let reads = [("crates/a.rs", "Reads ")];
    let (hits, unseen) = refused(&[("crates/a.rs", &read), ("crates/b.rs", &read)], &reads);
    assert_eq!(hits, vec![format!("crates/b.rs:1: {}", read.trim())]);
    assert_eq!(unseen, Vec::<String>::new());
    let (hits, _) = refused(&[("crates/a.rs", &format!("{read}{other}"))], &reads);
    assert_eq!(hits, vec![format!("crates/a.rs:2: {}", other.trim())]);
    let (hits, unseen) = refused(&[("crates/a.rs", "// nothing here\n")], &reads);
    assert_eq!(hits, Vec::<String>::new());
    assert_eq!(unseen, vec!["crates/a.rs: Reads ".to_owned()]);
}
