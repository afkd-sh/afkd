//! The vocabulary contract: **the text a user reads spells none of the words the language
//! retired.**
//!
//! `docs/glossary.md` keeps one word per concept and retires the old spelling of
//! each: a run is not a "fire", a proc is not a `workflow`, a service's lifecycle slots
//! are `on_start` and `on_stop`, not `init { }` and `cleanup { }` bodies, a package
//! is joined by `import`, not `include "…"`, and a lane's size is its capacity, not its
//! parallelism. Nothing else stops the old words drifting
//! back, so this gate reads every surface a user reads:
//!
//! - the **published manual**: the pages [`PAGES`] lists, `llms.txt`, the root
//!   `README.md` and `CONTRIBUTING.md`, the examples' own Markdown, and the spec outside
//!   the sections that name the retired words on purpose ([`SPEC_EXEMPT_SECTIONS`]).
//!   Prose and code examples alike: a fenced example is copied into configs;
//! - every **`.afk` file**, its comments included;
//! - the **CLI's help and error text**: the string literals under `crates/*/src`, less
//!   the test code ([`rust_text`]).
//!
//! What is out of scope for the retired words, and why:
//!
//! - **Rust identifiers and comments.** Renaming the runtime model (a `Workflow` node
//!   kind, the plugin protocol's `fire` field) is a change of its own, so a literal that
//!   is one snake-case identifier, a wire or kind name, is not text either.
//! - **History**: `docs/adr/` and the internal `docs/` notes.
//! - **A table's `Retires` column** (the glossary's), which names the retired
//!   words on purpose. The rest of its row is read.
//! - **Words the glossary retires that still mean something else.** `namespace` had no
//!   old keyword and today names the std namespace, a pid namespace or a plugin's. `thread`
//!   is an OS thread, a plugin's wire field or a comment thread, and its old spelling
//!   `@{run:thread}` is still the runtime's session-key template. `stamp` was never an
//!   old spelling; today it is a time stamp. Bare `init` and `cleanup` ([`SLOT_WORDS`])
//!   are refused only where neither has another sense, the crates' literals and
//!   `docs/cli.md`: elsewhere the reference's grammar names a field initializer `init`
//!   and a config runs `./scripts/cleanup.sh`, so there only their old code shape
//!   ([`OLD_FORMS`]) is gated.
//!
//! The match is a case-insensitive **whole word**, as `\b` reads one: a word joined to
//! a hyphen or a dot counts (`force-fire`), one inside a longer identifier does not
//! (`misfire`, `workflow_id`). This file is test code, outside every surface it reads,
//! and the DSL sweep exempts it by name, so it spells the words it forbids.
//!
//! One retired mark is gated apart: no `.afk` file writes the send arrow `<-`, which an
//! agent's call replaced (§3.7), in its code, strings or comments, but for the lines of
//! the one case that pins the arrow's error ([`ARROW_CASE`]).
//!
//! So is the compound assignment: no `.afk` file and no fenced example of the spec or the
//! language pages writes `+=`, `-=` or any other operator before `=`, which `x = x + v`,
//! `list.push(mut xs, item)` and `list.concat(a, b)` replaced (§4.4). It is read as the
//! lexer reads it, so one in a comment or a string is no code, but for the lines of a case
//! whose marker, or the `error-next:` marker above it, expects the error
//! ([`compound_assignments`]).
//!
//! So is the parenthesized return list: no `.afk` file and no fenced example of the spec or
//! the language pages writes `-> (A, B)`, which a bare `-> A, B` replaced (§6.1). A line is
//! exempt as for the compound assignment, where its marker expects the refusal
//! ([`parenthesized_return_lists`]).
//!
//! So is the dotted result member: no manual page and no `.afk` file writes `.Ok(` or `.Err(`
//! where a `.` starts an operand, which a result's members written bare, `Ok(…)` and `Err(…)`,
//! replaced (§2.13), the dotted form being removed with nothing left to remember it.
//!
//! So is the retired std package: no manual page and no `.afk` file writes `strconv`,
//! whose parses are `int.from_str` and `float.from_str` (§14.9), but for the cases that pin
//! its errors ([`GONE_PACKAGE_CASES`]) and the manual's lines that quote them
//! ([`GONE_PACKAGE_LINES`]).
//!
//! So are the retired tool settings: no manual page and no `.afk` file writes
//! `allowed_tools`, `disallowed_tools` or a `tools=` list of strings, whose lists an agent's
//! `allow` and `deny` took over (§7.2), since `tools` takes procs (§7.6), but for the case
//! that pins their errors ([`GONE_TOOL_CASE`]), the manual's lines that quote them and the
//! case of a plugin kind's own setting `tools` ([`GONE_TOOL_LINES`]).
//!
//! So is the `~` at a call: no manual page and no `.afk` file passes an argument as
//! `~name=value` or `~name`, which `name=value` replaced, the `~` staying the signature's
//! (§3.7), in its code or, in a config, its comments, but for the lines that quote the error
//! it is: the lines of the cases that pin it ([`TILDE_ARGUMENT_CASES`]) where their marker
//! expects it, their comment lines, and a page's lines that name it.
//!
//! So are the capitalised container types: no manual page, no `.afk` file and no plugin
//! manifest writes `List[`, `Map[` or `Result[`, which `list[T]`, `map[K, V]` and
//! `result[T, E]` replaced (§2.1), but for the lines of the one case that pins their errors
//! ([`CONTAINER_WORD_CASE`]) and the lines that quote the manifest refusal
//! ([`CONTAINER_WORD_ALLOWED`]).
//!
//! So is a map type without its key: no manual page, no `.afk` file and no plugin manifest
//! writes `map[V]` with one type, since a map's type names its key and its value, `map[K, V]`
//! (§2.1), but for the lines that quote its error and the refused manifest's line
//! ([`ONE_TYPE_MAP_ALLOWED`]).
//!
//! So are the old reads of a failure: no manual page and no `.afk` file reads a call's
//! failure off `nil` or `.error`, which its result's `Err`, read with `match` or `ok(…) ??`,
//! replaced (§2.13). That is an `.error` read off anything but a base named for an outcome,
//! which keeps its `error`, and a nil comparison of a call that gives a result now
//! ([`RESULT_CALLS`] and a plugin's actions) or of a local bound from one, but for a case's
//! lines whose marker expects the read's error and the manual's lines that name it
//! ([`FAILURE_READ_LINES`]).
//!
//! So is the name DSL, more widely: afk is a language, and no tracked file calls it a DSL,
//! comments and Rust code included, outside the historical record ([`DSL_EXEMPT`]). A word
//! inside a longer identifier is not the word, as above.
//!
//! So is a version of the language: the language is called 1, and what came before it is
//! the language before 1, so no page, `.afk` file or Rust comment, and no string literal
//! outside test code, writes `v1` or `v2` as a word of its own ([`version_words`]), outside
//! the historical record ([`VERSION_EXEMPT`]). A version of something else (`cgroup v2`),
//! and a name that holds one (`load_v2`, `api/v2/latest`, a quoted `"v2"`), is not the word.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use afkd_lang::{lex, TokenKind};

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The retired words, each matched whole (lower-case here; the match ignores case).
const RETIRED_WORDS: &[&str] = &[
    "fire",         // §1.4 run (noun, verb): "fire" as a noun or a verb
    "fires",        // the same
    "fired",        // the same
    "firing",       // the same
    "workflow",     // §1.4 proc: workflow
    "workflows",    // the same
    "run_workflow", // §1.4 proc: the old step that ran one
    "afkd_trigger", // §1.4 run (verb): the old step that ran another service
    "parallelism",  // §1.4 lane, capacity: a lane's size
];

/// The old code shapes of words that still mean something else, each matched with a
/// word boundary before it. Each ends in `"` or `{`, so none needs a boundary after.
const OLD_FORMS: &[&str] = &[
    "include \"", // §1.4 package: the old include statement
    "init {",     // §1.4 on_start: the old init body
    "cleanup {",  // §1.4 on_stop: the old cleanup body
];

/// The lifecycle slots §1.4 renamed (`on_start`, `on_stop`), matched whole only on the
/// surfaces [`bare_slots`] names, where neither word has another sense.
const SLOT_WORDS: &[&str] = &[
    "init",    // §1.4 on_start
    "cleanup", // §1.4 on_stop
];

/// Spellings fixed outside the docs, blanked out of a line before it is matched, as
/// the tracker gate's `HOST_FORMS` are.
const FIXED_FORMS: &[&str] = &[
    "\"fire\":",          // the plugin protocol's poll-reply field, which the runtime speaks
    ".github/workflows/", // the CI's directory on the host, which CONTRIBUTING.md links
];

/// The published manual: the pages the site publishes, in its order, then the root files the
/// site and the repository serve beside them, and the spec. A page added there is added here.
const PAGES: &[&str] = &[
    "docs/getting-started.md",
    "docs/concepts.md",
    "docs/language/overview.md",
    "docs/language/guide.md",
    "docs/language/reference.md",
    "docs/language/idioms.md",
    "docs/configuration.md",
    "docs/cli.md",
    "docs/plugins.md",
    "docs/ai-clients.md",
    "docs/glossary.md",
    "docs/compared.md",
    "llms.txt",
    "README.md",
    "CONTRIBUTING.md",
    SPEC,
];

/// The spec, read outside its [`SPEC_EXEMPT_SECTIONS`].
const SPEC: &str = "docs/lang-design.md";

/// The spec's sections that name retired words on purpose, each with its subsections.
const SPEC_EXEMPT_SECTIONS: &[&str] = &[
    "1.4", // the vocabulary, whose table maps each retired word to its term
    "20",  // the migration guide, which maps each old construct to its spelling now
    "21",  // the implementation checklist, which lists the renames and this gate's words
    "22",  // the decisions, which record why each word was retired
];

/// Lines that use a retired word in another sense, as `(path, trimmed line)`: each is
/// allowed in its own file only, and must still be there.
const ALLOWED_LINES: &[(&str, &str)] = &[
    // The English idiom, not a run.
    (
        "examples/gallery/29-queue-priority/daemon.afk",
        "// The one you run by hand when production is on fire. `manual` gives it no schedule",
    ),
    // The grammar production for a struct field initializer, not a slot.
    (
        "docs/language/reference.md",
        "inits       = init { ',' init } [ ',' ]",
    ),
    // The `cleanup` field of an `afkd.Scope` (§14.6), the proc a config's own withable runs
    // after its block, not the old `cleanup` hook.
    (
        "crates/engine/src/eval/scope.rs",
        "the scope's cleanup failed too: {}",
    ),
    (
        "crates/engine/src/eval/scope.rs",
        "with's scope has no cleanup",
    ),
    // Other tools' word for their own unit, in the URLs of their docs on the page that sets
    // afkd beside them, not a proc.
    (
        "docs/compared.md",
        "([events](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows)).",
    ),
    (
        "docs/compared.md",
        "([`schedule`](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#schedule)).",
    ),
    (
        "docs/compared.md",
        "([tutorial](https://docs.n8n.io/build-your-first-workflow)).",
    ),
    (
        "docs/compared.md",
        "([code steps](https://help.zapier.com/hc/en-us/articles/8496310939021-Use-JavaScript-code-in-Zap-workflows)).",
    ),
];

/// The one `.afk` file that writes `<-`: the case that pins its error. In it a line may
/// write the arrow only where its marker, or an `error-next:` marker on the line above,
/// expects that error.
const ARROW_CASE: &str =
    "crates/lang/tests/conformance/agents/an_agent_is_not_sent_to_with_an_arrow.afk";

/// The dotted result words, each matched where a `.` starts an operand: a result is built and
/// matched with its members written bare, `Ok(…)` and `Err(…)` (§5.4), the leading dot being
/// gone with nothing left to remember it.
const RESULT_WORDS: &[&str] = &[".Ok(", ".Err("];

/// The std package path that names no package, matched whole: the parses are
/// `int.from_str` and `float.from_str` (§14.9).
const GONE_PACKAGE: &str = "strconv";

/// The `.afk` files that write [`GONE_PACKAGE`]: the cases that pin its errors, each of
/// which must still quote one.
const GONE_PACKAGE_CASES: &[&str] = &[
    "crates/lang/tests/conformance/packages/a_library_package_imported_from_core_is_one_error.afk",
    "crates/lang/tests/conformance/packages/strconv_calls_without_the_import.afk",
    "crates/lang/tests/conformance/packages/strconv_is_an_unknown_package.afk",
    "crates/lang/tests/conformance/packages/strconv_is_an_unknown_package_under_as.afk",
];

/// The manual's lines that write [`GONE_PACKAGE`], the errors that refuse it, as
/// `(path, fragment)`: each is allowed in its own file only, and must still be there.
const GONE_PACKAGE_LINES: &[(&str, &str)] = &[
    (
        "docs/language/reference.md",
        "- `unknown std package \"std:strconv\"`, at the whole import",
    ),
    (
        "docs/language/reference.md",
        "- `unknown name \"strconv\"`, for `strconv.parse_int`",
    ),
    (
        "docs/lang-design.md",
        "- `std:strconv` is no package (22.70).",
    ),
];

/// The retired tool settings, matched whole: an agent's own tools are what `allow` gives
/// and `deny` takes away (§9.1).
const GONE_TOOL_SETTINGS: &[&str] = &["allowed_tools", "disallowed_tools"];

/// The retired tool universe as a call writes it, a `tools` list whose first item is a
/// string, matched where a word starts, with or without the space `afk fmt` writes after
/// `[`: an agent's own tools go in `allow` (§9.1), and `tools` takes procs (§9.8).
const GONE_TOOLS_ARGUMENT: &str = "tools=[ \"";

/// The one `.afk` file that writes a retired tool setting: the case that pins their errors,
/// which must still pin one of each.
const GONE_TOOL_CASE: &str =
    "crates/lang/tests/conformance/agents/an_agents_tools_are_refused_with_the_allow_to_write.afk";

/// The lines that write a retired tool setting on purpose, as `(path, fragment)`: the
/// manual's errors that refuse it, and the case whose plugin kind declares a setting `tools`
/// of its own, which takes strings (§9.8). Each is allowed in its own file only, and must
/// still be there.
const GONE_TOOL_LINES: &[(&str, &str)] = &[
    (
        "docs/language/reference.md",
        "`allowed_tools` and `disallowed_tools` are no parameters of an agent, and `tools` takes \
         procs",
    ),
    (
        "docs/language/reference.md",
        "- `claude.agent has no parameter \"allowed_tools\"`, given a list of strings.",
    ),
    (
        "docs/lang-design.md",
        "- **The retired names.** `allowed_tools` and `disallowed_tools` are no parameters of \
         an agent, and `tools` takes procs (9.8).",
    ),
    (
        "docs/language/reference.md",
        "`allowed_tools \"Read\"` and `disallowed_tools \"Read\"` hint `write allow \"Read\"`",
    ),
    (
        "docs/lang-design.md",
        "`allowed_tools \"Read\"` hints `write allow \"Read\"`",
    ),
    (
        "crates/lang/tests/conformance/agents/a_plugin_kinds_own_tools_key_is_a_setting/\
         daemon.afk",
        "shadow.agent(tools=[ \"web\"",
    ),
];

/// The capitalised container type words, each matched case and all before its `[`, where a
/// word starts and not after a `.`: a list, a map and a result are `list[T]`, `map[K, V]` and
/// `result[T, E]` (§2.1).
const CONTAINER_WORDS: &[&str] = &["List[", "Map[", "Result["];

/// The one `.afk` file that writes a [`CONTAINER_WORDS`] word as a type: the case that pins
/// their errors. In it a line may write one only where its marker expects that word's error,
/// the one whose hint writes the word in small letters.
const CONTAINER_WORD_CASE: &str =
    "crates/lang/tests/conformance/types/capitalised_list_map_and_result_are_unknown_types.afk";

/// The lines that write a [`CONTAINER_WORDS`] word to be refused or to quote its refusal, as
/// `(path, fragment)`: the refused manifest's type and its case's expected refusal, and the
/// manual's quotes of that refusal. Each is allowed in its own file only, and must still be
/// there.
const CONTAINER_WORD_ALLOWED: &[(&str, &str)] = &[
    (
        "crates/lang/tests/conformance/types/a_manifest_type_written_list_is_refused/daemon.afk",
        "with type `List[str]`; a type is",
    ),
    (
        concat!(
            "crates/lang/tests/conformance/types/a_manifest_type_written_list_is_refused",
            "/plugins/@test/shelf/afkd-plugin.toml"
        ),
        "type = \"List[str]\"",
    ),
    (
        "docs/language/reference.md",
        "with type `List[str]`; a type is",
    ),
    ("docs/plugins.md", "with type `List[str]`; a type is"),
];

/// The cases that pin the error of a `~` at a call. In them a line may write one only where
/// its marker expects that error, or in a comment line, which says what the case pins.
const TILDE_ARGUMENT_CASES: &[&str] = &[
    "crates/lang/tests/conformance/calls/a_named_argument_takes_no_tilde.afk",
    "crates/lang/tests/conformance/calls/a_tilde_alone_is_no_argument.afk",
    "crates/lang/tests/conformance/calls/fn_partial_refuses_what_it_cannot_set.afk",
];

/// The error a `~` at a call is (§3.7), which a page's line names and a case's marker expects.
const TILDE_ARGUMENT_ERROR: &str = "a named argument takes no ~";

/// The grammar productions of a `~` at a call, as the spec (`"~" IDENT`) and the reference
/// (`'~' identifier`) would write one, where a signature's marker is `[ "~" ]`.
const TILDE_ARGUMENT_GRAMMAR: &[&str] = &["\"~\" IDENT", "'~' identifier"];

/// The error a map type written with one type in its brackets is (§2.1): a line that quotes it
/// writes such a type on purpose.
const ONE_TYPE_MAP_ERROR: &str = "a map's type names its key and its value";

