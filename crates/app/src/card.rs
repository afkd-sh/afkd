//! The `validate` findings card, **composed** — the half of the surface that decides *what*
//! a row says, held apart from the half that decides how it is written.
//!
//! `afkd validate` prints one aligned card (ADR-0074): the errors (`✗`) and warnings (`⚠`) a
//! load raised, interleaved in source order, each row a location, a body, an optional `→ fix`
//! and an `(included by …)` trail. A broken plugin manifest (ADR-0082) leads the card: it has
//! no position in the config's source, and it is very often the reason a row below it says a
//! kind is unknown. Every word in it comes from the config core's **own**
//! accessors — [`Finding::location`]/[`card_message`](Finding::card_message)/
//! [`fix_note`](Finding::fix_note) and [`ConfigWarning::location`]/
//! [`card_body`](ConfigWarning::card_body)/[`card_fix`](ConfigWarning::card_fix) — which
//! presentation layers only print and never re-phrase.
//!
//! That contract is what lets this module exist. One step before any byte is written, a
//! [`ValidateCard`] is no longer a config type at all: it is plain strings and counts. So it
//! is also exactly the right thing to put on the wire, and `afkd @host validate` (ADR-0079
//! §2g) sends nothing else — the daemon composes the card off **its own** config here, the
//! client renders it through the one renderer a local `validate` uses, and byte-identity is
//! structural rather than asserted. Shipping the config core's
//! [`ConfigError`](afkd_lang::ConfigError) instead would mean deriving `Serialize` across a
//! crate that deliberately carries none, for a wire concern (`proto::NodeStatus`' reason,
//! applied one crate down).
//!
//! A config language v2 fault (ADR-0083) is the one row the config core cannot word as
//! columns: it is already rendered in the §18.1 shape — headline, source line, carets, hints —
//! so its row carries that block whole, and the renderer writes it as it is. Every row also
//! carries its §18.1 JSON object, the `--log-format json` form: v2's own for a v2 row, and the
//! same field set filled from what a v1 row knows for the rest.
//!
//! The writing half — the column widths, the glyph colours, the two sinks — stays in the CLI's
//! `render`, where every other terminal concern lives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use afkd_lang::{ConfigError, ConfigWarning, Finding};

use crate::runs::plural;
use crate::ValidationReport;

/// One row of the unified findings card, worded once by the config core: the severity
/// glyph, the `file:line` location, the located-free body, and the `→ fix` (empty when
/// the fault has no one-line fix).
///
/// The wire form too (ADR-0079 §2g): a row is already free of config types, so a remote
/// `validate` ships these rather than a serialized [`ConfigError`](afkd_lang::ConfigError).
/// The sort key is deliberately **not** a field — it orders the vector inside [`card_rows`]
/// and nothing downstream reads it, so a served card arrives in the order the daemon already
/// sorted it into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRow {
    /// The severity glyph: `✗` for an error, `⚠` for a warning. A `char`, so the wire
    /// spelling is the one-character string `"✗"`.
    pub glyph: char,
    /// The `file:line` location, left-aligned into the card's first column.
    pub loc: String,
    /// The location-free statement of the fault.
    pub body: String,
    /// What to type, for a fault that has a one-line fix; empty otherwise, and the renderer
    /// then omits the `→` column for that row.
    pub fix: String,
    /// The ` (included by <root>)` trail appended to the very end of the row when its
    /// file differs from the root config (empty otherwise) — trailing, so it never
    /// disturbs the aligned `loc`/`body`/`fix` columns.
    pub trail: String,
    /// The §18.1 text block of a config language v2 fault, ending in a newline, which the
    /// renderer writes verbatim in place of the aligned columns; empty for every other row.
    /// Defaulted on the wire, like `proto`'s additive fields.
    #[serde(default)]
    pub block: String,
    /// The row as one compact §18.1 JSON object — `file`, `line`, `col`, `end_line`,
    /// `end_col`, `severity`, `message`, `source`, `hints`, `notes` — for `--log-format
    /// json`. A field a v1 row has no value for is `null`.
    #[serde(default)]
    pub json: String,
}

