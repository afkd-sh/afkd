//! The `validate` findings card, composed: what each row says, apart from how the CLI writes
//! it. Every word comes from the config core's own accessors, so presentation only prints.
//! A composed [`ValidateCard`] is plain strings and counts, so it is also what `afkd @host
//! validate` sends: the daemon composes it off its own config and the client renders it
//! through the one local renderer, so byte-identity is structural. A broken plugin manifest
//! leads the card, since it is often why a row below says a kind is unknown. A v2 fault's
//! row carries its rendered block whole; every row carries its JSON object for
//! `--log-format json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use afkd_lang::{ConfigError, ConfigWarning, Finding};

use crate::runs::plural;
use crate::ValidationReport;

/// One row of the findings card: glyph, location, body, optional fix and include trail. Free
/// of config types, so it is the wire form too; served rows arrive in the daemon's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRow {
    /// The severity glyph: `✗` error, `⚠` warning.
    pub glyph: char,
    /// The `file:line` location.
    pub loc: String,
    /// The location-free statement of the fault.
    pub body: String,
    /// What to type, for a fault with a one-line fix; empty omits the `→` column.
    pub fix: String,
    /// The ` (included by <root>)` trail for a row from another file, trailing so it never
    /// disturbs the aligned columns.
    pub trail: String,
    /// A v2 fault's text block, written verbatim in place of the columns; empty otherwise.
    #[serde(default)]
    pub block: String,
    /// The row as one compact JSON diagnostic; a field a v1 row lacks is `null`.
    #[serde(default)]
    pub json: String,
}

/// A whole `validate` verdict, composed: the one input the renderer has, from either
/// transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateCard {
    /// The root config, as displayed: on a served card the daemon's path, the file it read.
    pub config_path: String,
    /// The findings, already interleaved in source order.
    pub rows: Vec<CardRow>,
    /// How many rows are errors: the verdict's count and the exit-code gate.
    pub n_errors: usize,
    /// How many of the rows are warnings.
    pub n_warnings: usize,
    /// Whether a fatal fault cut the scan short, so the counts and files are partial.
    pub stopped_early: bool,
    /// The file the invalid verdict names; meaningless with no errors.
    pub subject: String,
    /// How many distinct files carry errors.
    pub k_files: usize,
    /// The files the load read, as display strings: serde's `Path` serializer fails on
    /// non-UTF-8, and one lossy display keeps both transports identical.
    pub files: Vec<String>,
}