/// The lines that write a map type with one type to be refused, as `(path, fragment)`: the
/// refused manifest's type. Each is allowed in its own file only, and must still be there.
const ONE_TYPE_MAP_ALLOWED: &[(&str, &str)] = &[(
    concat!(
        "crates/lang/tests/conformance/types/a_manifest_map_type_without_its_key_is_refused",
        "/plugins/@test/shelf/afkd-plugin.toml"
    ),
    "type = \"map[str]\"",
)];

/// The kind of text a tracked file holds, for the files the gate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    /// A page of the manual, read as Markdown.
    Page,
    /// A config file, read whole.
    Afk,
    /// A crate's source, read for its string literals.
    Rust,
}

/// Which surface `path` (repo-relative, `/`-separated) is, or `None` when the gate does
/// not read it.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the repo's own paths, spelled `.md`, `.afk` and `.rs` exactly"
)]
fn surface(path: &str) -> Option<Surface> {
    let segments: Vec<&str> = path.split('/').collect();
    if PAGES.contains(&path) || (segments[0] == "examples" && path.ends_with(".md")) {
        Some(Surface::Page)
    } else if path.ends_with(".afk") {
        Some(Surface::Afk)
    } else if segments.len() > 3
        && segments[0] == "crates"
        && segments[2] == "src"
        && path.ends_with(".rs")
    {
        Some(Surface::Rust)
    } else {
        None
    }
}

/// Whether the surface at `path` also refuses the bare [`SLOT_WORDS`]: a crate's
/// literals, and the one page that quotes the runtime's messages.
fn bare_slots(path: &str) -> bool {
    surface(path) == Some(Surface::Rust) || path == "docs/cli.md"
}

/// Whether `byte` would continue a word as `\b` reads one.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// `line` as the matchers read it: ASCII lower-cased, which keeps every byte offset, so
/// the fixed forms can be blanked in place and a boundary read off the neighbouring
/// bytes.
fn scanned(line: &str) -> String {
    let mut scanned = line.to_ascii_lowercase();
    for form in FIXED_FORMS {
        scanned = scanned.replace(form, &" ".repeat(form.len()));
    }
    scanned
}

/// Whether a word starts at byte `at` of `scanned`.
fn starts_word(scanned: &str, at: usize) -> bool {
    !at.checked_sub(1)
        .is_some_and(|i| is_word_byte(scanned.as_bytes()[i]))
}

/// The `words` a [`scanned`] line holds whole, each once, in `words` order.
fn whole(scanned: &str, words: &[&'static str]) -> Vec<&'static str> {
    words
        .iter()
        .filter(|word| {
            scanned.match_indices(**word).any(|(at, _)| {
                starts_word(scanned, at)
                    && !scanned
                        .as_bytes()
                        .get(at + word.len())
                        .copied()
                        .is_some_and(is_word_byte)
            })
        })
        .copied()
        .collect()
}

/// The retired spellings `line` holds, each once, in [`RETIRED_WORDS`] then
/// [`OLD_FORMS`] order.
fn retired(line: &str) -> Vec<&'static str> {
    let scanned = scanned(line);
    let forms = OLD_FORMS.iter().filter(|form| {
        scanned
            .match_indices(**form)
            .any(|(at, _)| starts_word(&scanned, at))
    });
    let mut spellings = whole(&scanned, RETIRED_WORDS);
    spellings.extend(forms);
    spellings
}

/// The bare [`SLOT_WORDS`] `line` holds, each once, in their order.
fn slot_words(line: &str) -> Vec<&'static str> {
    whole(&scanned(line), SLOT_WORDS)
}

/// The section a numbered spec heading opens (`## 20. Migration guide` opens `20`,
/// `### 20.4 Namespaces` opens `20.4`), or `None` for any other line.
fn heading_section(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("##")?
        .trim_start_matches('#')
        .strip_prefix(' ')?;
    let number = rest.split_whitespace().next()?.trim_end_matches('.');
    let numbered = !number.is_empty()
        && number
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    numbered.then_some(number)
}

/// The fence a line opens or closes: its character and how many of it lead the line.
fn fence(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let mark = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = trimmed.chars().take_while(|&c| c == mark).count();
    (run >= 3).then_some((mark, run))
}

/// The lines of a manual page the gate reads, with their 1-based numbers: every line,
/// fenced or not, less the spec's exempt sections, with a `Retires` column blanked.
fn page_lines(path: &str, text: &str) -> Vec<(usize, String)> {
    let spec = path == SPEC;
    let mut open_fence: Option<(char, usize)> = None;
    let mut exempt = false;
    // Within a table: whether its header's last cell is `Retires`.
    let mut table: Option<bool> = None;
    let mut lines = Vec::new();
    for (i, line) in text.lines().enumerate() {
        match (open_fence, fence(line)) {
            (None, Some(opened)) => open_fence = Some(opened),
            (Some((mark, run)), Some((closing, len))) if closing == mark && len >= run => {
                open_fence = None;
            }
            (None, None) if spec => {
                if let Some(section) = heading_section(line) {
                    exempt = SPEC_EXEMPT_SECTIONS.iter().any(|exempt| {
                        section == *exempt
                            || section
                                .strip_prefix(exempt)
                                .is_some_and(|sub| sub.starts_with('.'))
                    });
                }
            }
            _ => {}
        }
        if exempt {
            continue;
        }
        let row = open_fence.is_none() && line.trim_start().starts_with('|');
        let mut read = line.to_owned();
        if row {
            let cell = last_cell(line);
            let retires = *table.get_or_insert_with(|| line[cell.clone()].trim() == "Retires");
            if retires {
                read.replace_range(cell.clone(), &" ".repeat(cell.len()));
            }
        } else {
            table = None;
        }
        lines.push((i + 1, read));
    }
    lines
}

/// The byte range of a table row's last cell, between its last two pipes (or after
/// the last one, when the row does not close with a pipe).
fn last_cell(row: &str) -> std::ops::Range<usize> {
    let body = row.trim_end();
    let body = body.strip_suffix('|').unwrap_or(body);
    let start = body.rfind('|').map_or(0, |at| at + 1);
    start..body.len()
}

/// What the gate reads of a Rust source.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RustText {
    /// Each line of every string literal outside test code, with the 1-based source line
    /// it is on. A literal that is one snake-case identifier is left out: it is a wire
    /// or kind name, not text.
    pub(crate) literals: Vec<(usize, String)>,
    /// The file modules declared under `#[cfg(test)]`, as `mod NAME;`: each name, with
    /// the literal of its `#[path = "…"]` attribute where it has one.
    test_mods: Vec<(String, Option<String>)>,
}

/// The item a `#[cfg(test)]` attribute gates, while the lexer is inside it.
struct TestItem {
    /// The bracket depth the attribute sits at: the item ends at a `;` or `,` there, at
    /// the close of the first `{ }` opened there, or when its enclosing bracket closes.
    depth: usize,
    /// The identifiers at that depth, to tell a `mod NAME;` declaration.
    words: Vec<String>,
    /// The literal of a `#[path = "…"]` among its attributes.
    path: Option<String>,
}

/// Whether `chars` holds `pattern` at `at`.
fn at(chars: &[char], at: usize, pattern: &str) -> bool {
    pattern
        .chars()
        .enumerate()
        .all(|(k, c)| chars.get(at + k) == Some(&c))
}

/// Whether `text` is one lower snake-case identifier (`[a-z][a-z0-9_]*`).
fn is_identifier(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The string literals of a Rust `source` outside test code, and the test file modules
/// it declares, read by a lexer of its own: comments (doc comments included) are
/// skipped, a char literal is told from a lifetime, and `"…"`, `b"…"` and raw `r#"…"#`
/// literals are read. A backslash escape reads as two spaces, so `\n` cannot join the
/// word after it, and a line continuation keeps its newline, so line numbers hold.
///
/// An item under `#[cfg(test)]` (the spelling rustfmt leaves) is test code, its
/// literals dropped. A test module in a file of its own is the walk's to skip, through
/// [`module_file`].
pub(crate) fn rust_text(source: &str) -> RustText {
    let chars: Vec<char> = source.chars().collect();
    let mut text = RustText::default();
    let mut test_item: Option<TestItem> = None;
    let mut depth = 0usize;
    let mut line = 1usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if at(&chars, i, "//") {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if at(&chars, i, "/*") {
            let mut nested = 0usize;
            loop {
                if i >= chars.len() {
                    break;
                } else if at(&chars, i, "/*") {
                    nested += 1;
                    i += 2;
                } else if at(&chars, i, "*/") {
                    nested -= 1;
                    i += 2;
                    if nested == 0 {
                        break;
                    }
                } else {
                    line += usize::from(chars[i] == '\n');
                    i += 1;
                }
            }
        } else if at(&chars, i, "#[cfg(test)]") {
            test_item.get_or_insert(TestItem {
                depth,
                words: Vec::new(),
                path: None,
            });
            i += "#[cfg(test)]".len();
        } else if test_item.is_some() && at(&chars, i, "#[path = \"") {
            let start = i + "#[path = \"".len();
            let len = chars[start..].iter().take_while(|&&c| c != '"').count();
            if let Some(item) = test_item.as_mut() {
                item.path = Some(chars[start..start + len].iter().collect());
            }
            i = start + len + 1;
        } else if c == '"' {
            let start = line;
            let (literal, end) = quoted(&chars, i + 1, &mut line);
            keep(&mut text, test_item.is_none(), start, &literal);
            i = end;
        } else if c == '\'' {
            i += if chars.get(i + 1) == Some(&'\\') {
                // An escaped char: past the escape, then to the closing quote.
                3 + chars[i + 3..].iter().take_while(|&&c| c != '\'').count() + 1
            } else if chars.get(i + 2) == Some(&'\'') {
                3
            } else {
                // A lifetime or a label: its name is the next word.
                1
            };
        } else if c.is_alphanumeric() || c == '_' {
            let len = chars[i..]
                .iter()
                .take_while(|c| c.is_alphanumeric() || **c == '_')
                .count();
            let word: String = chars[i..i + len].iter().collect();
            i += len;
            let hashes = chars[i..].iter().take_while(|&&c| c == '#').count();
            if matches!(word.as_str(), "r" | "br" | "cr") && chars.get(i + hashes) == Some(&'"') {
                let start = line;
                let (literal, end) = raw(&chars, i + hashes + 1, hashes, &mut line);
                keep(&mut text, test_item.is_none(), start, &literal);
                i = end;
            } else if matches!(word.as_str(), "b" | "c") && chars.get(i) == Some(&'"') {
                let start = line;
                let (literal, end) = quoted(&chars, i + 1, &mut line);
                keep(&mut text, test_item.is_none(), start, &literal);
                i = end;
            } else if let Some(item) = test_item.as_mut().filter(|item| item.depth == depth) {
                item.words.push(word);
            }
        } else if matches!(c, '(' | '[' | '{') {
            depth += 1;
            i += 1;
        } else if matches!(c, ')' | ']' | '}') {
            depth = depth.saturating_sub(1);
            i += 1;
            if test_item
                .as_ref()
                .is_some_and(|item| depth < item.depth || (c == '}' && depth == item.depth))
            {
                test_item = None;
            }
        } else if matches!(c, ';' | ',') {
            i += 1;
            if let Some(item) = test_item.take_if(|item| item.depth == depth) {
                let declared = item.words.iter().position(|word| word == "mod");
                if let (';', Some(name)) = (c, declared.and_then(|k| item.words.get(k + 1))) {
                    text.test_mods.push((name.clone(), item.path));
                }
            }
        } else {
            i += 1;
        }
    }
    text
}

/// A non-raw literal's text from `from`, just past its opening quote, and the index
/// past its closing quote, counting the lines it spans into `line`.
fn quoted(chars: &[char], from: usize, line: &mut usize) -> (String, usize) {
    let mut literal = String::new();
    let mut i = from;
    while i < chars.len() && chars[i] != '"' {
        if chars[i] == '\\' {
            let continued = chars.get(i + 1) == Some(&'\n');
            literal.push_str(if continued { "\n" } else { "  " });
            *line += usize::from(continued);
            i += 2;
        } else {
            *line += usize::from(chars[i] == '\n');
            literal.push(chars[i]);
            i += 1;
        }
    }
    (literal, i + 1)
}

/// A raw literal's text from `from`, just past its opening quote, closed by a quote
/// and `hashes` hashes, and the index past that close, counting its lines into `line`.
fn raw(chars: &[char], from: usize, hashes: usize, line: &mut usize) -> (String, usize) {
    let close: String = std::iter::once('"')
        .chain(std::iter::repeat_n('#', hashes))
        .collect();
    let mut i = from;
    while i < chars.len() && !at(chars, i, &close) {
        *line += usize::from(chars[i] == '\n');
        i += 1;
    }
    (
        chars[from..i.min(chars.len())].iter().collect(),
        i + close.len(),
    )
}

/// Records a literal that starts on `line`, one entry per line of it, unless it is test
/// code or one identifier.
fn keep(text: &mut RustText, outside_tests: bool, line: usize, literal: &str) {
    if outside_tests && !is_identifier(literal) {
        for (k, piece) in literal.split('\n').enumerate() {
            text.literals.push((line + k, piece.to_owned()));
        }
    }
}

/// The repo-relative file a `mod NAME;` in `declaring` loads, resolved as rustc does:
/// a `#[path]` from the declaring file's directory, otherwise `NAME.rs` or
/// `NAME/mod.rs` in its module directory. A file that is not tracked panics, so a
/// resolution slip can neither read nor skip the wrong file in silence.
fn module_file(
    declaring: &str,
    name: &str,
    path: Option<&str>,
    tracked: &BTreeSet<&str>,
) -> String {
    let (dir, file) = declaring.rsplit_once('/').unwrap_or(("", declaring));
    let join = |dir: &str, rest: &str| {
        if dir.is_empty() {
            rest.to_owned()
        } else {
            format!("{dir}/{rest}")
        }
    };
    let candidates = if let Some(path) = path {
        vec![join(dir, path)]
    } else {
        let module_dir = match file {
            "lib.rs" | "main.rs" | "mod.rs" => dir.to_owned(),
            _ => join(dir, file.trim_end_matches(".rs")),
        };
        vec![
            join(&module_dir, &format!("{name}.rs")),
            join(&module_dir, &format!("{name}/mod.rs")),
        ]
    };
    candidates
        .iter()
        .find(|candidate| tracked.contains(candidate.as_str()))
        .unwrap_or_else(|| {
            panic!(
                "{declaring} declares test module `{name}`, but none of {candidates:?} is tracked"
            )
        })
        .clone()
}

/// Every line of `text` holding a retired spelling, as `(line, spelling, trimmed
/// line)`, for the file at `path`, before the allowlist is applied. A line names its
/// [`retired`] spellings, then its [`slot_words`] where [`bare_slots`] gates them.
fn found(path: &str, text: &str) -> Vec<(usize, &'static str, String)> {
    let slots = bare_slots(path);
    let lines = match surface(path) {
        Some(Surface::Page) => page_lines(path, text),
        Some(Surface::Afk) => text
            .lines()
            .enumerate()
            .map(|(i, line)| (i + 1, line.to_owned()))
            .collect(),
        Some(Surface::Rust) => rust_text(text).literals,
        None => Vec::new(),
    };
    lines
        .iter()
        .flat_map(|(number, line)| {
            let mut spellings = retired(line);
            if slots {
                spellings.extend(slot_words(line));
            }
            spellings
                .into_iter()
                .map(|spelling| (*number, spelling, line.trim().to_owned()))
        })
        .collect()
}

/// Every line of the file at `path` holding a retired spelling, as [`found`] reads
/// them, less the [`ALLOWED_LINES`] of that file: the whole per-file scan.
fn hits(path: &str, text: &str) -> Vec<(usize, &'static str, String)> {
    found(path, text)
        .into_iter()
        .filter(|(_, _, line)| !ALLOWED_LINES.contains(&(path, line.as_str())))
        .collect()
}

/// Every path the repository tracks, repo-relative and `/`-separated, as `git ls-files`
/// lists them. Panics unless the listing reaches the tree.
fn tracked() -> BTreeSet<String> {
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
    let files: BTreeSet<String> = listing
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(
        files.contains("crates/engine/src/lib.rs"),
        "`git ls-files` listed {} paths but not crates/engine/src/lib.rs — the walk is not \
         reaching the tree",
        files.len()
    );
    files
}

/// The tracked files the gate reads, and the Rust literals among them outside test code.
pub(crate) struct Sources {
    /// Each tracked file of a [`Surface`] still in the tree, by repo-relative path.
    texts: BTreeMap<String, String>,
    /// The Rust files that are test modules, declared `#[cfg(test)] mod NAME;`: test code.
    test_files: BTreeSet<String>,
    /// Each line of every string literal outside test code under `crates/*/src`, as
    /// `(path, line, text)`.
    pub(crate) literals: Vec<(String, usize, String)>,
}

/// Reads every tracked file the gate reads, and the string literals of the Rust sources
/// outside test code: [`rust_text`] drops a `#[cfg(test)]` item, and the walk a test module
/// in a file of its own, through [`module_file`]. Panics unless the walk reaches the tree.
pub(crate) fn sources() -> Sources {
    let root = Path::new(REPO_ROOT);
    let tracked = tracked();
    let files: BTreeSet<&str> = tracked.iter().map(String::as_str).collect();

    let mut texts = BTreeMap::new();
    for &path in files.iter().filter(|path| surface(path).is_some()) {
        match std::fs::read_to_string(root.join(path)) {
            Ok(text) => {
                texts.insert(path.to_owned(), text);
            }
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("cannot read {path}: {e}"),
        }
    }

    // A test module in a file of its own is test code, as its declaration says.
    let mut rust = BTreeMap::new();
    let mut test_files = BTreeSet::new();
    for (path, text) in texts
        .iter()
        .filter(|(path, _)| surface(path) == Some(Surface::Rust))
    {
        let source = rust_text(text);
        for (name, attr) in &source.test_mods {
            test_files.insert(module_file(path, name, attr.as_deref(), &files));
        }
        rust.insert(path.as_str(), source);
    }

    let (mut literals, mut rust_files) = (Vec::new(), 0);
    for (path, source) in rust
        .into_iter()
        .filter(|(path, _)| !test_files.contains(*path))
    {
        rust_files += 1;
        for (line, text) in source.literals {
            literals.push((path.to_owned(), line, text));
        }
    }
    assert!(
        rust_files > 150 && literals.len() > 3000,
        "only {} literals in {rust_files} Rust files read — the lexer is not reaching the \
         sources",
        literals.len()
    );
    for module in [
        "crates/app/src/parity.rs",
        "crates/app/src/reconcile/reconcile_matrix.rs",
        "crates/client/src/parity.rs",
        "crates/engine/src/eval/tests.rs",
    ] {
        assert!(
            test_files.contains(module),
            "{module} is not read as a test module: {test_files:?}"
        );
    }
    Sources {
        texts,
        test_files,
        literals,
    }
}

#[test]
fn no_retired_word_in_user_facing_text() {
    let Sources {
        texts, test_files, ..
    } = sources();

    let mut hit_lines = Vec::new();
    let (mut pages, mut configs) = (Vec::new(), 0);
    for (path, text) in texts
        .iter()
        .filter(|(path, _)| !test_files.contains(path.as_str()))
    {
        match surface(path) {
            Some(Surface::Page) => pages.push(path.as_str()),
            Some(Surface::Afk) => configs += 1,
            Some(Surface::Rust) => {}
            None => unreachable!("{path} was read for a surface"),
        }
        for (line, spelling, text) in hits(path, text) {
            hit_lines.push(format!("{path}:{line}: {spelling}: {text}"));
        }
    }

    for page in PAGES {
        assert!(
            pages.contains(page),
            "{page} was not read — is it still tracked?"
        );
    }
    assert!(
        configs > 500,
        "only {configs} .afk files read — the walk is not reaching the tree"
    );
    for (path, allowed) in ALLOWED_LINES {
        let text = texts
            .get(*path)
            .unwrap_or_else(|| panic!("ALLOWED_LINES names {path}, which the gate does not read"));
        assert!(
            found(path, text).iter().any(|(_, _, line)| line == allowed),
            "ALLOWED_LINES allows `{allowed}` in {path}, which no longer holds it — drop the \
             entry"
        );
    }
    assert!(
        hit_lines.is_empty(),
        "retired words in user-facing text (docs/glossary.md):\n{}\n\nReword each one \
         in the glossary's terms: a run, not a fire; a proc, not a workflow; `on_start`/`on_stop`, \
         not init/cleanup; `import`, not include. If a line uses the word in another \
         sense, add it to ALLOWED_LINES in crates/cli/tests/no_retired_words.rs with a \
         comment saying which.",
        hit_lines.join("\n")
    );
}

/// The lines of the `.afk` file at `path` that write the send arrow `<-`, as `(line,
/// text)`, and how many arrows [`ARROW_CASE`]'s marked lines write. The text is read
/// whole, so an arrow in a comment or a string counts, as one a reader copies would.
fn arrows(path: &str, text: &str) -> (Vec<(usize, String)>, usize) {
    const EXPECTED: &str = "error: unexpected `<-`";
    let (mut found, mut pinned, mut next) = (Vec::new(), 0, false);
    for (index, line) in text.lines().enumerate() {
        // The case's marker quotes the error, so only the code before it is read there.
        let (code, marker) = match line.find("// error") {
            Some(at) if path == ARROW_CASE => line.split_at(at),
            _ => (line, ""),
        };
        let expected = next || marker.contains(EXPECTED);
        next = marker.contains(&format!("error-next: {}", &EXPECTED["error: ".len()..]));
        if !code.contains("<-") {
            continue;
        }
        if path == ARROW_CASE && expected {
            pinned += code.matches("<-").count();
        } else {
            found.push((index + 1, line.to_owned()));
        }
    }
    (found, pinned)
}

#[test]
fn no_afk_file_writes_a_send_arrow() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "*.afk"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let (mut read, mut pinned, mut found) = (0, None, Vec::new());
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        read += 1;
        let (lines, arrows) = arrows(path, &text);
        if path == ARROW_CASE {
            pinned = Some(arrows);
        }
        found.extend(
            lines
                .into_iter()
                .map(|(line, text)| format!("{path}:{line}: {text}")),
        );
    }
    assert!(
        read > 1000,
        "only {read} .afk files read — the walk is not reaching the tree"
    );
    // The definition's, the session's and the backtick prompt's legs.
    assert!(
        pinned.is_some_and(|n| n >= 3),
        "{ARROW_CASE} was not read with its three marked arrows: {pinned:?}"
    );
    assert!(
        found.is_empty(),
        "an agent is asked with its prompt, `ask critic(prompt)`, not sent to with `<-` \
         (§7.3):\n{}",
        found.join("\n")
    );
}