/// A whole `validate` verdict, composed: the card's rows plus everything the verdict lines
/// below them are built from. The one thing both transports carry — a local `validate`
/// composes it in-process, a remote one decodes the daemon's — so the renderer has exactly one
/// input shape and cannot word one transport differently from the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateCard {
    /// The root config the verdict is about, as displayed. The **daemon's** path on a served
    /// card: it names the file that was actually read, which is the only honest subject.
    pub config_path: String,
    /// The findings, already interleaved in source order.
    pub rows: Vec<CardRow>,
    /// How many of the rows are errors — the verdict's own count, and the exit-code gate.
    pub n_errors: usize,
    /// How many of the rows are warnings.
    pub n_warnings: usize,
    /// Whether a fatal fault cut the scan short before EOF, so neither the counts nor
    /// [`files`](Self::files) are exhaustive.
    pub stopped_early: bool,
    /// The file the invalid verdict names — the root when it carries any error, else the
    /// first error-bearing include (see [`verdict_subject`]). Meaningless when
    /// `n_errors == 0`, where the verdict names `config_path` instead.
    pub subject: String,
    /// How many distinct files carry errors, for the verdict's ` across K files` clause.
    pub k_files: usize,
    /// The config files the load read — the root and its `include` closure, in discovery
    /// order, as **display strings** rather than `PathBuf`s: serde's `Path` serializer errors
    /// on a non-UTF-8 path, and routing both transports through the same lossy display keeps
    /// them identical on such a path instead of identical-only-for-UTF-8.
    pub files: Vec<String>,
}

/// Compose the whole card for `report`, the validation of the config at `root`.
///
/// The single composer: `main`'s local arm calls it on the report it just produced, and the
/// daemon calls it on the report it produced from its own disk. Everything the surface
/// prints — every row, both verdict lines and the checked-files listing — is derived from
/// what it returns and from nothing else.
pub fn validate_card(root: &str, report: &ValidationReport) -> ValidateCard {
    let (subject, k_files) = verdict_subject(root, &report.errors);
    ValidateCard {
        config_path: root.to_string(),
        rows: card_rows(&report.errors, &report.warnings, root),
        n_errors: report.errors.len(),
        n_warnings: report.warnings.len(),
        stopped_early: report.stopped_early,
        subject,
        k_files,
        files: report
            .files
            .iter()
            .map(|f| f.display().to_string())
            .collect(),
    }
}

/// Merge errors (`✗`) and warnings (`⚠`) into one source-sorted list of [`CardRow`]s.
/// Errors keep discovery order among themselves, then warnings; the stable sort by
/// `(file, line)` interleaves them by source position without disturbing ties.
///
/// Public because the CLI's own row-level unit tests drive it directly; production reaches it
/// through [`validate_card`].
pub fn card_rows(errors: &[Finding], warnings: &[ConfigWarning], root: &str) -> Vec<CardRow> {
    // `(file, line)` sort keys, alongside the rows they order: findings sort by source
    // position, ties keep discovery order (a stable sort). Kept local rather than carried on
    // the row — nothing past this function reads it, least of all the wire.
    let mut rows: Vec<(CardRow, (String, usize))> =
        Vec::with_capacity(errors.len() + warnings.len());
    for e in errors {
        // A plugin manifest has no position in the config's source at all — it is not the
        // root and not in its `include` closure (ADR-0082). So it sorts **ahead** of every
        // config row on an empty file key, which is both the diagnosis order (the
        // environment is broken before the config is read) and the order
        // `splice_manifest_faults` already put them in, and it carries **no**
        // `(included by …)` trail: nothing included it.
        let manifest = matches!(e.error, ConfigError::PluginManifest { .. });
        let file = e.file.display().to_string();
        let sort_key = match manifest {
            true => (String::new(), 0),
            false => (file.clone(), e.error.line().unwrap_or(0)),
        };
        // A v2 fault names no include either: a v2 tree has none.
        let (trail, block, json) = match &e.error {
            ConfigError::Lang { rendered, json, .. } => {
                (String::new(), rendered.clone(), json.clone())
            }
            _ => {
                let trail = match manifest {
                    true => String::new(),
                    false => trail_for(&file, root),
                };
                let line = e.error.line();
                (
                    trail,
                    String::new(),
                    v1_json(
                        &file,
                        line,
                        "error",
                        &e.error.card_message(),
                        &e.error.fix_note(),
                    ),
                )
            }
        };
        rows.push((
            CardRow {
                glyph: '✗',
                loc: e.location(),
                body: e.error.card_message(),
                fix: e.error.fix_note(),
                trail,
                block,
                json,
            },
            sort_key,
        ));
    }
    for w in warnings {
        let sort_key = warning_sort_key(w);
        let (trail, block, json) = match w {
            ConfigWarning::Lang { rendered, json, .. } => {
                (String::new(), rendered.clone(), json.clone())
            }
            _ => (
                trail_for(&sort_key.0, root),
                String::new(),
                v1_json(
                    &sort_key.0,
                    Some(sort_key.1),
                    "warning",
                    &w.card_body(),
                    &w.card_fix(),
                ),
            ),
        };
        rows.push((
            CardRow {
                glyph: '⚠',
                loc: w.location(),
                body: w.card_body(),
                fix: w.card_fix(),
                trail,
                block,
                json,
            },
            sort_key,
        ));
    }
    rows.sort_by(|a, b| a.1.cmp(&b.1));
    rows.into_iter().map(|(row, _)| row).collect()
}