/// Composes the whole card for `report`, the validation of `root`: the single composer, local
/// and daemon-side alike.
#[must_use]
pub fn validate_card(root: &str, report: &ValidationReport) -> ValidateCard {
    let (subject, k_files) = verdict_subject(root, &report.errors);
    ValidateCard {
        config_path: root.to_owned(),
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

/// Merges errors and warnings into one list sorted stably by `(file, line)`, so ties keep
/// discovery order. Public for the CLI's row-level tests.
#[must_use]
pub fn card_rows(errors: &[Finding], warnings: &[ConfigWarning], root: &str) -> Vec<CardRow> {
    // The sort keys, kept beside the rows rather than on them.
    let mut rows: Vec<(CardRow, (String, usize))> =
        Vec::with_capacity(errors.len() + warnings.len());
    for e in errors {
        // A plugin manifest has no source position, so it sorts ahead of every config row
        // on an empty file key, the diagnosis order, with no include trail.
        let manifest = matches!(e.error, ConfigError::PluginManifest { .. });
        let file = e.file.display().to_string();
        let sort_key = match manifest {
            true => (String::new(), 0),
            false => (file.clone(), e.error.line().unwrap_or(0)),
        };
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

/// Past this many errors in one file, the text card prints one `... and N more` line. The
/// JSON form, the count and the wire card keep every finding.
pub const MAX_ERRORS_PER_FILE: usize = 200;

/// The line standing for a file's errors past the cap, shared with `afkd fmt`.
#[must_use]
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
        /// The file, as the lines above spell it.
        file: &'a str,
        more: usize,
    },
}

/// What the text card prints of `rows`: each file's errors past the cap give way to one
/// [`CardLine::More`] after its last row. Warnings are neither capped nor counted.
#[must_use]
pub fn card_lines(rows: &[CardRow]) -> Vec<CardLine<'_>> {
    // Each file's tally, and each row's file as an index into them, hashed once.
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

/// The file `row` names where it prints: a v2 block's headline, or the location.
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

/// A v1 row as the JSON diagnostic a v2 one is, filled with what the row knows.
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

/// The ` (included by <root>)` trail for a row from a file other than `root`.
fn trail_for(file: &str, root: &str) -> String {
    if file == root {
        String::new()
    } else {
        format!(" (included by {root})")
    }
}

/// A warning's `(file, line)` sort key, from its location; a missing line is `0`.
fn warning_sort_key(w: &ConfigWarning) -> (String, usize) {
    let loc = w.location();
    let (file, line) = split_loc(&loc);
    (file.to_owned(), line.unwrap_or(0))
}

/// A `file:line` location split on the last `:`; with no numeric line it is all file.
fn split_loc(loc: &str) -> (&str, Option<usize>) {
    match loc.rsplit_once(':') {
        Some((file, num)) if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => {
            (file, num.parse().ok())
        }
        _ => (loc, None),
    }
}

/// The verdict subject and the number of error-bearing files: the root when it has an error,
/// else the first error-bearing include, so a clean main config is never branded invalid.
fn verdict_subject(root: &str, errors: &[Finding]) -> (String, usize) {
    let mut files: Vec<String> = Vec::new();
    for e in errors {
        let file = e.file.display().to_string();
        if !files.iter().any(|f| f == &file) {
            files.push(file);
        }
    }
    let subject = if files.iter().any(|f| f == root) {
        root.to_owned()
    } else {
        files.first().cloned().unwrap_or_else(|| root.to_owned())
    };
    (subject, files.len())
}

/// The `✗ <subject>: invalid — N error(s)[ across K files][, M warning(s)]` verdict. After a
/// fatal bail the count is not exhaustive, so it says `(stopped early; fix and re-run)`
/// and omits the warnings.
#[must_use]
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

/// The `✓ <path>: valid` verdict line.
#[must_use]
pub fn valid_verdict(path: &str) -> String {
    format!("✓ {path}: valid")
}

/// The `Checked N files under <dir>:` header and one path per file: the closure the verdict
/// covered, relative to the root's directory (a file outside it absolute). Empty after a
/// fatal bail, since a partial closure is false confidence, and for a single file, which the
/// verdict already names.
#[must_use]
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

/// The card as the JSON document [`Meta::Validate`](crate::proto::Meta::Validate) carries. A
/// failed serialization degrades to one that fails to decode, never an empty card.
pub(crate) fn to_document(card: &ValidateCard) -> String {
    serde_json::to_string(card).unwrap_or_else(|_| String::from("null"))
}

/// Reads a served card back, or `None` for one this build cannot decode: an empty card would
/// render a false `✓ : valid`, so unlike its siblings this one never degrades to empty.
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
    fn card_lines_cap_each_files_errors_at_the_limit() {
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
        expected.push("... and 3 more in 媒体/a.afkd".to_owned());
        assert_eq!(lines, expected);
        // Every row is still on the card itself: only the printing caps.
        assert_eq!(rows.len(), MAX_ERRORS_PER_FILE + 6);

        // The edges: exactly the limit prints whole and one more collapses to a line of
        // one; warnings alone are never capped; and a path-located v1 fault's location is
        // the bare path, the same file a `file:line` row names, so both count against one
        // cap.
        let root = "/home/ops/.config/afkd/daemon.afkd";
        let v1 = "/home/ops/.config/afkd/afkd.conf";
        let at =
            |n: usize| -> Vec<Finding> { (1..=n).map(|line| lang_error(root, line)).collect() };
        let mut path_located: Vec<Finding> = (1..=MAX_ERRORS_PER_FILE)
            .map(|line| {
                err_finding(
                    v1,
                    ConfigError::UnknownKind {
                        role: "trigger".into(),
                        kind: format!("媒体-{line}"),
                        line,
                        suggestion: None,
                    },
                )
            })
            .collect();
        path_located.push(err_finding(
            v1,
            ConfigError::ReadMainConfig { path: v1.into() },
        ));
        let warnings: Vec<ConfigWarning> = (1..=60).map(|line| lang_warning(root, line)).collect();
        for (label, errors, warnings, root, len, more) in [
            (
                "at the limit",
                at(MAX_ERRORS_PER_FILE),
                &[][..],
                root,
                MAX_ERRORS_PER_FILE,
                None,
            ),
            (
                "one past",
                at(MAX_ERRORS_PER_FILE + 1),
                &[],
                root,
                MAX_ERRORS_PER_FILE + 1,
                Some("... and 1 more in daemon.afkd".to_owned()),
            ),
            ("warnings only", vec![], &warnings[..], root, 60, None),
            (
                "a path-located row",
                path_located,
                &[],
                v1,
                MAX_ERRORS_PER_FILE + 1,
                Some(more_errors_line(v1, 1)),
            ),
        ] {
            let lines = printed(&card_lines(&card_rows(&errors, warnings, root)));
            assert_eq!(lines.len(), len, "{label}");
            match more {
                Some(more) => assert_eq!(lines.last(), Some(&more), "{label}"),
                None => assert!(!lines.iter().any(|l| l.starts_with("... and")), "{label}"),
            }
        }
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
    fn every_row_kind_speaks_the_18_1_json_fields_it_has() {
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
    fn a_garbled_document_is_not_a_verdict() {
        // The failure this guards against: an unreadable document must never render as
        // `✓ <nothing>: valid`. Every degenerate shape the wire can hand a client — not JSON,
        // the wrong shape, empty, a null — resolves to "no answer", which the client reports
        // on stderr at exit 1 rather than printing a green verdict.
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