#[test]
fn an_arrow_is_found_in_code_and_comments_and_allowed_only_where_the_case_expects_it() {
    let text = "r := critic <- \"go — 行け\"\n// code sends with `<-`\n_ = ask critic(\"ok\")\n";
    let (found, pinned) = arrows("examples/x/daemon.afk", text);
    assert_eq!(
        found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(pinned, 0);
    let case = "// An arrow is an error.\n\
                r := critic <- \"go\" // error: unexpected `<-` // hint: x\n\
                // error-next: unexpected `<-`\n\
                long := critic <- ``\n  text\n  ``\n\
                chat <- \"x\" // error: expected string\n\
                // error: unexpected `<-`\n";
    let (found, pinned) = arrows(ARROW_CASE, case);
    assert_eq!(pinned, 2);
    assert_eq!(
        found,
        [(7, "chat <- \"x\" // error: expected string".to_owned())]
    );
    // The same lines in any other file are found, markers and all.
    assert_eq!(arrows("x/y.afk", case).0.len(), 5);
}

/// The lines of the `.afk` code `text`, read from the file at `path`, that write an operator
/// before `=`, as `path:line: text`. They are read as the lexer reads them
/// ([`TokenKind::OpEq`]), so a `+=` in a comment or a string is none. A line is exempt where
/// its own `// error:` marker, or an `// error-next:` marker on the line above, expects the
/// error: the cases that pin it.
fn compound_assignments(path: &str, text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    for token in lex(text).tokens {
        if !matches!(token.kind, TokenKind::OpEq(_)) {
            continue;
        }
        let index = text[..token.span.start].matches('\n').count();
        let line = lines[index];
        let expected = line.contains("// error:")
            || index
                .checked_sub(1)
                .is_some_and(|above| lines[above].contains("// error-next:"));
        let entry = format!("{path}:{}: {}", index + 1, line.trim());
        if !expected && !found.contains(&entry) {
            found.push(entry);
        }
    }
    found
}

/// The bodies of the fences of the Markdown `text` that hold afk code, those whose info string
/// is empty, `afk`, `afk fragment` or `conf`, as the number of lines before the body, and the
/// body.
fn afk_fences(text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let (mut open, mut start, mut body) = (None::<(char, usize, bool)>, 0, String::new());
    for (index, line) in text.lines().enumerate() {
        match (open, fence(line)) {
            (None, Some((mark, run))) => {
                let info = line.trim_start().trim_start_matches(mark).trim();
                let holds = matches!(info, "" | "afk" | "afk fragment" | "conf");
                (open, start) = (Some((mark, run, holds)), index + 1);
                body.clear();
            }
            (Some((mark, run, holds)), Some((closing, len))) if closing == mark && len >= run => {
                if holds {
                    found.push((start, std::mem::take(&mut body)));
                }
                open = None;
            }
            (Some(_), _) => {
                body.push_str(line);
                body.push('\n');
            }
            (None, None) => {}
        }
    }
    found
}

#[test]
fn no_afk_file_or_language_example_writes_a_compound_assignment() {
    let root = Path::new(REPO_ROOT);
    let (mut configs, mut fences, mut found) = (0, 0, Vec::new());
    for path in tracked() {
        let is_afk = Path::new(&path).extension().is_some_and(|ext| ext == "afk");
        let is_page = path == SPEC
            || (path.starts_with("docs/language/")
                && Path::new(&path).extension().is_some_and(|ext| ext == "md"));
        if !is_afk && !is_page {
            continue;
        }
        let text = match std::fs::read_to_string(root.join(&path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        if is_afk {
            configs += 1;
            found.extend(compound_assignments(&path, &text));
        } else {
            for (before, body) in afk_fences(&text) {
                fences += 1;
                // Blank lines keep the fence's own line numbers.
                let padded = format!("{}{body}", "\n".repeat(before));
                found.extend(compound_assignments(&path, &padded));
            }
        }
    }
    assert!(
        configs > 1000 && fences > 300,
        "only {configs} .afk files and {fences} fences read — the walk is not reaching the tree"
    );
    assert!(
        found.is_empty(),
        "there is no `+=`: write `x = x + v`, `list.push(mut xs, item)` or `list.concat(a, b)` \
         (§4.4):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_compound_assignment_is_found_in_code_and_exempt_only_where_its_error_is_marked() {
    let text = "n := 0\nn += 1\nm *= 2 // error: there is no *=\n// error-next: there is no -=\n\
                k -= 1\nxs ??= [ ]\n// n += 1 in a comment\ns := \"a += b\"\nb &&= c\n";
    assert_eq!(
        compound_assignments("x/y.afk", text),
        [
            "x/y.afk:2: n += 1",
            "x/y.afk:6: xs ??= [ ]",
            "x/y.afk:9: b &&= c"
        ]
    );
    // Only a line that is the marker's own, or the one under an `error-next:`, is exempt.
    let text = "// error-next: there is no +=\n// a comment\nn += 1\nm -= 1 // hint: x\n";
    assert_eq!(
        compound_assignments("x/y.afk", text),
        ["x/y.afk:3: n += 1", "x/y.afk:4: m -= 1 // hint: x"]
    );
    let page = "x\n```afk\nn += 1\n```\n```text\nm += 1\n```\n```\nk += 1\n```\n````conf\n\
                ```\nj -= 1\n````\n```afk fragment\n```\n```toml\n```\n";
    assert_eq!(
        afk_fences(page),
        [
            (2, "n += 1\n".to_owned()),
            (8, "k += 1\n".to_owned()),
            (11, "```\nj -= 1\n".to_owned()),
            (15, String::new()),
        ]
    );
}

/// The lines of the `.afk` code `text`, read from the file at `path`, that write a `->` and a
/// `(` after it whose matching `)` on the line holds a `,` of its own, `-> (int, str)` or
/// `-> (proc() -> int, str)`, as `path:line: text`. One type in parentheses, `-> (T)` or
/// `-> (proc() -> bool)?`, is the type itself and no list. A line is exempt where its own
/// `// error:` marker, or an `// error-next:` marker on the line above, expects the refusal:
/// the cases that pin it.
fn parenthesized_return_lists(path: &str, text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let expected = line.contains("// error:")
            || index
                .checked_sub(1)
                .is_some_and(|above| lines[above].contains("// error-next:"));
        if expected {
            continue;
        }
        let mut rest = *line;
        while let Some(at) = rest.find("->") {
            rest = &rest[at + 2..];
            let Some(inner) = rest.trim_start().strip_prefix('(') else {
                continue;
            };
            let mut depth = 1usize;
            let close = inner.bytes().position(|byte| {
                match byte {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            if close.is_some_and(|close| has_top_level_comma(&inner[..close])) {
                found.push(format!("{path}:{}: {}", index + 1, line.trim()));
                break;
            }
        }
    }
    found
}

#[test]
fn no_afk_file_or_language_example_writes_a_parenthesized_return_list() {
    let root = Path::new(REPO_ROOT);
    let (mut configs, mut fences, mut found) = (0, 0, Vec::new());
    for path in tracked() {
        let is_afk = Path::new(&path).extension().is_some_and(|ext| ext == "afk");
        let is_page = path == SPEC
            || (path.starts_with("docs/language/")
                && Path::new(&path).extension().is_some_and(|ext| ext == "md"));
        if !is_afk && !is_page {
            continue;
        }
        let text = match std::fs::read_to_string(root.join(&path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        if is_afk {
            configs += 1;
            found.extend(parenthesized_return_lists(&path, &text));
        } else {
            for (before, body) in afk_fences(&text) {
                fences += 1;
                // Blank lines keep the fence's own line numbers.
                let padded = format!("{}{body}", "\n".repeat(before));
                found.extend(parenthesized_return_lists(&path, &padded));
            }
        }
    }
    assert!(
        configs > 1000 && fences > 300,
        "only {configs} .afk files and {fences} fences read — the walk is not reaching the tree"
    );
    assert!(
        found.is_empty(),
        "return types are a bare list: write `-> int, str`, not `-> (int, str)` (§6.1):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_parenthesized_return_list_is_found_in_code_and_exempt_only_where_its_error_is_marked() {
    let text = "f :: proc() -> (int, str) {\n}\ng :: proc() -> (proc() -> int, str) {\n}\n\
                h :: proc(a: (proc() -> bool)?) -> (proc() -> bool)? {\n}\n\
                i :: proc() -> (T) {\n}\nj :: proc() -> int, str {\n}\n\
                k :: proc() -> (int, str) { // error: expected `)`, found `,`\n}\n\
                // error-next: expected `)`, found `,`\n\
                l :: proc() -> (int, str) {\n}\nm :: proc() -> (list[(int, str)]) {\n}\n";
    assert_eq!(
        parenthesized_return_lists("x/y.afk", text),
        [
            "x/y.afk:1: f :: proc() -> (int, str) {",
            "x/y.afk:3: g :: proc() -> (proc() -> int, str) {"
        ]
    );
    // Only a line that is the marker's own, or the one under an `error-next:`, is exempt.
    let text = "// error-next: no list\n// a comment\nn :: proc() -> (int, str) {\n}\n\
                o :: proc() -> (int, str) { // hint: x\n}\n";
    assert_eq!(
        parenthesized_return_lists("x/y.afk", text),
        [
            "x/y.afk:3: n :: proc() -> (int, str) {",
            "x/y.afk:5: o :: proc() -> (int, str) { // hint: x"
        ]
    );
}

/// Whether the `.` at byte `at` of `line` starts an operand: nothing before it is a word's, a
/// closing bracket's, a quote's or another `.`, so a field or a call's result, `x.Ok(`, is no
/// leading dot.
fn starts_operand(line: &str, at: usize) -> bool {
    !at.checked_sub(1).is_some_and(|i| {
        let before = line.as_bytes()[i];
        is_word_byte(before) || b")]}\"'.".contains(&before)
    })
}

/// The [`RESULT_WORDS`] `line` writes, each once, in their order.
fn result_words(line: &str) -> Vec<&'static str> {
    RESULT_WORDS
        .iter()
        .filter(|word| {
            line.match_indices(**word)
                .any(|(at, _)| starts_operand(line, at))
        })
        .copied()
        .collect()
}

/// The lines of the file at `path`, a manual page or an `.afk` file as `surface` says, that
/// write a dotted result word, as `(line, text)`. A page is read as [`page_lines`] reads it; an
/// `.afk` file whole, its comments and strings included.
fn result_word_lines(path: &str, surface: Surface, text: &str) -> Vec<(usize, String)> {
    let lines = match surface {
        Surface::Page => page_lines(path, text),
        Surface::Afk | Surface::Rust => text
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.to_owned()))
            .collect(),
    };
    lines
        .into_iter()
        .filter(|(_, line)| !result_words(line).is_empty())
        .collect()
}

#[test]
fn no_manual_page_or_afk_file_writes_a_dotted_ok_or_err() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let (mut pages, mut configs, mut found) = (Vec::new(), 0, Vec::new());
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let surface = match surface(path) {
            Some(surface @ (Surface::Page | Surface::Afk)) => surface,
            Some(Surface::Rust) | None => continue,
        };
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        match surface {
            Surface::Page => pages.push(path),
            Surface::Afk | Surface::Rust => configs += 1,
        }
        found.extend(
            result_word_lines(path, surface, &text)
                .into_iter()
                .map(|(line, text)| format!("{path}:{line}: {text}")),
        );
    }
    for page in PAGES {
        assert!(
            pages.contains(page),
            "{page} was not read — is it still tracked?"
        );
    }
    assert!(
        configs > 1000,
        "only {configs} .afk files read — the walk is not reaching the tree"
    );
    assert!(
        found.is_empty(),
        "a result is built and matched with its members written bare, Ok(…) and Err(…), not \
         with a leading dot (§5.4):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_dotted_ok_or_err_is_found_where_an_operand_starts() {
    for hit in [".Ok(3)", "f(.Err(e))", "  .Err(_) => { }"] {
        assert!(!result_words(hit).is_empty(), "{hit:?} is not found");
    }
    for miss in [
        "Ok(3)",
        "x := Err(e)",
        "r.Okay(1)",
        "isOk(3)",
        "x.Ok(3)",
        "f().Err(e)",
        "\"a\".Ok(1)",
        "..Ok(1)",
        "`Ok` and `Err`",
        ".ok(3)",
    ] {
        assert!(result_words(miss).is_empty(), "{miss:?} is found");
    }
    let page =
        "# Results\n\nBuild one with `.Ok(3)`.\n\nOr `Ok(3)`.\n\n```afk\nr := .Err(\"x\")\n```\n";
    assert_eq!(
        result_word_lines("docs/concepts.md", Surface::Page, page),
        [
            (3, "Build one with `.Ok(3)`.".to_owned()),
            (8, "r := .Err(\"x\")".to_owned())
        ]
    );
    let case = "// `Ok(…)` builds one.\nx: result[int, str] = Ok(3)\nr := .Err(1)\n";
    assert_eq!(
        result_word_lines("x/y.afk", Surface::Afk, case),
        [(3, "r := .Err(1)".to_owned())]
    );
}

/// The lines of the file at `path`, a manual page or an `.afk` file as `surface` says, that
/// write [`GONE_PACKAGE`] whole, as `(line, trimmed text)`. A page is read as [`page_lines`]
/// reads it; an `.afk` file whole, its comments and strings included.
fn gone_package_lines(path: &str, surface: Surface, text: &str) -> Vec<(usize, String)> {
    let lines = match surface {
        Surface::Page => page_lines(path, text),
        Surface::Afk | Surface::Rust => text
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.to_owned()))
            .collect(),
    };
    lines
        .into_iter()
        .filter(|(_, line)| !whole(&scanned(line), &[GONE_PACKAGE]).is_empty())
        .map(|(number, line)| (number, line.trim().to_owned()))
        .collect()
}

#[test]
fn no_manual_page_or_afk_file_writes_strconv() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let (mut pages, mut configs, mut cases) = (Vec::new(), 0, Vec::new());
    let (mut used, mut found) = (BTreeSet::new(), Vec::new());
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let surface = match surface(path) {
            Some(surface @ (Surface::Page | Surface::Afk)) => surface,
            Some(Surface::Rust) | None => continue,
        };
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        match surface {
            Surface::Page => pages.push(path),
            Surface::Afk | Surface::Rust => configs += 1,
        }
        let lines = gone_package_lines(path, surface, &text);
        if GONE_PACKAGE_CASES.contains(&path) {
            let pins = lines
                .iter()
                .any(|(_, line)| line.contains("// error: ") && line.contains("strconv"));
            assert!(pins, "{path} no longer pins an error of {GONE_PACKAGE}");
            cases.push(path);
            continue;
        }
        for (line, text) in lines {
            let allowed = GONE_PACKAGE_LINES
                .iter()
                .position(|(at, fragment)| *at == path && text.contains(fragment));
            match allowed {
                Some(entry) => {
                    used.insert(entry);
                }
                None => found.push(format!("{path}:{line}: {text}")),
            }
        }
    }
    for page in PAGES {
        assert!(
            pages.contains(page),
            "{page} was not read — is it still tracked?"
        );
    }
    assert!(
        configs > 1000,
        "only {configs} .afk files read — the walk is not reaching the tree"
    );
    assert_eq!(
        cases.len(),
        GONE_PACKAGE_CASES.len(),
        "every case that pins {GONE_PACKAGE}'s errors is read: {cases:?}"
    );
    for (entry, (path, fragment)) in GONE_PACKAGE_LINES.iter().enumerate() {
        assert!(
            used.contains(&entry),
            "allowed line {path} {fragment:?} matches no line"
        );
    }
    assert!(
        found.is_empty(),
        "text becomes a number through int.from_str and float.from_str, not strconv (§14.9):\n{}",
        found.join("\n")
    );
}

#[test]
fn strconv_is_found_whole_on_a_page_and_in_a_config() {
    let page = "# Numbers\n\nRead one with `strconv.parse_int(s)`.\n\n```afk\nimport \"std:int\"\n\
                n := ok(int.from_str(s)) ?? 0 // not my_strconv or strconvert\n```\n\nStrconv went.\n";
    assert_eq!(
        gone_package_lines("docs/concepts.md", Surface::Page, page),
        [
            (3, "Read one with `strconv.parse_int(s)`.".to_owned()),
            (10, "Strconv went.".to_owned()),
        ]
    );
    let config = "import \"std:strconv\" as conv\nn := conv.parse_int(s)\n// strconv.parse_float\n";
    assert_eq!(
        gone_package_lines("x/y.afk", Surface::Afk, config)
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    // The spec's decisions name the package on purpose, and are not read.
    let spec = "## 14. Library\n\nNo strconv here.\n\n## 22. Decisions\n\n| 99 | `strconv` |\n";
    assert_eq!(
        gone_package_lines(SPEC, Surface::Page, spec),
        [(3, "No strconv here.".to_owned())]
    );
}

/// The retired tool settings `line` writes, each once: [`GONE_TOOL_SETTINGS`] whole, in
/// their order, then [`GONE_TOOLS_ARGUMENT`].
fn gone_tool_settings(line: &str) -> Vec<&'static str> {
    let mut found = whole(&scanned(line), GONE_TOOL_SETTINGS);
    let spaced = line.replace("tools=[\"", GONE_TOOLS_ARGUMENT);
    if spaced
        .match_indices(GONE_TOOLS_ARGUMENT)
        .any(|(at, _)| starts_word(&spaced, at))
    {
        found.push(GONE_TOOLS_ARGUMENT);
    }
    found
}

/// The lines of the file at `path`, a manual page or an `.afk` file as `surface` says, that
/// write a retired tool setting, as `(line, trimmed text)`. A page is read as [`page_lines`]
/// reads it; an `.afk` file whole, its comments and strings included.
fn gone_tool_lines(path: &str, surface: Surface, text: &str) -> Vec<(usize, String)> {
    let lines = match surface {
        Surface::Page => page_lines(path, text),
        Surface::Afk | Surface::Rust => text
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.to_owned()))
            .collect(),
    };
    lines
        .into_iter()
        .filter(|(_, line)| !gone_tool_settings(line).is_empty())
        .map(|(number, line)| (number, line.trim().to_owned()))
        .collect()
}