/// Past this many errors in one file, the card prints one `... and N more in <file>` line
/// for the rest (lang-v2 §18.1). Only the text card is capped: `--log-format json`, the
/// verdict's count and the wire card keep every finding.
pub const MAX_ERRORS_PER_FILE: usize = 200;

/// The line that stands for a file's errors past [`MAX_ERRORS_PER_FILE`]: the one wording
/// both the config card and `afkd fmt` print.
pub fn more_errors_line(file: &str, more: usize) -> String {
    format!("... and {more} more in {file}")
}

/// One line of the text card, in print order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardLine<'a> {
    /// A row, printed as it is.
    Row(&'a CardRow),
    /// The [`more_errors_line`] for `file`, whose last `more` errors are not printed.
    More {
        /// The file, as the lines above spell it ([`shown_file`]).
        file: &'a str,
        more: usize,
    },
}

/// What the text card prints of `rows`, in order: every row, except that each file's
/// errors past the first [`MAX_ERRORS_PER_FILE`] give way to one [`CardLine::More`] after
/// the file's last row. Warnings are neither capped nor counted.
pub fn card_lines(rows: &[CardRow]) -> Vec<CardLine<'_>> {
    // Each file's tally — its error count, the index of its last row, and the errors
    // printed so far — and each row's file as an index into the tallies, so a row's file
    // is hashed once.
    let mut files: HashMap<&str, usize> = HashMap::new();
    let mut tallies: Vec<(usize, usize, usize)> = Vec::new();
    let mut file_of = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let next = tallies.len();
        let at = *files.entry(split_loc(&row.loc).0).or_insert(next);
        if at == next {
            tallies.push((0, 0, 0));
        }
        let (errors, last, _) = &mut tallies[at];
        *errors += usize::from(row.glyph == '✗');
        *last = i;
        file_of.push(at);
    }
    let mut lines = Vec::with_capacity(rows.len());
    for ((i, row), at) in rows.iter().enumerate().zip(file_of) {
        let (errors, last, printed) = &mut tallies[at];
        let keep = row.glyph != '✗' || {
            *printed += 1;
            *printed <= MAX_ERRORS_PER_FILE
        };
        if keep {
            lines.push(CardLine::Row(row));
        }
        if *last == i && *errors > MAX_ERRORS_PER_FILE {
            lines.push(CardLine::More {
                file: shown_file(row),
                more: *errors - MAX_ERRORS_PER_FILE,
            });
        }
    }
    lines
}

/// The file `row` names where it prints: a v2 row's block, in its `file:line:col:`
/// headline, which spells it from the config root; any other row, in its location.
fn shown_file(row: &CardRow) -> &str {
    let headline = row.block.lines().next().unwrap_or_default();
    let located = headline
        .split_once(": error: ")
        .or_else(|| headline.split_once(": warning: "))
        .map(|(located, _)| located);
    let path = located.and_then(|located| {
        let (rest, col) = located.rsplit_once(':')?;
        let (path, line) = rest.rsplit_once(':')?;
        let number = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
        (number(line) && number(col)).then_some(path)
    });
    path.unwrap_or_else(|| split_loc(&row.loc).0)
}

/// A v1 row as the §18.1 JSON object a v2 diagnostic is (`afkd_lang::Diagnostic::to_json`),
/// filled with what the row knows: its file, its line (`null` for a path-located fault), no
/// column or source line, its body as the message and its fix, when it has one, as the one
/// hint.
fn v1_json(file: &str, line: Option<usize>, severity: &str, message: &str, fix: &str) -> String {
    let hints: Vec<&str> = [fix].into_iter().filter(|fix| !fix.is_empty()).collect();
    serde_json::json!({
        "file": file,
        "line": line,
        "col": null,
        "end_line": null,
        "end_col": null,
        "severity": severity,
        "message": message,
        "source": null,
        "hints": hints,
        "notes": [],
    })
    .to_string()
}

/// The ` (included by <root>)` trail for a row whose source `file` differs from the
/// `root` config, else the empty string. Compared as displayed strings — both are the
/// concrete paths the walk used, so they match cleanly for a root fault and differ for
/// an included one.
fn trail_for(file: &str, root: &str) -> String {
    if file == root {
        String::new()
    } else {
        format!(" (included by {root})")
    }
}

/// The `(file, line)` sort key of a warning, parsed from its `file:line` location
/// (all warning variants render one). Splitting on the last `:` keeps a path that
/// itself contains none; a missing/non-numeric line degrades to `0`.
fn warning_sort_key(w: &ConfigWarning) -> (String, usize) {
    let loc = w.location();
    let (file, line) = split_loc(&loc);
    (file.to_string(), line.unwrap_or(0))
}

/// A row's `file:line` location as its file and line, split on the last `:` so a path that
/// itself contains none stays whole. A location with no numeric line, such as a
/// path-located fault's bare path, is all file.
fn split_loc(loc: &str) -> (&str, Option<usize>) {
    match loc.rsplit_once(':') {
        Some((file, num)) if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => {
            (file, num.parse().ok())
        }
        _ => (loc, None),
    }
}

/// The verdict subject and the number of distinct error-bearing files. The `subject`
/// is the `root` iff the root file has ≥1 error, else the first (source-order)
/// error-bearing file — so an include-only break names the include, never the clean
/// main config. `k` counts the distinct error-bearing files, in discovery order.
fn verdict_subject(root: &str, errors: &[Finding]) -> (String, usize) {
    let mut files: Vec<String> = Vec::new();
    for e in errors {
        let file = e.file.display().to_string();
        if !files.iter().any(|f| f == &file) {
            files.push(file);
        }
    }
    let subject = if files.iter().any(|f| f == root) {
        root.to_string()
    } else {
        files.first().cloned().unwrap_or_else(|| root.to_string())
    };
    (subject, files.len())
}

/// The `✗ <subject>: invalid — N error(s)[ across K files][, M warning(s)]` verdict (the
/// fault-count mirror of `✓ path: valid`). `subject` is the file the errors live in (the
/// root when it has any, else the first error-bearing include — [`verdict_subject`]), so
/// a clean main config that `include`s a broken file is never branded invalid. Singular/
/// plural per count; the ` across K files` clause appears only when `k_files > 1`. On a
/// `stopped_early` bail the count is **not** exhaustive (a fatal bail records exactly one
/// finding, so `k_files` is 1), so the ` (stopped early; fix and re-run)` suffix is
/// appended and the warnings clause omitted (Target B's shape, unchanged).
pub fn invalid_verdict(
    subject: &str,
    n_err: usize,
    m_warn: usize,
    stopped_early: bool,
    k_files: usize,
) -> String {
    let errs = format!("{n_err} error{}", plural(n_err));
    if stopped_early {
        format!("✗ {subject}: invalid — {errs} (stopped early; fix and re-run)")
    } else {
        let across = if k_files > 1 {
            format!(" across {k_files} files")
        } else {
            String::new()
        };
        let warns = format!("{m_warn} warning{}", plural(m_warn));
        format!("✗ {subject}: invalid — {errs}{across}, {warns}")
    }
}

/// The `✓ <path>: valid` verdict line — the single confirmation that the named config
/// parsed, resolved, and constructed cleanly (ADR-0010). Split out so its exact text
/// is assertable without capturing process stdout.
pub fn valid_verdict(path: &str) -> String {
    format!("✓ {path}: valid")
}