#[test]
fn no_manual_page_or_afk_file_writes_the_old_tool_settings() {
    let root = Path::new(REPO_ROOT);
    // Untracked files too, so a case or a page written beside the change is read before it
    // is committed.
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let (mut pages, mut configs, mut case_read) = (Vec::new(), 0, false);
    let (mut used, mut found) = (BTreeSet::new(), Vec::new());
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let surface = match surface(path) {
            Some(surface @ (Surface::Page | Surface::Afk)) => surface,
            Some(Surface::Rust) | None => continue,
        };
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        match surface {
            Surface::Page => pages.push(path),
            Surface::Afk | Surface::Rust => configs += 1,
        }
        let lines = gone_tool_lines(path, surface, &text);
        if path == GONE_TOOL_CASE {
            for spelling in GONE_TOOL_SETTINGS.iter().chain([&GONE_TOOLS_ARGUMENT]) {
                let pins = lines.iter().any(|(_, line)| {
                    line.contains("// error: ") && gone_tool_settings(line).contains(spelling)
                });
                assert!(pins, "{path} no longer pins an error of {spelling}");
            }
            case_read = true;
            continue;
        }
        for (line, text) in lines {
            let allowed = GONE_TOOL_LINES
                .iter()
                .position(|(at, fragment)| *at == path && text.contains(fragment));
            match allowed {
                Some(entry) => {
                    used.insert(entry);
                }
                None => found.push(format!("{path}:{line}: {text}")),
            }
        }
    }
    for page in PAGES {
        assert!(
            pages.contains(page),
            "{page} was not read — is it still tracked?"
        );
    }
    assert!(
        configs > 1000,
        "only {configs} .afk files read — the walk is not reaching the tree"
    );
    assert!(case_read, "{GONE_TOOL_CASE} is not read — was it moved?");
    for (entry, (path, fragment)) in GONE_TOOL_LINES.iter().enumerate() {
        assert!(
            used.contains(&entry),
            "allowed line {path} {fragment:?} matches no line"
        );
    }
    assert!(
        found.is_empty(),
        "an agent's own tools are what allow gives and deny takes away (§9.1):\n{}",
        found.join("\n")
    );
}

#[test]
fn the_old_tool_settings_are_found_on_a_page_and_in_a_config() {
    let page = "# Agents\n\nScope one with `allowed_tools`.\n\n```afk\n\
                critic :: claude.agent(tools=[ \"Read\" ], allow=[ \"Bash(git *)\" ])\n\
                ```\n\nDisallowed_Tools went, my_allowed_tools and allowed_toolset stay.\n";
    assert_eq!(
        gone_tool_lines("docs/concepts.md", Surface::Page, page),
        [
            (3, "Scope one with `allowed_tools`.".to_owned()),
            (
                6,
                "critic :: claude.agent(tools=[ \"Read\" ], allow=[ \"Bash(git *)\" ])".to_owned()
            ),
            (
                9,
                "Disallowed_Tools went, my_allowed_tools and allowed_toolset stay.".to_owned()
            ),
        ]
    );
    let config = "a :: claude.agent(tools=[\"Read\"])\nb :: claude.agent(allow=TOOLS)\n\
                  // tools \"Read\" in a body, ~tools alone and tools= are not the argument\n\
                  c :: claude.agent(deny=[ \"Bash\" ]) // was ~disallowed_tools\n\
                  d :: claude.agent(tools=[ run_check ], allow=[ \"Read\" ])\n\
                  e :: claude.agent(tools=[ ])\n";
    assert_eq!(
        gone_tool_lines("x/y.afk", Surface::Afk, config)
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>(),
        [1, 4]
    );
    assert_eq!(
        gone_tool_settings("allowed_tools=[ ], disallowed_tools=[ ], tools=[ \"Read\" ]"),
        ["allowed_tools", "disallowed_tools", GONE_TOOLS_ARGUMENT]
    );
    // A longer name ending in `tools` is no `tools` list.
    assert_eq!(
        gone_tool_settings("allowed_tools=[\"Read\"]"),
        ["allowed_tools"]
    );
    // The spec's migration guide and decisions name the settings on purpose, and are not read.
    let spec = "## 9. Agents\n\nNo allowed_tools here.\n\n## 20. Migration guide\n\n\
                | `allowed_tools` | `allow` |\n";
    assert_eq!(
        gone_tool_lines(SPEC, Surface::Page, spec),
        [(3, "No allowed_tools here.".to_owned())]
    );
}

/// Whether a type's word starts at byte `at` of `line`: at the line's start, after a byte
/// that is neither a word's nor a `.`, or after a `\n` or `\t` escape, so a type inside an
/// escaped string is found too.
fn starts_type(line: &str, at: usize) -> bool {
    let bytes = line.as_bytes();
    match at.checked_sub(1).map(|i| bytes[i]) {
        None => true,
        Some(b'n' | b't') if at >= 2 && bytes[at - 2] == b'\\' => true,
        Some(byte) => !is_word_byte(byte) && byte != b'.',
    }
}

/// The [`CONTAINER_WORDS`] `line` writes, each once, in their order, each where a type's word
/// starts ([`starts_type`]).
fn container_words(line: &str) -> Vec<&'static str> {
    CONTAINER_WORDS
        .iter()
        .filter(|word| {
            line.match_indices(**word)
                .any(|(at, _)| starts_type(line, at))
        })
        .copied()
        .collect()
}

/// The map types `line` writes with one type in their brackets, `map[int]`, each as written,
/// those nested in another type included. One starts where a type's word does
/// ([`starts_type`]) and is `map[` with brackets that close on the line, whose content holds
/// no `"` and starts as a type does: a capitalised word, a primitive, `list[`, `map[`,
/// `result[`, `proc(`, `(`, `…`, or a package's type, `shared.Repo`. So an index, `m["a"]`,
/// `map[0]` or `seen.map[k]`, is none, and neither is a map with its key, `map[str, int]`.
fn one_type_maps(line: &str) -> Vec<String> {
    line.match_indices("map[")
        .filter(|(at, _)| starts_type(line, *at))
        .filter_map(|(at, _)| {
            let open = at + "map".len();
            let close = closing_bracket(line, open)?;
            let content = &line[open + 1..close];
            let one =
                !content.contains('"') && starts_as_type(content) && !has_top_level_comma(content);
            one.then(|| line[at..=close].to_owned())
        })
        .collect()
}

/// The byte where the `[` at byte `open` of `line` closes, on the line, or `None`.
fn closing_bracket(line: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, byte) in line.bytes().enumerate().skip(open) {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether `content`, what a map type's brackets hold, starts as a written type does.
fn starts_as_type(content: &str) -> bool {
    const PRIMITIVES: [&str; 6] = ["int", "float", "bool", "str", "string", "duration"];
    const OPENERS: [&str; 6] = ["list[", "map[", "result[", "proc(", "(", "…"];
    let word = content
        .bytes()
        .take_while(|byte| is_word_byte(*byte))
        .count();
    let capitalised = |text: &str| text.starts_with(|c: char| c.is_ascii_uppercase());
    capitalised(content)
        || PRIMITIVES.contains(&&content[..word])
        || OPENERS.iter().any(|opener| content.starts_with(opener))
        || (word > 0 && content[word..].strip_prefix('.').is_some_and(capitalised))
}

/// Whether `content` holds a `,` outside any bracket or parenthesis of its own: a map's key
/// and value, `str, list[int]`.
fn has_top_level_comma(content: &str) -> bool {
    let mut depth = 0usize;
    for byte in content.bytes() {
        match byte {
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// What [`container_word_lines`] reads in one file.
#[derive(Debug, Default)]
struct ContainerWords {
    /// The lines that write a [`CONTAINER_WORDS`] word as a type, as `(line, trimmed text)`.
    found: Vec<(usize, String)>,
    /// How many of [`CONTAINER_WORD_CASE`]'s lines write one where their markers expect it.
    pinned: usize,
    /// The [`CONTAINER_WORD_ALLOWED`] entries that let a line pass.
    allowed: BTreeSet<(&'static str, &'static str)>,
}

/// The [`CONTAINER_WORDS`] the file at `path` writes on `lines`, its numbered lines: a page's
/// as [`page_lines`] reads them, an `.afk` file's or a manifest's whole.
fn container_word_lines(path: &str, lines: Vec<(usize, String)>) -> ContainerWords {
    let mut read = ContainerWords::default();
    for (number, line) in lines {
        // The case's marker quotes the error, so only the code before it is read there.
        let (code, marker) = match line.find("// error") {
            Some(at) if path == CONTAINER_WORD_CASE => line.split_at(at),
            _ => (line.as_str(), ""),
        };
        let words = container_words(code);
        if words.is_empty() {
            continue;
        }
        let expected = words.iter().all(|word| {
            let word = word.trim_end_matches('[');
            let meant = word.to_ascii_lowercase();
            marker.contains(&format!("hint: write {meant}"))
        });
        let allowed = CONTAINER_WORD_ALLOWED
            .iter()
            .find(|(at, fragment)| *at == path && line.contains(fragment));
        if path == CONTAINER_WORD_CASE && expected {
            read.pinned += 1;
        } else if let Some(entry) = allowed {
            read.allowed.insert(*entry);
        } else {
            read.found.push((number, line.trim().to_owned()));
        }
    }
    read
}

/// What [`each_page_config_and_manifest`] read: each manual page's path, and how many `.afk`
/// files and plugin manifests.
#[derive(Debug, Default)]
struct Walked {
    pages: Vec<String>,
    configs: usize,
    manifests: usize,
}

impl Walked {
    /// Asserts the walk reached the whole tree: every page of [`PAGES`], and more `.afk` files
    /// and manifests than a walk that went astray would find.
    fn assert_whole(&self) {
        for page in PAGES {
            assert!(
                self.pages.iter().any(|read| read == page),
                "{page} was not read — is it still tracked?"
            );
        }
        assert!(
            self.configs > 1000,
            "only {} .afk files read — the walk is not reaching the tree",
            self.configs
        );
        assert!(
            self.manifests >= 10,
            "only {} afkd-plugin.toml files read — the walk is not reaching them",
            self.manifests
        );
    }
}

/// Hands each manual page, `.afk` file and plugin manifest the repository tracks to `each`, as
/// its path and its numbered lines: a page's as [`page_lines`] reads them, an `.afk` file's
/// or a manifest's whole. Returns what it read.
fn each_page_config_and_manifest(mut each: impl FnMut(&str, Vec<(usize, String)>)) -> Walked {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let mut walked = Walked::default();
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let surface = surface(path);
        let manifest = path.rsplit('/').next() == Some("afkd-plugin.toml");
        if !matches!(surface, Some(Surface::Page | Surface::Afk)) && !manifest {
            continue;
        }
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        let lines = if surface == Some(Surface::Page) {
            walked.pages.push(path.to_owned());
            page_lines(path, &text)
        } else {
            if manifest {
                walked.manifests += 1;
            } else {
                walked.configs += 1;
            }
            text.lines()
                .enumerate()
                .map(|(index, line)| (index + 1, line.to_owned()))
                .collect()
        };
        each(path, lines);
    }
    walked
}

#[test]
fn no_manual_page_afk_file_or_manifest_writes_a_capitalised_container_type() {
    let (mut pinned, mut allowed, mut found) = (None, BTreeSet::new(), Vec::new());
    let walked = each_page_config_and_manifest(|path, lines| {
        let read = container_word_lines(path, lines);
        if path == CONTAINER_WORD_CASE {
            pinned = Some(read.pinned);
        }
        allowed.extend(read.allowed);
        found.extend(
            read.found
                .into_iter()
                .map(|(line, text)| format!("{path}:{line}: {text}")),
        );
    });
    walked.assert_whole();
    // Two fields, an alias, a typed agent, a parameter, a return and json.decode's type in
    // brackets.
    assert!(
        pinned.is_some_and(|n| n >= 7),
        "{CONTAINER_WORD_CASE} was not read with its seven marked lines: {pinned:?}"
    );
    for (path, fragment) in CONTAINER_WORD_ALLOWED {
        assert!(
            allowed.contains(&(*path, *fragment)),
            "allowed line {path} {fragment:?} matches no line"
        );
    }
    assert!(
        found.is_empty(),
        "a list, a map and a result are list[T], map[K, V] and result[T, E] (§2.1), and \
         List, Map and Result are no types:\n{}",
        found.join("\n")
    );
}

#[test]
fn container_words_are_types_and_only_the_listed_quotes_pass() {
    for hit in [
        "x: List[str]",
        "-> Result[int, str]",
        r#""a\nMap[int]""#,
        "labels: List[…]",
        r#"type = "List[enum]""#,
    ] {
        assert!(!container_words(hit).is_empty(), "{hit:?} is not found");
    }
    for miss in [
        "list[str]",
        "kanban.List[str]",
        "`List`",
        "a List",
        "x.Map[k]",
        "MyList[0]",
        "result[int, str]",
    ] {
        assert!(container_words(miss).is_empty(), "{miss:?} is found");
    }
    let numbered = |text: &str| -> Vec<(usize, String)> {
        text.lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.to_owned()))
            .collect()
    };
    let case = "// `List` before a `[` is no type.\n\
                a: List[str] = [ ] // error: unknown type \"List\" // hint: write list\n\
                b: List[Map[int]] = [ ] // error: unknown type \"List\" // hint: write list\n\
                c: List[str] = [ \"日本\" ]\n";
    let read = container_word_lines(CONTAINER_WORD_CASE, numbered(case));
    assert_eq!(read.pinned, 1);
    assert_eq!(
        read.found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [3, 4]
    );
    // The same lines in any other file are found, markers and all.
    assert_eq!(
        container_word_lines("x/y.afk", numbered(case)).found.len(),
        3
    );
    let quote = "``declares setting `labels` on kind `issue` with type `List[str]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `list[str]` ``.";
    let page = format!("# Manifests\n\n{quote}\nA type is `List[str]` no more.\n");
    let read = container_word_lines("docs/plugins.md", page_lines("docs/plugins.md", &page));
    assert_eq!(
        read.found,
        [(4, "A type is `List[str]` no more.".to_owned())]
    );
    assert_eq!(read.allowed.len(), 1);
    let read = container_word_lines("docs/guide.md", page_lines("docs/guide.md", &page));
    assert_eq!(
        read.found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [3, 4]
    );
}

/// The functions of `std:list`, `std:map` and `std:str` that share a name with no prelude
/// function (§14.24, §14.25): each is called through its package, `list.contains(xs, x)` and
/// `map.delete(mut m, key)`, and a bare call of one is an unknown name.
const MOVED_PRELUDE: &[&str] = &[
    "contains",
    "sort",
    "reverse",
    "unique",
    "slice",
    "keys",
    "values",
    "has_key",
    "delete_key",
];

/// The one `.afk` file that writes them bare: the case that pins their unknown name, whose
/// every bare call is a marked error.
const MOVED_PRELUDE_CASE: &str =
    "crates/lang/tests/conformance/calls/a_moved_prelude_name_is_unknown.afk";

/// Each call `name(` of [`MOVED_PRELUDE`] that `line` writes bare, once per call, in the
/// order they stand: no `.` and no word byte comes before the name, so `list.sort(` and
/// `str.contains(` are a package's own and `my_keys(` is another name.
fn moved_prelude_calls(line: &str) -> Vec<&'static str> {
    let mut found: Vec<(usize, &'static str)> = Vec::new();
    for name in MOVED_PRELUDE {
        let call = format!("{name}(");
        for (at, _) in line.match_indices(&call) {
            let before = at.checked_sub(1).map(|i| line.as_bytes()[i]);
            if !before.is_some_and(|byte| byte == b'.' || is_word_byte(byte)) {
                found.push((at, name));
            }
        }
    }
    found.sort_unstable();
    found.into_iter().map(|(_, name)| name).collect()
}

#[test]
fn no_manual_page_or_afk_file_calls_a_moved_prelude_function() {
    let mut found = Vec::new();
    let walked = each_page_config_and_manifest(|path, lines| {
        // The case that pins the unknown name is read below.
        if path == MOVED_PRELUDE_CASE {
            return;
        }
        for (number, line) in lines {
            if !moved_prelude_calls(&line).is_empty() {
                found.push(format!("{path}:{number}: {}", line.trim()));
            }
        }
    });
    walked.assert_whole();
    // The case writes a bare call of each, and every one is a marked error.
    let case = std::fs::read_to_string(Path::new(REPO_ROOT).join(MOVED_PRELUDE_CASE))
        .unwrap_or_else(|e| panic!("cannot read {MOVED_PRELUDE_CASE}: {e}"));
    let mut pinned = BTreeSet::new();
    for (index, line) in case.lines().enumerate() {
        let calls = moved_prelude_calls(line);
        assert!(
            calls.is_empty() || line.contains("// error: unknown name"),
            "{MOVED_PRELUDE_CASE}:{}: a bare call that no marker claims: {}",
            index + 1,
            line.trim()
        );
        pinned.extend(calls);
    }
    assert_eq!(
        pinned.into_iter().collect::<Vec<_>>(),
        {
            let mut all = MOVED_PRELUDE.to_vec();
            all.sort_unstable();
            all
        },
        "{MOVED_PRELUDE_CASE} writes a bare call of each of them"
    );
    assert!(
        found.is_empty(),
        "`contains`, `sort`, `reverse`, `unique`, `slice`, `keys`, `values`, `has_key` and \
         `delete_key` are no prelude functions: call them as `list.contains(xs, x)`, \
         `map.keys(m)`, `str.slice(s, 0)` and `map.delete(mut m, key)` (§14.24, §14.25):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_bare_call_of_a_moved_function_is_found_and_a_package_s_own_is_not() {
    assert_eq!(moved_prelude_calls("n := keys(m)"), ["keys"]);
    assert_eq!(
        moved_prelude_calls("if !contains(xs, x) { delete_key(m, k) }"),
        ["contains", "delete_key"]
    );
    assert_eq!(
        moved_prelude_calls("`keys(m)` and (slice(xs, 0))"),
        ["keys", "slice"]
    );
    for kept in [
        "n := map.keys(m)",
        "a := str.contains(s, x)",
        "list.sort(xs) |> list.slice(0, to=2)",
        "map.delete(mut m, k)",
        "let my_keys(m) and values_of(m) and xs.values(m)",
        "keys and values are words, and so is sort",
        "// the reader sees did you mean \"list.sort()\"?",
    ] {
        assert!(
            moved_prelude_calls(kept).is_empty(),
            "{kept:?} is found: {:?}",
            moved_prelude_calls(kept)
        );
    }
    // A page is read as the gate reads one: fenced or not, outside the spec's decisions.
    let page = "# Maps\n\nRead them with `keys(m)`.\n\n```afk\nn := map.keys(m)\n```\n";
    let found: Vec<(usize, String)> = page_lines("docs/concepts.md", page)
        .into_iter()
        .filter(|(_, line)| !moved_prelude_calls(line).is_empty())
        .collect();
    assert_eq!(found, [(3, "Read them with `keys(m)`.".to_owned())]);
    let spec = "## 14. Library\n\nNo `sort(xs)`.\n\n## 22. Decisions\n\n| 99 | `sort(xs)` |\n";
    let found: Vec<usize> = page_lines(SPEC, spec)
        .into_iter()
        .filter(|(_, line)| !moved_prelude_calls(line).is_empty())
        .map(|(number, _)| number)
        .collect();
    assert_eq!(found, [3]);
}

/// The functions of `std:list` that call a proc on each item (§14.24): each is called through
/// its package, `list.map(xs, f)`, and `std:fn` holds `compose` and `partial` alone (§14.21).
const LIST_PROC_FUNCTIONS: [&str; 6] = ["map", "filter", "any", "all", "find", "sort_by"];

/// Each `fn.<name>` of [`LIST_PROC_FUNCTIONS`] that `line` writes, call or not, in the order
/// they stand: no word byte and no `.` comes before the `fn`, so `xfn.map` and `list.map` are
/// not found, and the whole identifier after the `.` is the name, so `fn.mapping`,
/// `fn.map_all` and `fn.compose` are not either.
fn fn_list_calls(line: &str) -> Vec<&'static str> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    for (at, _) in line.match_indices("fn.") {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        if before.is_some_and(|byte| byte == b'.' || is_word_byte(byte)) {
            continue;
        }
        let rest = &line[at + 3..];
        let end = rest
            .bytes()
            .position(|byte| !is_word_byte(byte))
            .unwrap_or(rest.len());
        if let Some(name) = LIST_PROC_FUNCTIONS
            .iter()
            .find(|name| **name == &rest[..end])
        {
            found.push(*name);
        }
    }
    found
}

#[test]
fn no_manual_page_or_afk_file_calls_a_list_function_through_fn() {
    let mut found = Vec::new();
    let walked = each_page_config_and_manifest(|path, lines| {
        for (number, line) in lines {
            if !fn_list_calls(&line).is_empty() {
                found.push(format!("{path}:{number}: {}", line.trim()));
            }
        }
    });
    walked.assert_whole();
    assert!(
        found.is_empty(),
        "`map`, `filter`, `any`, `all`, `find` and `sort_by` are `std:list`'s: call them as \
         `list.map(xs, f)` (§14.24), and `std:fn` holds `compose` and `partial` alone \
         (§14.21):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_list_function_called_through_fn_is_found_and_the_others_are_not() {
    assert_eq!(fn_list_calls("n := fn.map(xs, f)"), ["map"]);
    assert_eq!(
        fn_list_calls("fn.sort_by(fn.filter(xs, keep), age)"),
        ["sort_by", "filter"]
    );
    // A name with no call is found, and so is one a quote's `'s` follows.
    assert_eq!(fn_list_calls("`fn.filter`'s keep"), ["filter"]);
    assert_eq!(fn_list_calls("the bare fn.map"), ["map"]);
    assert_eq!(
        fn_list_calls("fn.any, fn.all and fn.find; (fn.any)"),
        ["any", "all", "find", "any"]
    );
    for kept in [
        "fn.mapping(xs)",
        "fn.map_all(xs)",
        "xfn.map(xs, f)",
        "_fn.find(xs, f)",
        "list.map(xs, f)",
        "afn.map and x.fn.map",
        "fn.compose(a, b) and fn.partial(p, x=1)",
        "each.map(xs, f)",
        "fn. map and fn.",
        "fn is the package",
    ] {
        assert!(
            fn_list_calls(kept).is_empty(),
            "{kept:?} is found: {:?}",
            fn_list_calls(kept)
        );
    }
    // A page is read as the gate reads one: fenced or not.
    let page = "# Lists\n\nCall `fn.filter(xs, keep)`.\n\n```afk\nn := list.map(xs, f)\n```\n";
    let found: Vec<(usize, String)> = page_lines("docs/concepts.md", page)
        .into_iter()
        .filter(|(_, line)| !fn_list_calls(line).is_empty())
        .collect();
    assert_eq!(found, [(3, "Call `fn.filter(xs, keep)`.".to_owned())]);
    // The spec's decisions, §22, keep the old name as history.
    let spec =
        "## 14. Library\n\nNo `fn.map(xs, f)`.\n\n## 22. Decisions\n\n| 99 | `fn.map(xs, f)` |\n";
    let found: Vec<usize> = page_lines(SPEC, spec)
        .into_iter()
        .filter(|(_, line)| !fn_list_calls(line).is_empty())
        .map(|(number, _)| number)
        .collect();
    assert_eq!(found, [3]);
}

/// What [`one_type_map_lines`] reads in one file.
#[derive(Debug, Default)]
struct OneTypeMaps {
    /// The lines that write a map type with one type, as `(line, trimmed text)`.
    found: Vec<(usize, String)>,
    /// The [`ONE_TYPE_MAP_ALLOWED`] entries that let a line pass.
    allowed: BTreeSet<(&'static str, &'static str)>,
}

/// The map types with one type the file at `path` writes on `lines`, its numbered lines, but
/// on a line that quotes their error.
fn one_type_map_lines(path: &str, lines: Vec<(usize, String)>) -> OneTypeMaps {
    let mut read = OneTypeMaps::default();
    for (number, line) in lines {
        if one_type_maps(&line).is_empty() || line.contains(ONE_TYPE_MAP_ERROR) {
            continue;
        }
        let entry = ONE_TYPE_MAP_ALLOWED
            .iter()
            .find(|(at, fragment)| *at == path && line.contains(fragment));
        match entry {
            Some(entry) => {
                read.allowed.insert(*entry);
            }
            None => read.found.push((number, line.trim().to_owned())),
        }
    }
    read
}

#[test]
fn no_manual_page_afk_file_or_manifest_writes_a_map_type_without_its_key() {
    let (mut allowed, mut found) = (BTreeSet::new(), Vec::new());
    let walked = each_page_config_and_manifest(|path, lines| {
        let read = one_type_map_lines(path, lines);
        allowed.extend(read.allowed);
        found.extend(
            read.found
                .into_iter()
                .map(|(line, text)| format!("{path}:{line}: {text}")),
        );
    });
    walked.assert_whole();
    for (path, fragment) in ONE_TYPE_MAP_ALLOWED {
        assert!(
            allowed.contains(&(*path, *fragment)),
            "allowed line {path} {fragment:?} matches no line"
        );
    }
    assert!(
        found.is_empty(),
        "a map's type names its key and its value, `map[K, V]` (§2.1):\n{}",
        found.join("\n")
    );
}

#[test]
fn one_type_maps_are_found_and_two_type_maps_pass() {
    for (hit, written) in [
        ("x: map[int]", "map[int]"),
        ("rows: list[map[str]] = [ ]", "map[str]"),
        ("pick[T] :: proc(m: map[T]) -> T?", "map[T]"),
        ("by: map[shared.Repo]?", "map[shared.Repo]"),
        ("labels: map[…]", "map[…]"),
        (r#""a\nmap[int]""#, "map[int]"),
        (r#"type = "map[Priority]""#, "map[Priority]"),
        ("m: map[str, map[int]]", "map[int]"),
        (
            "m: map[proc(a: int, b: str) -> 日本]",
            "map[proc(a: int, b: str) -> 日本]",
        ),
    ] {
        assert_eq!(one_type_maps(hit), [written], "{hit:?}");
    }
    for miss in [
        "map[str, int]",
        "counts: map[Target, list[map[str, int]]] = { }",
        r#"m := map["a"]"#,
        "map[0]",
        "map[i]",
        "x.map[k]",
        "cmap[cp]",
        "map[",
        "the map[ of nothing",
    ] {
        assert!(one_type_maps(miss).is_empty(), "{miss:?} is found");
    }
    let numbered = |text: &str| -> Vec<(usize, String)> {
        text.lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.to_owned()))
            .collect()
    };
    // A line that quotes the error passes; the refused manifest's line passes in its own file.
    let case = "seen: map[int] = { } // error: a map's type names its key and its value\n\
                seen: map[int] = { }\n\
                type = \"map[str]\"\n";
    let read = one_type_map_lines("x/y.afk", numbered(case));
    assert_eq!(
        read.found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [2, 3]
    );
    assert!(read.allowed.is_empty());
    let (path, _) = ONE_TYPE_MAP_ALLOWED[0];
    let read = one_type_map_lines(path, numbered(case));
    assert_eq!(
        read.found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(read.allowed.len(), 1);
}

#[test]
fn afkd_fire_added_to_a_doc_is_found() {
    let added = "Run `afkd fire develop` now.";
    let page = format!("# The CLI\n\n{added}\n\n```\nafkd run develop\n```\n");
    assert_eq!(
        hits("docs/cli.md", &page),
        vec![(3, "fire", added.to_owned())]
    );
    for path in [
        "README.md",
        "llms.txt",
        "examples/README.md",
        "docs/lang-design.md",
    ] {
        assert_eq!(
            hits(path, &page),
            vec![(3, "fire", added.to_owned())],
            "{path}"
        );
    }
    let config = format!("// {added}\nservice(manual) x {{}}\n");
    assert_eq!(
        hits("examples/gallery/01-x/daemon.afk", &config),
        vec![(1, "fire", format!("// {added}"))]
    );
    let source = format!("fn help() -> &'static str {{\n    \"{added}\"\n}}\n");
    assert_eq!(
        hits("crates/cli/src/x.rs", &source),
        vec![(2, "fire", added.to_owned())]
    );
    for (line, spelling) in [
        ("AFKD FIRE DEVELOP", "fire"),
        ("Fired at 09:00 · 日本語", "fired"),
        ("press t to force-fire it", "fire"),
    ] {
        assert_eq!(
            hits("docs/cli.md", line),
            vec![(1, spelling, line.to_owned())],
            "{line}"
        );
    }
}

#[test]
fn every_retired_spelling_is_found_whole_in_any_case() {
    for spelling in RETIRED_WORDS.iter().chain(OLD_FORMS) {
        let title = spelling[..1].to_ascii_uppercase() + &spelling[1..];
        let upper = spelling.to_ascii_uppercase();
        let text = format!(
            "first line, clean\n- a {spelling} here\n\n  {title} — 日本語 · ✓\nSET ({upper}\n"
        );
        // A page that does not gate the bare slot words, so `init {` is named once.
        assert_eq!(
            found("docs/concepts.md", &text),
            vec![
                (2, *spelling, format!("- a {spelling} here")),
                (4, *spelling, format!("{title} — 日本語 · ✓")),
                (5, *spelling, format!("SET ({upper}")),
            ],
            "{spelling}"
        );
    }
    // Inside a longer identifier a word is not one; a hyphen or a dot joins nothing.
    for miss in [
        "service_fire",
        "misfire",
        "workflow_id",
        "fireworks",
        "WorkflowKind",
        "run_workflows_x",
    ] {
        assert!(retired(miss).is_empty(), "{miss}");
    }
    assert_eq!(retired("force-fire"), ["fire"]);
    assert_eq!(retired("it fire."), ["fire"]);
    assert_eq!(retired("a run_workflow step"), ["run_workflow"]);
    // Each spelling is named once, however often the line holds it.
    assert_eq!(
        retired("fire, fire, workflows and fire"),
        ["fire", "workflows"]
    );
    assert_eq!(retired(""), [] as [&str; 0]);
}

#[test]
fn old_forms_are_code_shaped() {
    for (line, spelling) in [
        ("include \"shared.afk\"", "include \""),
        ("  init { $ make setup }", "init {"),
        ("cleanup {", "cleanup {"),
        ("    INIT {", "init {"),
    ] {
        assert_eq!(retired(line), [spelling], "{line}");
    }
    // English, and the slots now, are not the old forms.
    for line in [
        "include the file in your config",
        "on_start proc() {",
        "on_init {",
    ] {
        assert!(retired(line).is_empty(), "{line}");
    }
}

#[test]
fn a_bare_slot_word_is_found_in_a_crate_literal_and_the_cli_page() {
    let source = "fn f(service: &str, reason: &str) -> String {\n    \
                  format!(\"{service}: init faulted - {reason}\")\n}\n";
    assert_eq!(
        hits("crates/client/src/control.rs", source),
        vec![(2, "init", "{service}: init faulted - {reason}".to_owned())]
    );
    let wide = "cleanup failed (best-effort, ignored): 日本語 · ✓";
    assert_eq!(
        hits(
            "crates/engine/src/x.rs",
            &format!("const M: &str = \"{wide}\";\n")
        ),
        vec![(1, "cleanup", wide.to_owned())]
    );
    // Test code, a comment and a one-identifier literal (a wire or kind name) are not
    // text.
    for source in [
        "#[cfg(test)]\nmod tests {\n    const X: &str = \"init faulted\";\n}\n",
        "// init faulted, then cleanup\nfn f() {}\n",
        "const KIND: &str = \"init\";\n",
    ] {
        assert!(hits("crates/app/src/x.rs", source).is_empty(), "{source}");
    }
    // Whole words in any case; the slots now and longer identifiers are not the words.
    assert_eq!(
        slot_words("INIT FAULTED, Cleanup next"),
        ["init", "cleanup"]
    );
    for miss in [
        "on_start",
        "initial",
        "init_fault",
        "reinit",
        "cleanups",
        "",
    ] {
        assert!(slot_words(miss).is_empty(), "{miss}");
    }
    // On the page that quotes the runtime's messages, but not elsewhere, where the
    // words keep another sense.
    let quoted = "lunchbox.develop: init faulted - lunchbox.afk:8: command failed";
    assert_eq!(
        hits("docs/cli.md", quoted),
        vec![(1, "init", quoted.to_owned())]
    );
    for path in [
        "docs/concepts.md",
        "docs/language/reference.md",
        "examples/gallery/01-x/daemon.afk",
    ] {
        assert!(hits(path, quoted).is_empty(), "{path}");
    }
}

#[test]
fn a_fixed_form_is_not_a_mention_but_a_bare_word_beside_it_is() {
    for line in [
        "{\"fire\":true}",
        "    reply({\"fire\": False})",
        "see .github/workflows/ci.yml",
        "{\"FIRE\":true} and .GitHub/Workflows/",
    ] {
        assert!(retired(line).is_empty(), "{line}");
    }
    assert_eq!(retired("{\"fire\":true} — a bare fire"), ["fire"]);
    assert_eq!(
        retired(".github/workflows/ is where a workflow lives"),
        ["workflow"]
    );
}

#[test]
fn the_spec_names_retired_words_only_in_its_exempt_sections() {
    let spec = "# afk language\n\
                \n\
                ## 1. Overview\n\
                ### 1.3 Conventions\n\
                a fire in 1.3\n\
                ### 1.4 Vocabulary\n\
                a fire in 1.4\n\
                ## 19. Runtime semantics\n\
                a fire in 19\n\
                ## 20. Migration guide\n\
                a fire in 20\n\
                ```\n\
                ## 23. not a heading in a fence\n\
                a fire in a fence in 20\n\
                ```\n\
                ### 20.2 Mapping\n\
                a fire in 20.2\n\
                ### Unnumbered, still in 20\n\
                a fire under an unnumbered heading\n\
                ## 21. Checklist\n\
                ### 21.1 Steps\n\
                a fire in 21.1\n\
                ## 22. Decisions\n\
                a fire in 22\n\
                ## 23. Parked items\n\
                a fire in 23\n\
                ## 200. A section that is not 20\n\
                a fire in 200\n";
    let lines = |path| -> Vec<String> {
        hits(path, spec)
            .into_iter()
            .map(|(_, _, line)| line)
            .collect()
    };
    assert_eq!(
        lines(SPEC),
        [
            "a fire in 1.3",
            "a fire in 19",
            "a fire in 23",
            "a fire in 200"
        ]
    );
    // Only the spec has sections to exempt: another page is read whole.
    assert_eq!(lines("docs/cli.md").len(), 11);
}

#[test]
fn a_retires_column_is_exempt_but_the_rest_of_its_row_is_not() {
    let page = "## The core vocabulary\n\
                \n\
                | Term | What it names | Retires |\n\
                |------|---------------|---------|\n\
                | **run** (verb) | What a trigger does to a service. | \"fire\", \"force-fire\" |\n\
                | **proc** | Code called like a function, never a workflow. | workflow |\n\
                | **lane** | A queue · 日本語 | parallelism |\n\
                \n\
                | Term | Note |\n\
                |---|---|\n\
                | run | not a fire |\n\
                ```\n\
                | Term | Retires |\n\
                | run | fire |\n\
                ```\n";
    assert_eq!(
        hits("docs/glossary.md", page),
        vec![
            (
                6,
                "workflow",
                "| **proc** | Code called like a function, never a workflow. |          |"
                    .to_owned()
            ),
            (11, "fire", "| run | not a fire |".to_owned()),
            (14, "fire", "| run | fire |".to_owned()),
        ]
    );
}

#[test]
fn rust_text_is_its_non_test_string_literals() {
    let source = r##"// a fire in a comment
/// fired, in a doc comment
/* outer /* nested */ fire */
fn fire<'a>(x: &'a str) -> &'a str {
    let quote = '"';
    let tick = '\'';
    let kind = "fire";
    let help = "a run that fired";
    let wide = "日本語 · ✓ fires";
    let raw = r#"a "fire" quoted"#;
    let bytes = b"fired bytes";
    let joined = "x\nfire";
    let escaped = "\"fired\"";
    let wrapped = "first line, \
                   then a fire";
    'outer: loop { break 'outer; }
    x
}