/// The `Checked N files under <dir>:` header and one indented path per file — the
/// include closure the verdict above actually covered, in walk order. Returns the strings
/// so a unit test pins them exactly.
///
/// `root_dir` is the root config's own directory: it is named **once** in the header, and
/// every file under it renders relative to it, so what varies between entries is what the
/// reader sees. A file outside that directory keeps its absolute path — a `../..`-heavy
/// relative path is worse than the full one — and a root with no nameable parent
/// (`validate a.conf`) falls back to the bare `Checked N files:` header with full paths,
/// since the under-a-dir form needs a directory to name.
///
/// Empty — no header, no list — in two cases, which is the listing's whole guard (it
/// belongs to `validate`'s verdict alone; `doctor` prints no closure at all):
///
/// - `stopped_early`: the walk never reached EOF and stopped following includes at the
///   bail, so `files` is a *partial* closure. Printing it as coverage would restate the
///   very false confidence this listing exists to remove.
/// - Fewer than two files: a single-file config's list would only repeat the verdict's
///   own path, so it renders exactly as it did before this listing existed.
///
/// Entries are never basenames: telling apart two same-named copies of a fragment is the
/// point of naming the closure at all, which is why the relative form keeps its
/// directories.
pub fn checked_files_lines(
    files: &[PathBuf],
    stopped_early: bool,
    root_dir: Option<&Path>,
) -> Vec<String> {
    if stopped_early || files.len() < 2 {
        return Vec::new();
    }
    let n = files.len();
    let dir = root_dir.filter(|d| !d.as_os_str().is_empty());
    let mut lines = match dir {
        Some(dir) => vec![format!("  Checked {n} files under {}:", dir.display())],
        None => vec![format!("  Checked {n} files:")],
    };
    lines.extend(files.iter().map(|f| {
        let shown = dir.and_then(|dir| f.strip_prefix(dir).ok()).unwrap_or(f);
        format!("    {}", shown.display())
    }));
    lines
}

/// The card as the compact JSON document [`Meta::Validate`](crate::proto::Meta::Validate)
/// carries. An object rather than a bare array so a later field has somewhere to land without
/// a version bump, and — like `runs::to_document` — a serialization that cannot fail in
/// practice degrades rather than propagating an error nobody could act on. The degradation is
/// a document that **fails to decode**, not an empty card: see [`from_document`].
pub(crate) fn to_document(card: &ValidateCard) -> String {
    serde_json::to_string(card).unwrap_or_else(|_| String::from("null"))
}