#[cfg(test)]
mod tests {
    const X: &str = "a fire in a test";
}

#[cfg(test)]
fn helper() -> &'static str {
    "fired in a helper"
}

#[cfg(test)]
const LIST: [&str; 1] = ["fires in a const"];

#[cfg(test)]
#[path = "m.rs"]
mod m;

#[cfg(test)]
pub(crate) mod plain;

struct S {
    #[cfg(test)]
    field: u8,
}

fn after() -> &'static str {
    "the run that follows"
}
"##;
    let text = rust_text(source);
    assert_eq!(
        text.literals,
        [
            (8, "a run that fired"),
            (9, "日本語 · ✓ fires"),
            (10, "a \"fire\" quoted"),
            (11, "fired bytes"),
            (12, "x  fire"),
            (13, "  fired  "),
            (14, "first line, "),
            (15, "                   then a fire"),
            (46, "the run that follows"),
        ]
        .map(|(line, literal)| (line, literal.to_owned()))
    );
    assert_eq!(
        text.test_mods,
        [
            ("m".to_owned(), Some("m.rs".to_owned())),
            ("plain".to_owned(), None),
        ]
    );
    let lines: Vec<usize> = hits("crates/app/src/x.rs", source)
        .into_iter()
        .map(|(line, _, _)| line)
        .collect();
    assert_eq!(lines, [8, 9, 10, 11, 12, 13, 15]);
}

#[test]
fn test_modules_resolve_like_rustc() {
    let tracked: BTreeSet<&str> = [
        "crates/app/src/x.rs",
        "crates/app/src/foo/x.rs",
        "crates/engine/src/eval/tests.rs",
        "crates/engine/src/eval/inner/mod.rs",
        "crates/app/src/reconcile_matrix.rs",
    ]
    .into();
    for (declaring, name, path, expected) in [
        ("crates/app/src/lib.rs", "x", None, "crates/app/src/x.rs"),
        ("crates/app/src/main.rs", "x", None, "crates/app/src/x.rs"),
        (
            "crates/app/src/foo.rs",
            "x",
            None,
            "crates/app/src/foo/x.rs",
        ),
        (
            "crates/engine/src/eval/mod.rs",
            "tests",
            None,
            "crates/engine/src/eval/tests.rs",
        ),
        (
            "crates/engine/src/eval/mod.rs",
            "inner",
            None,
            "crates/engine/src/eval/inner/mod.rs",
        ),
        (
            "crates/app/src/reconcile.rs",
            "tests",
            Some("reconcile_matrix.rs"),
            "crates/app/src/reconcile_matrix.rs",
        ),
    ] {
        assert_eq!(
            module_file(declaring, name, path, &tracked),
            expected,
            "{declaring}: mod {name}"
        );
    }
    let untracked =
        std::panic::catch_unwind(|| module_file("crates/app/src/lib.rs", "gone", None, &tracked));
    assert!(untracked.is_err(), "an untracked test module must panic");
}

#[test]
fn only_the_manual_afk_files_and_crate_sources_are_scanned() {
    for (path, expected) in [
        ("docs/cli.md", Some(Surface::Page)),
        ("docs/glossary.md", Some(Surface::Page)),
        ("llms.txt", Some(Surface::Page)),
        ("README.md", Some(Surface::Page)),
        ("docs/lang-design.md", Some(Surface::Page)),
        ("examples/README.md", Some(Surface::Page)),
        (
            "examples/plugins/@examples/web_ui/README.md",
            Some(Surface::Page),
        ),
        ("x/y.afk", Some(Surface::Afk)),
        ("examples/gallery/01-x/daemon.afk", Some(Surface::Afk)),
        ("crates/app/src/a/b.rs", Some(Surface::Rust)),
        ("crates/app/src/lib.rs", Some(Surface::Rust)),
        ("docs/adr/0001.md", None),
        ("docs/agents/00-conventions.md", None),
        ("crates/tui/README.md", None),
        ("crates/cli/tests/cli.rs", None),
        ("crates/app/build.rs", None),
        ("tools/gate", None),
    ] {
        assert_eq!(surface(path), expected, "{path}");
    }
    for (path, gated) in [
        ("crates/app/src/lib.rs", true),
        ("docs/cli.md", true),
        ("docs/concepts.md", false),
        ("docs/language/reference.md", false),
        ("x/y.afk", false),
        ("crates/cli/tests/cli.rs", false),
    ] {
        assert_eq!(bare_slots(path), gated, "{path}");
    }
}

#[test]
fn an_allowed_line_is_allowed_only_in_its_file() {
    let (path, line) = ALLOWED_LINES[0];
    let text = format!("// header\n{line}\n");
    assert_eq!(hits(path, &text), [] as [(usize, &str, String); 0]);
    assert_eq!(found(path, &text), vec![(2, "fire", line.to_owned())]);
    assert_eq!(
        hits("examples/gallery/30-other/daemon.afk", &text),
        vec![(2, "fire", line.to_owned())]
    );
    assert_eq!(hits("README.md", &text), vec![(2, "fire", line.to_owned())]);
    let changed = line.replace("on fire.", "on fire!");
    let text = format!("// header\n{changed}\n");
    assert_eq!(hits(path, &text), vec![(2, "fire", changed)]);
}

/// Where the comment of a config's `line` starts, `//` at its start or after a space, or
/// `None`: a string's `https://` is no comment.
fn comment_start(line: &str) -> Option<usize> {
    line.match_indices("//")
        .map(|(at, _)| at)
        .find(|&at| line[..at].trim().is_empty() || line[..at].ends_with(' '))
}

/// The `~` arguments `code` writes at a call, each as the text from its `~` to its name's
/// end: `~name=value`, never `==`, or `~name` alone before a `,`, a `)` or the line's end, and
/// a grammar production of one ([`TILDE_ARGUMENT_GRAMMAR`]). In `comment`, any `~name` that is
/// no signature's `~name: T` or `~name := value`. A `~` inside a word, as a jitter range's
/// `1m~3m`, is none, nor is a `~` before no name.
fn tilde_arguments(code: &str, comment: bool) -> Vec<String> {
    let bytes = code.as_bytes();
    let grammar = TILDE_ARGUMENT_GRAMMAR
        .iter()
        .filter(|production| code.contains(**production))
        .map(|production| (*production).to_owned());
    grammar
        .chain(
            code.match_indices('~')
                .filter(|(at, _)| starts_word(code, *at))
                .filter_map(|(at, _)| {
                    let name_len = code[at + 1..]
                        .bytes()
                        .take_while(|&b| is_word_byte(b))
                        .count();
                    let starts = bytes.get(at + 1).copied();
                    if name_len == 0 || starts.is_some_and(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    let end = at + 1 + name_len;
                    let rest = code[end..].trim_start();
                    let at_call = if comment {
                        !rest.starts_with(':')
                    } else {
                        (rest.starts_with('=') && !rest.starts_with("=="))
                            || rest.is_empty()
                            || rest.starts_with([',', ')'])
                    };
                    at_call.then(|| code[at..end].to_owned())
                }),
        )
        .collect()
}

/// The lines of the file at `path`, a manual page or an `.afk` file as `surface` says, that
/// write a `~` argument at a call, as `(line, trimmed text)`, and how many lines of a
/// [`TILDE_ARGUMENT_CASES`] case write one where their marker expects its error; a comment
/// line of such a case says what it pins and is neither. A page is read as [`page_lines`]
/// reads it, but for a line that names the error; a config whole, its comments included.
fn tilde_argument_lines(path: &str, surface: Surface, text: &str) -> (Vec<(usize, String)>, usize) {
    let lines = match surface {
        Surface::Page => page_lines(path, text),
        Surface::Afk | Surface::Rust => text
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line.to_owned()))
            .collect(),
    };
    let case = TILDE_ARGUMENT_CASES.contains(&path);
    let (mut found, mut pinned) = (Vec::new(), 0);
    for (number, line) in lines {
        let written = match surface {
            Surface::Page if line.contains(TILDE_ARGUMENT_ERROR) => continue,
            Surface::Page | Surface::Rust => tilde_arguments(&line, false),
            Surface::Afk => {
                let (code, comment) = line.split_at(comment_start(&line).unwrap_or(line.len()));
                let mut written = tilde_arguments(code, false);
                written.extend(tilde_arguments(comment, true));
                written
            }
        };
        if written.is_empty() {
            continue;
        }
        let marked = line
            .split("// error: ")
            .skip(1)
            .filter(|error| error.starts_with(TILDE_ARGUMENT_ERROR))
            .count();
        // The marker quotes the error, and with it the `~` alone, which is not an argument.
        if case && marked > 0 {
            pinned += 1;
        } else if !(case && line.trim_start().starts_with("//")) {
            found.push((number, line.trim().to_owned()));
        }
    }
    (found, pinned)
}

#[test]
fn no_manual_page_or_afk_file_writes_a_tilde_at_a_call() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let (mut pages, mut configs, mut pinned, mut found) =
        (Vec::new(), 0, BTreeMap::new(), Vec::new());
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let surface = match surface(path) {
            Some(surface @ (Surface::Page | Surface::Afk)) => surface,
            Some(Surface::Rust) | None => continue,
        };
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        match surface {
            Surface::Page => pages.push(path),
            Surface::Afk | Surface::Rust => configs += 1,
        }
        let (lines, marked) = tilde_argument_lines(path, surface, &text);
        if TILDE_ARGUMENT_CASES.contains(&path) {
            pinned.insert(path, marked);
        }
        found.extend(
            lines
                .into_iter()
                .map(|(line, text)| format!("{path}:{line}: {text}")),
        );
    }
    for page in PAGES {
        assert!(
            pages.contains(page),
            "{page} was not read — is it still tracked?"
        );
    }
    assert!(
        configs > 1000,
        "only {configs} .afk files read — the walk is not reaching the tree"
    );
    for case in TILDE_ARGUMENT_CASES {
        assert!(
            pinned.get(case).is_some_and(|&n| n > 0),
            "{case} was not read with a line that pins its error: {:?}",
            pinned.get(case)
        );
    }
    assert!(
        found.is_empty(),
        "a call passes a named argument as name=value, the `~` is the signature's (§3.7):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_tilde_at_a_call_is_found_and_a_signature_is_not() {
    for (hit, written) in [
        ("_ = sh(\"x\", ~timeout=5m)", "~timeout"),
        ("f := fn.partial(comment, ~card)", "~card"),
        ("  ~model,", "~model"),
        ("  ~effort", "~effort"),
        ("with git.worktree(~repo = \"x\") {", "~repo"),
        ("arg = \"~\" IDENT [ \"=\" expr ] | expr ;", "\"~\" IDENT"),
        (
            "arg  = '~' identifier [ '=' expr ] | expr",
            "'~' identifier",
        ),
    ] {
        assert_eq!(tilde_arguments(hit, false), [written], "{hit:?}");
    }
    for miss in [
        "deploy :: proc(name: str, ~pause := 5s) {",
        "notify :: proc(~via: str, ~retries := 2)",
        "  ~into: str,",
        "every 1m~3m",
        "if ~a == b {",
        "paths \"~/src\"",
        "`~tools` takes procs",
        "param = [ \"~\" ] IDENT ( \":\" type | \":=\" expr ) ;",
        "jitter = DURATION \"~\" DURATION",
        "_ = sh(\"x\", timeout=5m)",
    ] {
        assert_eq!(tilde_arguments(miss, false), [] as [String; 0], "{miss:?}");
    }
    // A comment names an argument by its bare name, as a message does.
    assert_eq!(tilde_arguments("// hint: drop one ~card", true), ["~card"]);
    assert_eq!(
        tilde_arguments("// error: unexpected `~` // hint: proc(~at: int)", true),
        [] as [String; 0]
    );
    let config = "// `~card` is set: fn.partial(comment, ~card)\n\
                  f := fn.partial(comment, card=card) // was ~card\n\
                  g := link(\"https://example.com/~card\")\n\
                  h := sh(\"x\", ~timeout=5m) // error: a named argument takes no ~ // hint: write timeout=5m\n";
    let (found, pinned) = tilde_argument_lines("x/y.afk", Surface::Afk, config);
    assert_eq!(
        found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        [1, 2, 4]
    );
    assert_eq!(pinned, 0);
    // In a case that pins the error, its marked line is the error's and its comment line says
    // so; any other is found.
    let (found, pinned) = tilde_argument_lines(TILDE_ARGUMENT_CASES[0], Surface::Afk, config);
    assert_eq!(found.iter().map(|(line, _)| *line).collect::<Vec<_>>(), [2]);
    assert_eq!(pinned, 1);
    // A page reads its prose and its fences, but for a line that names the error; the spec's
    // decisions record the spelling they decided, and are not read.
    let page =
        "# Calls\n\nPass it as `~timeout=5m`.\n\n```afk\nwriter := claude.agent(~model)\n```\n\n\
                `~timeout=5m` is `a named argument takes no ~`.\n\nIts `~tools` takes procs.\n";
    assert_eq!(
        tilde_argument_lines("docs/concepts.md", Surface::Page, page)
            .0
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>(),
        [3, 6]
    );
    let spec =
        "## 6. Procs\n\n`sh(cmd, ~timeout=5m)`\n\n## 22. Decisions\n\n| 206 | `~timeout=5m` |\n";
    assert_eq!(
        tilde_argument_lines(SPEC, Surface::Page, spec).0,
        [(3, "`sh(cmd, ~timeout=5m)`".to_owned())]
    );
}

/// The calls that give a result where they gave an `E?` or an `afkd.Process_Result`, which a
/// config read off `nil` or `.error` (§5.4): the writes, the daemon calls, the `git` writes and
/// the calls that run a program.
const RESULT_CALLS: &[&str] = &[
    "fs.make_dir",
    "fs.write_file",
    "fs.remove_file",
    "fs.remove_dir",
    "fs.copy",
    "fs.move",
    "fs.append_file",
    "fs.symlink",
    "afkd.start",
    "afkd.stop",
    "afkd.restart",
    "afkd.run",
    "afkd.reload",
    "afkd.quit",
    "afkd.set_capacity",
    "afkd.reset_capacity",
    "git.checkout",
    "git.reset",
    "git.rebase",
    "git.add",
    "git.commit",
    "git.push",
    "git.clone",
    "sh",
    "exec",
    "git.fetch",
];

/// The std packages, `afkd` and the agent packages. A call `<leaf>.<name>(…)` off any other
/// lower-case leaf that no import of the scope binds but a plugin's is a plugin's action,
/// which gives a result too (§16.3).
const STD_LEAVES: &[&str] = &[
    "afkd", "bool", "claude", "codex", "csv", "env", "float", "fn", "fs", "git", "int", "io",
    "json", "list", "map", "math", "net", "os", "path", "re", "result", "rnd", "str", "test",
    "time",
];

/// The manual's lines that name an old failure read as the error that refuses it, as
/// `(path, fragment)`: each is allowed in its own file only, and must still be there.
const FAILURE_READ_LINES: &[(&str, &str)] = &[
    (
        SPEC,
        "It has no fields: `r.value` and `r.error` are load errors",
    ),
    (
        SPEC,
        "`r.error`, `r.code` and `r.stdout` read off the call's result are load errors",
    ),
    (
        SPEC,
        "so `ask critic(p).value`, `r.error`, `r.session` and `r.ok` are load errors",
    ),
    (
        "docs/language/reference.md",
        "for `err != nil` on a call's result, such as `err := fs.make_dir(p)`",
    ),
];

/// An old read of a failure (§5.4), which a call's `Err` and a `match` replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureRead {
    /// `<x>.error`, read off anything but a base named for an outcome, `outcome…`, the name the
    /// manual gives the one value that keeps its `error` (§12.6).
    ErrorField,
    /// `<x> == nil` or `<x> != nil` of a call's result, the local bound from the call or the
    /// call itself.
    NilCompare,
}

impl FailureRead {
    /// What a case's marker says of the read where the case pins its error.
    const fn expected(self) -> &'static str {
        match self {
            Self::ErrorField => "has no field \"error\"",
            Self::NilCompare => "values cannot be compared",
        }
    }
}

/// The identifier that ends right before byte `end` of `code`, blanks skipped, or `""`.
fn ident_before(code: &str, end: usize) -> &str {
    let head = code[..end].trim_end();
    let start = head
        .bytes()
        .rposition(|b| !is_word_byte(b))
        .map_or(0, |at| at + 1);
    &head[start..]
}

/// The leaves the imports of `scope` bind to a package that is no plugin, each under its `as`
/// name or its last path segment: a std package, `afkd` or an agent package to its own name,
/// read as that package's calls, and a package of the config's own to `None`. A plugin's,
/// `@scope/name`, is not among them.
fn package_leaves(scope: &[(usize, String)]) -> BTreeMap<String, Option<String>> {
    scope
        .iter()
        .flat_map(|(_, line)| line.split("import \"").skip(1))
        .filter_map(|rest| {
            let (path, after) = rest.split_once('"')?;
            if path.starts_with('@') {
                return None;
            }
            let name = path.rsplit([':', '/']).next()?;
            let leaf = match after.trim_start().strip_prefix("as ") {
                Some(alias) => alias
                    .trim_start()
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()?,
                None => name,
            };
            let std = path == "afkd" || ["std:", "ai:"].iter().any(|at| path.starts_with(at));
            Some((leaf.to_owned(), std.then(|| name.to_owned())))
        })
        .collect()
}

/// Whether a call of `callee`, a dotted name as written, gives a result where it gave an `E?`
/// or a process result: one of [`RESULT_CALLS`], under the name `packages` gives its leaf, or a
/// plugin's action, `<leaf>.<name>`, whose leaf is no std package and no package `packages`
/// holds.
fn gives_a_result(callee: &str, packages: &BTreeMap<String, Option<String>>) -> bool {
    let Some((leaf, action)) = callee.split_once('.') else {
        return RESULT_CALLS.contains(&callee);
    };
    match packages.get(leaf) {
        Some(Some(package)) => RESULT_CALLS.contains(&format!("{package}.{action}").as_str()),
        // A package of the config's own holds procs, not actions.
        Some(None) => false,
        None => {
            RESULT_CALLS.contains(&callee)
                || (!action.is_empty()
                    && !action.contains('.')
                    && leaf.starts_with(|c: char| c.is_ascii_lowercase())
                    && !STD_LEAVES.contains(&leaf))
        }
    }
}

/// The dotted name that ends right before byte `end` of `code`, as `fs.make_dir`, or `""`.
fn callee_before(code: &str, end: usize) -> &str {
    let head = &code[..end];
    let start = head
        .bytes()
        .rposition(|b| !(is_word_byte(b) || b == b'.'))
        .map_or(0, |at| at + 1);
    head[start..].trim_start_matches('.')
}

/// The locals `code` binds from a call that gives a result, `x := <call>(…)` or
/// `x = <call>(…)`, or from a `$` value, `x := $ …`.
fn result_bindings(code: &str, packages: &BTreeMap<String, Option<String>>) -> Vec<String> {
    let bytes = code.as_bytes();
    code.match_indices('=')
        .filter(|&(at, _)| {
            let before = at.checked_sub(1).map(|i| bytes[i]);
            let after = bytes.get(at + 1).copied();
            after != Some(b'=') && !before.is_some_and(|b| b"=!<>+-*/".contains(&b))
        })
        .filter_map(|(at, _)| {
            let name_end = if at > 0 && bytes[at - 1] == b':' {
                at - 1
            } else {
                at
            };
            let name = ident_before(code, name_end);
            let rest = code[at + 1..].trim_start();
            let bound = if rest.starts_with('$') {
                true
            } else {
                let len = rest
                    .bytes()
                    .take_while(|&b| is_word_byte(b) || b == b'.')
                    .count();
                rest[len..].starts_with('(') && gives_a_result(&rest[..len], packages)
            };
            (bound && !name.is_empty()).then(|| name.to_owned())
        })
        .collect()
}

/// The byte where the `(` that balances the `)` at byte `close` of `code` stands.
fn opening_paren(code: &str, close: usize) -> Option<usize> {
    let mut depth = 0usize;
    for at in (0..=close).rev() {
        match code.as_bytes()[at] {
            b')' => depth += 1,
            b'(' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The old failure reads `code` writes, given the locals its scope binds from a call that
/// gives a result and the packages its imports bind: every `.error` read off anything but an
/// outcome, and every nil comparison of such a local or such a call.
fn failure_reads(
    code: &str,
    bound: &BTreeSet<String>,
    packages: &BTreeMap<String, Option<String>>,
) -> Vec<FailureRead> {
    let bytes = code.as_bytes();
    let mut reads = Vec::new();
    for (at, _) in code.match_indices(".error") {
        if bytes.get(at + 6).copied().is_some_and(is_word_byte) {
            continue;
        }
        let base_end = match at.checked_sub(1).map(|i| bytes[i]) {
            // An item, `outcomes[0].error`, is read off its list.
            Some(b']') => code[..at].rfind('[').unwrap_or(at),
            _ => at,
        };
        if !ident_before(code, base_end).starts_with("outcome") {
            reads.push(FailureRead::ErrorField);
        }
    }
    for operator in ["== nil", "!= nil"] {
        for (at, _) in code.match_indices(operator) {
            if bytes
                .get(at + operator.len())
                .copied()
                .is_some_and(is_word_byte)
            {
                continue;
            }
            let head = code[..at].trim_end();
            let compared = if head.ends_with(')') {
                opening_paren(head, head.len() - 1)
                    .is_some_and(|open| gives_a_result(callee_before(head, open), packages))
            } else {
                let name = ident_before(code, at);
                let local = head.len() == name.len()
                    || head.as_bytes()[head.len() - name.len() - 1] != b'.';
                !name.is_empty() && local && bound.contains(name)
            };
            if compared {
                reads.push(FailureRead::NilCompare);
            }
        }
    }
    reads
}

/// The scopes a file's lines are read in, each a run of `(line, text)`: a page's fences one
/// each and its prose lines one each, as a fence binds what a later line of it compares; an
/// `.afk` file whole.
fn failure_read_scopes(path: &str, surface: Surface, text: &str) -> Vec<Vec<(usize, String)>> {
    let lines: Vec<(usize, String)> = match surface {
        Surface::Page => page_lines(path, text),
        Surface::Afk | Surface::Rust => {
            return vec![text
                .lines()
                .enumerate()
                .map(|(index, line)| (index + 1, line.to_owned()))
                .collect()];
        }
    };
    let (mut scopes, mut open, mut block) = (Vec::new(), None::<(char, usize)>, Vec::new());
    for (number, line) in lines {
        match (open, fence(&line)) {
            (None, Some(opened)) => {
                open = Some(opened);
                block = Vec::new();
            }
            (Some((mark, run)), Some((closing, len))) if closing == mark && len >= run => {
                open = None;
                scopes.push(std::mem::take(&mut block));
            }
            (Some(_), _) => block.push((number, line)),
            (None, None) => scopes.push(vec![(number, line)]),
        }
    }
    scopes
}

/// The lines of the file at `path`, a manual page or an `.afk` file as `surface` says, that
/// read a failure the old way, as `(line, trimmed text)`, but for a line whose marker, on it or
/// in the `// error-next` lines right above it, expects each read's error, and how many such
/// marked lines there are. A page is read as [`page_lines`] reads it, but for its
/// [`FAILURE_READ_LINES`]; a config whole, its comments included, a marker aside.
fn failure_read_lines(path: &str, surface: Surface, text: &str) -> (Vec<(usize, String)>, usize) {
    let (mut found, mut pinned) = (Vec::new(), 0);
    for scope in failure_read_scopes(path, surface, text) {
        let packages = package_leaves(&scope);
        let code_of = |line: &str| -> usize {
            ["// error", "// warning"]
                .iter()
                .filter_map(|marker| line.find(marker))
                .min()
                .unwrap_or(line.len())
        };
        let bound: BTreeSet<String> = scope
            .iter()
            .flat_map(|(_, line)| result_bindings(&line[..code_of(line)], &packages))
            .collect();
        for (index, (number, line)) in scope.iter().enumerate() {
            let code = &line[..code_of(line)];
            let reads = failure_reads(code, &bound, &packages);
            if reads.is_empty() {
                continue;
            }
            let above = scope[..index]
                .iter()
                .rev()
                .take_while(|(_, above)| above.trim_start().starts_with("// error-next"))
                .map(|(_, above)| above.as_str());
            let marker: String = above.chain([&line[code.len()..]]).collect();
            if reads.iter().all(|read| marker.contains(read.expected())) {
                pinned += 1;
            } else if !FAILURE_READ_LINES
                .iter()
                .any(|(at, fragment)| *at == path && line.contains(fragment))
            {
                found.push((*number, line.trim().to_owned()));
            }
        }
    }
    (found, pinned)
}

#[test]
fn no_manual_page_or_afk_file_reads_a_failure_off_nil_or_error() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}",
        root.display()
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let (mut pages, mut configs, mut pinned, mut found) = (Vec::new(), 0, 0, Vec::new());
    let mut used = BTreeSet::new();
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        let surface = match surface(path) {
            Some(surface @ (Surface::Page | Surface::Afk)) => surface,
            Some(Surface::Rust) | None => continue,
        };
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        match surface {
            Surface::Page => pages.push(path),
            Surface::Afk | Surface::Rust => configs += 1,
        }
        for (entry, (at, fragment)) in FAILURE_READ_LINES.iter().enumerate() {
            if *at == path && text.contains(fragment) {
                used.insert(entry);
            }
        }
        let (lines, marked) = failure_read_lines(path, surface, &text);
        pinned += marked;
        found.extend(
            lines
                .into_iter()
                .map(|(line, text)| format!("{path}:{line}: {text}")),
        );
    }
    for page in PAGES {
        assert!(
            pages.contains(page),
            "{page} was not read — is it still tracked?"
        );
    }
    assert!(
        configs > 1000,
        "only {configs} .afk files read — the walk is not reaching the tree"
    );
    assert!(
        found.is_empty(),
        "a call's failure is its result's Err, read with match or ok(…) ??, not off nil or .error \
         (§5.4):\n{}",
        found.join("\n")
    );
    // The cases that pin each old read's error: `.error` off a result, a reply, an error and a
    // process result, and a result compared with nil, bound and inline.
    assert!(
        pinned >= 10,
        "only {pinned} marked lines pin an old failure read's error"
    );
    for (entry, (path, fragment)) in FAILURE_READ_LINES.iter().enumerate() {
        assert!(
            used.contains(&entry),
            "allowed line {path} {fragment:?} matches no line"
        );
    }
}

#[test]
fn an_old_failure_read_is_found_on_a_page_and_in_a_config() {
    let config = "import \"afkd\"\nimport \"std:fs\"\nimport \"@test/kanban\" as board\n\
                  err := fs.make_dir(\"out\")\n\
                  if err != nil { fail(err.message) }\n\
                  r := $ make\n\
                  $ echo #{r.error.message}\n\
                  if sh(\"test -f x\").error == nil { }\n\
                  if git.push(\"origin\", \"main\") != nil { }\n\
                  moved := board.move_to(card, \"Done\")\n\
                  if moved == nil { }\n\
                  if outcome.error != nil { $ echo #{outcome.error.message} }\n\
                  name := env.get(\"X\")\n\
                  if name == nil { }\n\
                  found := list.find(cards, old)\n\
                  if found == nil { }\n\
                  if a.err == nil { }\n";
    assert_eq!(
        failure_read_lines("x/y.afk", Surface::Afk, config)
            .0
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>(),
        [5, 7, 8, 9, 11]
    );
    // An aliased std package's calls are std's, and a package of the config's own is no plugin.
    let packages = "import \"std:list\" as lists\nimport \"shared\"\n\
                    first := lists.find(cards, old)\nif first != nil { }\n\
                    lane := shared.lane_of(\"web\")\nif lane == nil { }\n\
                    import \"afkd\"; import \"std:fs\" as files\n\
                    err := files.read(p)\nif err == nil { }\n";
    assert_eq!(
        failure_read_lines("x/y.afk", Surface::Afk, packages).0,
        [] as [(usize, String); 0]
    );
    // A std package under another name is read as its own.
    let aliased = "import \"std:fs\" as files\nimport \"afkd\" as rt\n\
                   d := files.make_dir(p)\nif d != nil { }\n\
                   stopped := rt.stop(\"web\")\nif stopped == nil { }\n";
    assert_eq!(
        failure_read_lines("x/y.afk", Surface::Afk, aliased)
            .0
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>(),
        [4, 6]
    );
    // A case's marked line pins the error it expects, on the line or on the one above.
    let case = "err := fs.make_dir(\"out\")\n\
                if err != nil { } // error: result[nil, fs.Error] values cannot be compared\n\
                // error-next: result[str, claude.Error] has no field \"error\"\n\
                $ echo #{reply.error}\n\
                $ echo #{reply.error} // error: unknown name \"reply\"\n";
    let (found, pinned) = failure_read_lines("x/y.afk", Surface::Afk, case);
    assert_eq!(
        found,
        [(
            5,
            "$ echo #{reply.error} // error: unknown name \"reply\"".to_owned()
        )]
    );
    assert_eq!(pinned, 2);
    // A page binds in a fence, and a prose line on its own; its allowed lines and the spec's
    // decisions are not read.
    let page = "# Failures\n\nTest it with `r.error != nil`.\n\n```afk\nmade := fs.make_dir(p)\n\
                \n\nif made == nil { }\n```\n\nThen `made == nil` is fine here.\n";
    assert_eq!(
        failure_read_lines("docs/concepts.md", Surface::Page, page)
            .0
            .iter()
            .map(|(line, _)| *line)
            .collect::<Vec<_>>(),
        [3, 9]
    );
    let spec = "## 5. Types\n\nIt has no fields: `r.value` and `r.error` are load errors.\n\n\
                ## 22. Decisions\n\n| 166 | `r.error != nil` |\n";
    assert_eq!(
        failure_read_lines(SPEC, Surface::Page, spec).0,
        [] as [(usize, String); 0]
    );
}