/// Read a served document back into a card, or `None` for one this build cannot decode.
///
/// Deliberately **not** its siblings' posture: `runs::from_document` and
/// `doctorclient::from_document` degrade a garbled document to an empty listing/report, which
/// each renders as an honest "nothing here". An empty *card* renders as `✓ : valid` — a false
/// green about a config nobody read — so an undecodable document is no answer at all here, and
/// the client reports it as one (ADR-0079 §2g).
pub(crate) fn from_document(json: &str) -> Option<ValidateCard> {
    serde_json::from_str::<ValidateCard>(json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::validation_fixture;
    use afkd_lang::ConfigError;

    /// One error [`Finding`] located in `file` — the shape the collecting load produces.
    fn err_finding(file: &str, error: ConfigError) -> Finding {
        Finding {
            file: PathBuf::from(file),
            error,
        }
    }

    /// A v2 error in `file` at `line`, rendered as the config language renders it: a
    /// multi-line block with a wide glyph ahead of its carets.
    fn lang_error(file: &str, line: usize) -> Finding {
        let shown = shown(file);
        err_finding(
            file,
            ConfigError::Lang {
                line,
                message: format!("unknown name \"sya{line}\""),
                rendered: format!(
                    "{shown}:{line}:9: error: unknown name \"sya{line}\"\n    \"媒体\" sya{line}\n         ^^^\n  hint: did you mean \"say\"?\n"
                ),
                json: "{}".into(),
            },
        )
    }

    /// `file` as a v2 block spells it: from the config root.
    fn shown(file: &str) -> &str {
        file.rsplit_once("afkd/").map_or(file, |(_, rest)| rest)
    }

    /// The warning a v2 load raises at `line` of `file`.
    fn lang_warning(file: &str, line: usize) -> ConfigWarning {
        ConfigWarning::Lang {
            file: PathBuf::from(file),
            line,
            message: "the run's scratch dir is bound automatically".into(),
            rendered: format!(
                "{}:{line}:3: warning: the run's scratch dir is bound automatically\n",
                shown(file)
            ),
            json: "{}".into(),
        }
    }

    /// What `lines` print, one entry each: a row's location, or the overflow line.
    fn printed(lines: &[CardLine<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| match line {
                CardLine::Row(row) => format!("{} {}", row.glyph, row.loc),
                CardLine::More { file, more } => more_errors_line(file, *more),
            })
            .collect()
    }

    #[test]
    fn card_lines_cap_errors_per_file() {
        // 203 errors in one file and two in another, found out of order, with a warning in
        // the first file past its 203rd error. By path, then line: the second file prints
        // whole, then the first prints 200 errors and its warning, then one line for the
        // other 3.
        let a = "/home/ops/.config/afkd/媒体/a.afkd";
        let b = "/home/ops/.config/afkd/b.afkd";
        let mut errors: Vec<Finding> = (1..=MAX_ERRORS_PER_FILE + 3)
            .rev()
            .map(|line| lang_error(a, line))
            .collect();
        errors.extend([lang_error(b, 7), lang_error(b, 2)]);
        let rows = card_rows(&errors, &[lang_warning(a, 210)], a);
        let lines = printed(&card_lines(&rows));
        let mut expected = vec![format!("✗ {b}:2"), format!("✗ {b}:7")];
        expected.extend((1..=MAX_ERRORS_PER_FILE).map(|line| format!("✗ {a}:{line}")));
        expected.push(format!("⚠ {a}:210"));
        // Named as the blocks above it name the file, from the config root.
        expected.push("... and 3 more in 媒体/a.afkd".to_string());
        assert_eq!(lines, expected);
        // Every row is still on the card itself: only the printing caps.
        assert_eq!(rows.len(), MAX_ERRORS_PER_FILE + 6);
    }

    #[test]
    fn card_lines_cap_only_past_the_limit() {
        // Exactly the limit prints whole; one more collapses to a line of one.
        let a = "/home/ops/.config/afkd/daemon.afkd";
        let at = |n: usize| -> Vec<Finding> { (1..=n).map(|line| lang_error(a, line)).collect() };
        let rows = card_rows(&at(MAX_ERRORS_PER_FILE), &[], a);
        let lines = card_lines(&rows);
        assert_eq!(lines.len(), MAX_ERRORS_PER_FILE);
        assert!(lines.iter().all(|line| matches!(line, CardLine::Row(_))));

        let rows = card_rows(&at(MAX_ERRORS_PER_FILE + 1), &[], a);
        let lines = card_lines(&rows);
        assert_eq!(lines.len(), MAX_ERRORS_PER_FILE + 1);
        assert_eq!(
            lines.last(),
            Some(&CardLine::More {
                file: "daemon.afkd",
                more: 1
            }),
            "{lines:?}"
        );
        // Warnings alone are never capped.
        let warnings: Vec<ConfigWarning> = (1..=60).map(|line| lang_warning(a, line)).collect();
        let rows = card_rows(&[], &warnings, a);
        assert_eq!(card_lines(&rows).len(), 60);
    }

    #[test]
    fn a_v1_path_located_row_counts_toward_its_files_cap() {
        // A path-located fault's location is the bare path, the same file a `file:line`
        // row names, so both count against one cap.
        let root = "/home/ops/.config/afkd/afkd.conf";
        let mut errors: Vec<Finding> = (1..=MAX_ERRORS_PER_FILE)
            .map(|line| {
                err_finding(
                    root,
                    ConfigError::UnknownKind {
                        role: "trigger".into(),
                        kind: format!("媒体-{line}"),
                        line,
                        suggestion: None,
                    },
                )
            })
            .collect();
        errors.push(err_finding(
            root,
            ConfigError::ReadMainConfig { path: root.into() },
        ));
        let rows = card_rows(&errors, &[], root);
        let lines = card_lines(&rows);
        assert_eq!(
            lines.last(),
            Some(&CardLine::More {
                file: root,
                more: 1
            }),
            "{lines:?}"
        );
    }

    #[test]
    fn a_v2_trees_errors_print_by_file_then_line() {
        // The load finds `zeta` before `alpha` (import order), and in `alpha` a resolver
        // error on line 3 before a lexer error on line 1: the card reads alpha 1, alpha 3,
        // the entry file, then zeta.
        let (dir, entry) = crate::testconfig::write_tree(&[
            (
                "daemon.afkd",
                "import \"zeta\"\nimport \"alpha\"\n\nENTRY :: nope_main\n",
            ),
            ("zeta/z.afkd", "ZETA :: nope_z\n"),
            ("alpha/a.afkd", "# 媒体\n\nALPHA :: nope_a\n"),
        ]);
        let report = crate::validate_report(&entry, &crate::ProviderRegistry::builtin());
        let at = |rel: &str, line: usize| format!("{}:{line}", dir.path().join(rel).display());
        let found: Vec<String> = report.errors.iter().map(Finding::location).collect();
        let index = |loc: String| found.iter().position(|f| *f == loc).expect("found");
        assert!(
            index(at("zeta/z.afkd", 1)) < index(at("alpha/a.afkd", 1)),
            "the load finds zeta first, so the card's order is its own: {found:#?}"
        );
        let root = entry.display().to_string();
        let card = validate_card(&root, &report);
        let locs: Vec<&str> = card.rows.iter().map(|row| row.loc.as_str()).collect();
        assert_eq!(
            locs,
            [
                at("alpha/a.afkd", 1),
                at("alpha/a.afkd", 3),
                at("daemon.afkd", 4),
                at("zeta/z.afkd", 1),
            ],
            "{:#?}",
            card.rows
        );
    }

    #[test]
    fn a_manifest_row_leads_the_card_and_carries_no_include_trail() {
        // ADR-0082: a broken manifest is not in the config's `include` closure, so it must
        // not claim to be — and it leads, because "this kind is unknown" is very often its
        // consequence. Over the realistic pair: the manifest path sorts *after* the config
        // path alphabetically, so a plain source-order sort would put the cause second.
        let manifest = "/home/ops/.config/afkd/plugins/zed/afkd-plugin.toml";
        let root = "/home/ops/.config/afkd/afkd.conf";
        assert!(root < manifest, "the fixture's whole point");
        let rows = card_rows(
            &[
                err_finding(
                    root,
                    ConfigError::UnknownKind {
                        role: "trigger".into(),
                        suggestion: None,
                        kind: "zed".into(),
                        line: 3,
                    },
                ),
                err_finding(
                    manifest,
                    ConfigError::PluginManifest {
                        path: manifest.into(),
                        problem:
                            "declares plugin protocol 4; this afkd requires manifest v2 (proto = 2)"
                                .into(),
                    },
                ),
                err_finding(
                    "/home/ops/.config/afkd/conf.d/媒体.conf",
                    ConfigError::UnknownKind {
                        role: "trigger".into(),
                        kind: "媒体-ingest".into(),
                        line: 9,
                        suggestion: None,
                    },
                ),
            ],
            &[],
            root,
        );
        assert_eq!(rows[0].loc, manifest, "the manifest row leads: {rows:?}");
        assert!(rows[0].trail.is_empty(), "nothing included it: {rows:?}");
        // …while a genuinely included file still trails, so the trail was suppressed for
        // the manifest alone rather than switched off.
        assert_eq!(rows[2].trail, format!(" (included by {root})"), "{rows:?}");
    }

    #[test]
    fn a_v2_row_carries_its_rendered_block_and_json_and_no_trail() {
        // A v2 fault is not in any include closure (a v2 tree has none), so it trails
        // nothing even when its file is not the root; its block and JSON are v2's own.
        let root = "/home/ops/.config/afkd/daemon.afkd";
        let rendered = "tools/媒体.afkd:4:5: error: unknown name \"sya\"\n    sya(\"héllo 日本\")\n    ^^^\n  hint: did you mean \"say\"?\n";
        let json = r#"{"file":"tools/媒体.afkd","line":4}"#;
        let rows = card_rows(
            &[err_finding(
                "/home/ops/.config/afkd/tools/媒体.afkd",
                ConfigError::Lang {
                    line: 4,
                    message: "unknown name \"sya\"".into(),
                    rendered: rendered.into(),
                    json: json.into(),
                },
            )],
            &[],
            root,
        );
        assert_eq!(rows[0].block, rendered);
        assert_eq!(rows[0].json, json);
        assert!(rows[0].trail.is_empty(), "{rows:?}");
        assert_eq!(rows[0].loc, "/home/ops/.config/afkd/tools/媒体.afkd:4");
    }

    #[test]
    fn a_v1_row_speaks_the_18_1_json_fields_it_has() {
        // `--log-format json` is one shape for every row: a v1 fault fills the §18.1 field
        // set with what it knows, a path-located one with a null line, and a row with no
        // fix carries no hint.
        let root = "/home/ops/.config/afkd/afkd.conf";
        let rows = card_rows(
            &[
                err_finding(
                    root,
                    ConfigError::UnknownKind {
                        role: "trigger".into(),
                        kind: "媒体-ingest".into(),
                        line: 9,
                        suggestion: Some("interval".into()),
                    },
                ),
                err_finding(root, ConfigError::ReadMainConfig { path: root.into() }),
            ],
            &[],
            root,
        );
        let parse = |row: &CardRow| -> serde_json::Value {
            serde_json::from_str(&row.json).expect("a row's json is one object")
        };
        let located = rows
            .iter()
            .find(|r| r.loc.ends_with(":9"))
            .expect("the line row");
        let located = parse(located);
        assert_eq!(located["file"], root);
        assert_eq!(located["line"], 9);
        assert_eq!(located["col"], serde_json::Value::Null);
        assert_eq!(located["severity"], "error");
        assert_eq!(
            located["message"],
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "媒体-ingest".into(),
                line: 9,
                suggestion: Some("interval".into()),
            }
            .card_message()
        );
        assert_eq!(located["hints"].as_array().map(Vec::len), Some(1));
        let missing = rows.iter().find(|r| r.loc == root).expect("the path row");
        let missing = parse(missing);
        assert_eq!(missing["line"], serde_json::Value::Null);
        assert!(rows.iter().all(|r| r.block.is_empty()), "{rows:?}");
    }

    #[test]
    fn verdict_subject_prefers_the_root_else_the_first_include() {
        // The root is the subject iff it has ≥1 error, else the first (source-order)
        // error-bearing file; `k` counts the distinct error-bearing files.
        let triggerless = |name: &str| ConfigError::UnknownKind {
            role: "trigger".into(),
            kind: name.into(),
            line: 1,
            suggestion: None,
        };
        // Root has an error ⇒ subject is the root, even with an include also broken.
        let (subject, k) = verdict_subject(
            "afkd.conf",
            &[
                err_finding("child.conf", triggerless("t")),
                err_finding("afkd.conf", triggerless("s")),
            ],
        );
        assert_eq!((subject.as_str(), k), ("afkd.conf", 2));
        // Root clean, one include broken ⇒ subject is that include, k == 1.
        let (subject, k) =
            verdict_subject("afkd.conf", &[err_finding("child.conf", triggerless("t"))]);
        assert_eq!((subject.as_str(), k), ("child.conf", 1));
    }

    #[test]
    fn every_field_of_a_card_survives_the_round_trip() {
        // Field-level fidelity over the shared adversarial fixture: an `include`d fault (so a
        // trail and a two-file subject cross), a row with no `→ fix`, a warning between two
        // errors, and a wide/unicode location. The e2e compares rendered bytes; the wire's own
        // losses are pinned here.
        let card = validation_fixture();
        let document = to_document(&card);
        assert_eq!(
            from_document(&document),
            Some(card),
            "the document is lossless"
        );
        assert!(
            !document.contains('\n'),
            "the wire spelling is compact: {document}"
        );
    }

    #[test]
    fn a_glyph_crosses_as_a_one_character_string() {
        // The wire spelling of a `char`, pinned: the daemon's document really does carry
        // `"glyph":"✗"` rather than a code point, so a hand-read frame in a daemon log is
        // legible and a future non-serde reader has a stable shape to expect.
        let card = validation_fixture();
        let document = to_document(&card);
        assert!(
            document.contains(r#""glyph":"✗""#) && document.contains(r#""glyph":"⚠""#),
            "both severities cross as their glyph: {document}"
        );
    }

    #[test]
    fn a_garbled_document_is_not_a_verdict() {
        // Every degenerate shape the wire can hand a client — not JSON, the wrong shape,
        // empty, a null — resolves to "no answer", which the client reports on stderr at exit
        // 1 rather than printing a green verdict.
        for garbage in [
            "{not json",
            r#"{"rows":[]}"#,
            "",
            "null",
            r#"{"config_path":"/etc/afkd.conf"}"#,
        ] {
            assert_eq!(from_document(garbage), None, "{garbage}");
        }
    }
}