/// The name the language is never called, matched whole in any case: afk is a language.
const NOT_A_DSL: &[&str] = &["dsl", "dsls"];

/// The tracked paths the DSL sweep does not read: the historical record, which keeps what was
/// true when it was written (the carve-out `config_manuals.rs`'s `SWEEP_EXEMPT` names), and
/// this file, which spells the word to forbid it.
const DSL_EXEMPT: &[&str] = &["docs/adr/", "crates/cli/tests/no_retired_words.rs"];

/// The lines of `text` that call the language a DSL, as `(line, trimmed text)`, each once: a
/// [`NOT_A_DSL`] word whole, as `\b` reads one, in any case.
fn dsl_lines(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !whole(&line.to_ascii_lowercase(), NOT_A_DSL).is_empty())
        .map(|(index, line)| (index + 1, line.trim().to_owned()))
        .collect()
}

#[test]
fn no_tracked_file_calls_the_language_a_dsl() {
    let root = Path::new(REPO_ROOT);
    let files = tracked();
    let (mut read, mut found) = (BTreeSet::new(), Vec::new());
    for path in files
        .iter()
        .filter(|path| !DSL_EXEMPT.iter().any(|exempt| path.starts_with(exempt)))
    {
        let bytes = match std::fs::read(root.join(path)) {
            Ok(bytes) => bytes,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        // An image or a certificate is not UTF-8, and holds no prose.
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for (line, text) in dsl_lines(&text) {
            found.push(format!("{path}:{line}: {text}"));
        }
        read.insert(path.as_str());
    }
    assert!(
        read.len() > 2000,
        "only {} text files read — the walk is not reaching the tree",
        read.len()
    );
    for path in [
        "docs/configuration.md",
        "crates/engine/src/lib.rs",
        "tools/vscode-afkd/CHANGELOG.md",
        "llms.txt",
    ] {
        assert!(
            read.contains(path),
            "{path} was not read — is it still tracked?"
        );
    }
    for exempt in DSL_EXEMPT {
        assert!(
            files.iter().any(|path| path.starts_with(exempt)),
            "DSL_EXEMPT names {exempt}, which no tracked path starts with — drop the entry"
        );
    }
    assert!(
        found.is_empty(),
        "afk is a language: call it the language (or the afk language), never a DSL; the \
         historical record under docs/adr/ is exempt:\n{}",
        found.join("\n")
    );
}

#[test]
fn dsl_is_found_whole_in_any_case_and_never_inside_a_name() {
    for line in [
        "# Configuration / DSL reference",
        "the dsl's day list",
        "Two DSLs",
        "see adr/0002-config-dsl-redesign.md",
        "there is no DSL/config knob",
        "日本語 · DSL ✓",
    ] {
        assert_eq!(
            dsl_lines(line),
            [(1, line.to_owned())],
            "{line:?} calls it a DSL"
        );
    }
    for line in [
        "dsl_keywords",
        "fn scope_from_dsl()",
        "BodyExceedsLimit",
        "NamedSlot",
        "a DSLR",
        "",
    ] {
        assert!(
            dsl_lines(line).is_empty(),
            "{line:?} does not call it a DSL"
        );
    }
    assert_eq!(
        dsl_lines("first\n  A DSL, or a dsl?  \nlast"),
        [(2, "A DSL, or a dsl?".to_owned())],
        "a line holding the word twice is reported once"
    );
}

/// The names of the language's versions, which no text a person reads uses: the language is
/// called 1, and what came before it, the language before 1.
const LANGUAGE_VERSIONS: [&str; 2] = ["v1", "v2"];

/// The tracked paths the version sweep does not read: the historical record, which keeps
/// what was true when it was written, and this file, which spells the words to forbid them.
const VERSION_EXEMPT: &[&str] = &["docs/adr/", "crates/cli/tests/no_retired_words.rs"];

/// The [`LANGUAGE_VERSIONS`] `line` writes as a word of their own, in any case. A token is
/// read between whitespace, less one opening `(`, then any closing `.,;:!?)` and a `'s`, so
/// `(v2)`, `V2.` and `v2's` are the word while `` `v2` ``, `"v2"`, `v2.1`, `load_v2` and
/// `api/v2/latest` are not. The version of the cgroup hierarchy, `cgroup v2`, is the
/// kernel's own name and is not the word either.
fn version_words(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut previous = String::new();
    for token in line.split_whitespace() {
        let word = token.strip_prefix('(').unwrap_or(token);
        let word = word.trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
        let word = word.strip_suffix("'s").unwrap_or(word);
        if LANGUAGE_VERSIONS.contains(&word.to_lowercase().as_str()) && previous != "cgroup" {
            found.push(word.to_owned());
        }
        previous = token.trim_start_matches('(').to_lowercase();
    }
    found
}

/// How the version sweep reads a tracked file.
#[derive(Clone, Copy)]
enum VersionRead {
    /// A page (`.md` or `llms.txt`), read whole.
    Page,
    /// An `.afk` file, read whole.
    Config,
    /// A Rust source, read by its comment part only, since its code names the plugin
    /// protocol's `PROTO_V2` and other identifiers that hold the word.
    Comments,
}

/// How the sweep reads the file at `path`, or `None` for a file it skips.
fn version_read(path: &str) -> Option<VersionRead> {
    match Path::new(path).extension().and_then(|ext| ext.to_str()) {
        Some("md") => Some(VersionRead::Page),
        Some("afk") => Some(VersionRead::Config),
        Some("rs") => Some(VersionRead::Comments),
        _ if path == "llms.txt" => Some(VersionRead::Page),
        _ => None,
    }
}

/// The lines of the file at `path` that write a version of the language, as `(line, trimmed
/// text)`, read as [`version_read`] says. A file the sweep skips has none.
fn version_lines(path: &str, text: &str) -> Vec<(usize, String)> {
    let Some(how) = version_read(path) else {
        return Vec::new();
    };
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let read = match how {
                VersionRead::Page | VersionRead::Config => Some(line),
                VersionRead::Comments => crate::no_card_names_in_comments::comment_part(line),
            };
            read.map(|read| (index + 1, read))
        })
        .filter(|(_, line)| !version_words(line).is_empty())
        .map(|(number, line)| (number, line.trim().to_owned()))
        .collect()
}

#[test]
fn no_text_names_a_version_of_the_language() {
    let root = Path::new(REPO_ROOT);
    let exempt = |path: &str| VERSION_EXEMPT.iter().any(|skip| path.starts_with(skip));
    let files = tracked();
    let (mut pages, mut configs, mut sources_read) = (0, 0, 0);
    let mut found = Vec::new();
    for path in files.iter().filter(|path| !exempt(path)) {
        let Some(how) = version_read(path) else {
            continue;
        };
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        match how {
            VersionRead::Page => pages += 1,
            VersionRead::Config => configs += 1,
            VersionRead::Comments => sources_read += 1,
        }
        for (line, text) in version_lines(path, &text) {
            found.push(format!("{path}:{line}: {text}"));
        }
    }
    assert!(
        pages > 50 && configs > 500 && sources_read > 150,
        "only {pages} pages, {configs} .afk files and {sources_read} Rust files read — the \
         walk is not reaching the tree"
    );
    // The literals outside test code are what the CLI prints.
    for (path, line, text) in sources().literals {
        if !version_words(&text).is_empty() {
            found.push(format!("{path}:{line}: {}", text.trim()));
        }
    }
    assert!(
        found.is_empty(),
        "the language is called 1, and what came before it the language before 1: never v1 \
         or v2; the historical record under docs/adr/ is exempt:\n{}",
        found.join("\n")
    );
}

#[test]
fn a_language_version_is_found_whole_and_cgroup_v2_is_not() {
    for line in [
        "the language v2.",
        "a v1 config",
        "(v2) syntax",
        "v2's checker",
        "V2 rules",
        "in v1!",
        "日本語 v2 ✓",
    ] {
        assert!(!version_words(line).is_empty(), "{line:?} names a version");
    }
    for line in [
        "cgroup v2 hierarchy",
        "(cgroup v1)",
        "\"v2 日本\"",
        "`v2` is a name",
        "api.example.com/v2/latest",
        "blog-v2",
        "v2.1.168",
        "load_v2",
        "DeployTargetV2",
        "",
    ] {
        assert!(version_words(line).is_empty(), "{line:?} is no version");
    }
    assert_eq!(
        version_words("v1 and V2, then v1."),
        ["v1", "V2", "v1"],
        "each is reported where it is written"
    );
    assert_eq!(
        version_lines("a.rs", "let v2 = 1; // not v1\nlet w = 2;\n"),
        [(1, "// not v1".to_owned())],
        "a Rust source is read by its comments"
    );
    assert_eq!(
        version_lines("a.toml", "v1 v2"),
        [] as [(usize, String); 0],
        "only pages, `.afk` files and Rust comments are read"
    );
}

/// The two Javadoc tags a proc's `///` lines took before they took a `Parameters:` block and a
/// `Returns` paragraph (§1.2): a line that writes one is plain text now, so nothing writes them.
const RETIRED_TAGS: &[&str] = &["@param", "@return"];

/// The tracked paths the tag sweep does not read: this file, which spells the tags to forbid
/// them.
const TAG_EXEMPT: &[&str] = &["crates/cli/tests/no_retired_words.rs"];

/// The lines of `text`, the file `path`, that write a retired tag, as `(line, trimmed text)`.
/// The spec's §22 is not read: its decision records keep what was true when each was written.
fn tag_lines(path: &str, text: &str) -> Vec<(usize, String)> {
    let mut decisions = false;
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if path == SPEC && line.starts_with("## ") {
            decisions = line.starts_with("## 22.");
        }
        if !decisions && RETIRED_TAGS.iter().any(|tag| line.contains(tag)) {
            found.push((index + 1, line.trim().to_owned()));
        }
    }
    found
}

#[test]
fn no_param_or_return_tag_anywhere() {
    let root = Path::new(REPO_ROOT);
    let files = tracked();
    let (mut read, mut found) = (BTreeSet::new(), Vec::new());
    for path in files.iter().filter(|path| {
        [".afk", ".md", ".rs", ".txt"]
            .iter()
            .any(|ext| path.ends_with(ext))
            && !TAG_EXEMPT.contains(&path.as_str())
    }) {
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        for (line, text) in tag_lines(path, &text) {
            found.push(format!("{path}:{line}: {text}"));
        }
        read.insert(path.as_str());
    }
    assert!(
        read.len() > 1000,
        "only {} files read — the walk is not reaching the tree",
        read.len()
    );
    for path in [
        "docs/lang-design.md",
        "docs/language/reference.md",
        "llms.txt",
        "crates/lang/src/doc.rs",
        "examples/gallery/30-procs-as-tools/daemon.afk",
    ] {
        assert!(
            read.contains(path),
            "{path} was not read — is it still tracked?"
        );
    }
    assert!(
        found.is_empty(),
        "a proc's description has a `Parameters:` block and a `Returns` paragraph, and no \
         `@param` or `@return` tag; only the spec's §22, the decision records, keeps them:\n{}",
        found.join("\n")
    );
}

#[test]
fn a_retired_tag_is_found_anywhere_but_in_the_decision_records() {
    // The probe: the scan is not vacuous, and it passes over §22 and nowhere else.
    let line = "/// @param name The make target.";
    for path in ["examples/a.afk", "docs/language/guide.md", SPEC] {
        assert_eq!(
            tag_lines(path, line),
            [(1, line.to_owned())],
            "{path} writes a tag"
        );
    }
    let spec = "## 21. Checklist\n\n@return in the checklist\n\n## 22. Decisions\n\n\
                | 211 | `@param` and `@return` |\n\n## 23. Parked\n\n@param again\n";
    assert_eq!(
        tag_lines(SPEC, spec),
        [
            (3, "@return in the checklist".to_owned()),
            (11, "@param again".to_owned())
        ]
    );
    assert_eq!(
        tag_lines("docs/language/guide.md", "/// Returns it.\n"),
        [] as [(usize, String); 0]
    );
}

/// What a jail was called before: an unknown name now (ADR-0069), so no page that teaches
/// the language and no config or case that is read as one writes it.
const SANDBOX_WORD: &str = "sandbox";

/// The pages of the language the retired word is searched on, beside every example.
const SANDBOX_PAGES: [&str; 2] = ["docs/language/reference.md", "docs/language/guide.md"];

/// The trees searched whole: the examples, the config contract corpus and the conformance
/// cases, by path and by bytes.
const SANDBOX_TREES: [&str; 3] = [
    "examples/",
    "crates/app/tests/fixtures/",
    "crates/lang/tests/conformance/",
];

/// The lines of `bytes`, read at the path `path`, that say [`SANDBOX_WORD`] in any case, as
/// `path:line`: line 0 for a path that says it.
fn sandbox_hits(path: &str, bytes: &[u8]) -> Vec<String> {
    let mut hits = Vec::new();
    if path.to_ascii_lowercase().contains(SANDBOX_WORD) {
        hits.push(format!("{path}:0"));
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    for (index, line) in text.lines().enumerate() {
        if line.contains(SANDBOX_WORD) {
            hits.push(format!("{path}:{}", index + 1));
        }
    }
    hits
}

#[test]
fn no_reference_guide_example_or_corpus_says_sandbox() {
    let root = Path::new(REPO_ROOT);
    let (mut pages, mut examples, mut corpus) = (0, 0, 0);
    let mut found = Vec::new();
    for path in tracked() {
        let is_example = path.starts_with(SANDBOX_TREES[0]);
        let is_corpus = SANDBOX_TREES[1..].iter().any(|tree| path.starts_with(tree));
        let is_page = SANDBOX_PAGES.contains(&path.as_str());
        if !(is_example || is_corpus || is_page) {
            continue;
        }
        let bytes = match std::fs::read(root.join(&path)) {
            Ok(bytes) => bytes,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        pages += usize::from(is_page);
        examples += usize::from(is_example);
        corpus += usize::from(is_corpus);
        found.extend(sandbox_hits(&path, &bytes));
    }
    assert_eq!(pages, 2, "the reference and the guide are both read");
    assert!(
        examples > 30,
        "only {examples} files under examples/ read — the walk is not reaching the tree"
    );
    assert!(
        corpus > 500,
        "only {corpus} corpus files read — the walk is not reaching the tree"
    );
    assert!(
        found.is_empty(),
        "a jail is called a jail; `sandbox` is an unknown name, and the reference, \
         the guide, the examples and the corpus do not say it:\n{}",
        found.join("\n")
    );
}

/// How a block was confined before `jailed` (decision 283): `with` entering a call of the
/// prelude's `jail`, an unknown name now.
const WITH_JAIL: &str = "with jail(";

/// The one case that writes it, to pin the unknown name it is.
const WITH_JAIL_PINNED: &str =
    "crates/lang/tests/conformance/scopes/with_jail_is_an_unknown_name.afk";

/// The lines of `bytes`, read at the path `path`, that open a `with` with a call of `jail`, as
/// `path:line`, in any case and however the words are spaced; none for the pinning case.
fn with_jail_hits(path: &str, bytes: &[u8]) -> Vec<String> {
    if path == WITH_JAIL_PINNED {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let spaced = line.split_whitespace().collect::<Vec<_>>().join(" ");
            spaced.contains(WITH_JAIL) || spaced.contains("with jail (")
        })
        .map(|(index, _)| format!("{path}:{}", index + 1))
        .collect()
}

#[test]
fn no_reference_guide_example_or_corpus_writes_with_jail() {
    let root = Path::new(REPO_ROOT);
    let mut found = Vec::new();
    let (mut pages, mut files) = (0, 0);
    for path in tracked() {
        let is_tree = SANDBOX_TREES.iter().any(|tree| path.starts_with(tree));
        let is_page = SANDBOX_PAGES.contains(&path.as_str());
        if !(is_tree || is_page) {
            continue;
        }
        let bytes = match std::fs::read(root.join(&path)) {
            Ok(bytes) => bytes,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        pages += usize::from(is_page);
        files += usize::from(is_tree);
        found.extend(with_jail_hits(&path, &bytes));
    }
    assert_eq!(pages, 2, "the reference and the guide are both read");
    assert!(
        files > 500,
        "only {files} files read — the walk is not reaching the trees"
    );
    assert!(
        root.join(WITH_JAIL_PINNED).is_file(),
        "the case that pins `with jail(…)` as an unknown name is gone: {WITH_JAIL_PINNED}"
    );
    assert!(
        found.is_empty(),
        "a block is confined by `jailed NAME {{ … }}`; `with jail(…)` is an unknown name, and \
         the reference, the guide, the examples and the corpus do not write it:\n{}",
        found.join("\n")
    );
}

#[test]
fn with_jail_is_found_in_any_case_and_only_the_pinning_case_may_write_it() {
    assert_eq!(
        with_jail_hits("examples/a.afk", b"x := 1\n  With Jail(box) {\n"),
        ["examples/a.afk:2"]
    );
    assert_eq!(
        with_jail_hits(
            "docs/language/guide.md",
            b"`with  jail (j) { \xe2\x80\xa6 }`\n"
        ),
        ["docs/language/guide.md:1"]
    );
    assert_eq!(
        with_jail_hits(
            "examples/a.afk",
            b"jailed box {\nwith env.vars({}) {\njail box\n"
        ),
        [] as [String; 0]
    );
    assert_eq!(
        with_jail_hits(WITH_JAIL_PINNED, b"with jail(box) {\n"),
        [] as [String; 0]
    );
}

#[test]
fn the_word_is_found_in_a_path_and_in_any_case() {
    assert_eq!(
        sandbox_hits("examples/a_Sandbox.afk", b"x :: Jail { }\nSANDBOX y\n"),
        ["examples/a_Sandbox.afk:0", "examples/a_Sandbox.afk:2"]
    );
    assert_eq!(
        sandbox_hits("examples/a.afk", b"a jail\n"),
        [] as [String; 0]
    );
}
