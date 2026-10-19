//! The run-corpus listing (`afkd runs`): which runs are on a daemon's disk, and how each
//! went.
//!
//! Every run persists a `trace.jsonl` and a `run.log` under `<state dir>/runs/<service>/<run>/`
//! (ADR-0068) and the daemon keeps no ring, so that directory tree *is* the durable record of
//! what a daemon has done. Until this command nothing named a run: `afkd trace` has to be told
//! which one, and `afkd status` carries counters but no run identity — so the only way to learn
//! a run id was to read the disk yourself, which works on the daemon's own host and nowhere
//! else.
//!
//! Three things shape the module:
//!
//! - **The reader is the existing one.** [`collect`] composes
//!   [`backfill::run_listing`](crate::backfill::run_listing), which is itself
//!   `recent_run_dirs` + `records_a_run` + `run_verdict` — the same three primitives the tree
//!   backfill, the boot activity seed and the info view's run counters run on. There is no
//!   parallel walk, so `runs`, `trace` and the dashboard cannot disagree about what a run is.
//! - **The `SERVICE` column is the on-disk segment**, not the `ns::name` an operator types.
//!   `name_segment` is deliberately not reversible (`afkd_lang::namespace`: a namespaced
//!   `a::b` and a flat service literally named `a.b` collapse onto one directory), so decoding
//!   would invent a name. It costs nothing: `name_segment` is idempotent, so the printed
//!   `<service>/<run>` pair is an `afkd trace` argument as-is — and it is the only spelling that
//!   can name an `instances auto` pool copy (`afkd.discuss.1`), which no config lists.
//! - **Nothing to list is a reason, never an empty table.** Each of the five ways a corpus can
//!   fail to produce rows is its own [`RunsError`] with its own sentence, printed to stderr at
//!   exit 1 — so a script reads a diagnosis rather than a header with nothing under it.
//!
//! The wire half (ADR-0079 §2d) is `Command::Runs` → `Meta::Runs`: the daemon resolves the query
//! against **its own** `runs_base` under the same [`RUNS_LIMIT`], serializes the rows through
//! [`to_document`], and the client renders them through the very same [`render_runs`] the local
//! arm uses. The daemon's clock rides on the frame, so every `WHEN` is computed in the answering
//! daemon's domain and this client never subtracts its own wall clock from another host's.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

use crate::backfill;
use crate::paths::{anchor_unset, Family};
use crate::status::human_duration;

/// How many runs a service lists by default, newest first — the bound both transports apply,
/// and the number `docs/cli.md` and the help screen interpolate rather than restate (so the
/// documented bound cannot drift from the code).
///
/// Twenty is a screenful: enough to reach past a morning's failures to the last good run,
/// short enough that a service running every five minutes does not bury the other services in
/// the all-services listing. A corpus is not pruned by afkd (`afkd::prune_runs` is a service,
/// not a verb), so the bound is the only thing standing between a year-old daemon and a
/// thousand-line table.
pub const RUNS_LIMIT: usize = 20;

/// The gutter between two rendered columns.
const GUTTER: usize = 2;

/// The cell for a figure the run dir does not record — an unstattable stamp, or the duration of
/// a run whose spine never closed.
const UNKNOWN: &str = "-";

/// The column headers, in order. `SERVICE` and `RUN` first because their concatenation is the
/// argument the operator retypes into `afkd trace`.
const HEADERS: [&str; 5] = ["SERVICE", "RUN", "WHEN", "TOOK", "OUTCOME"];

/// One listed run. Both the in-memory row and the wire row: the remote arm serializes exactly
/// what the local arm renders, so a field the wire drops is a field the two transports would
/// disagree about — which is what the parity assertion over [`to_document`] pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRow {
    /// The service's **on-disk segment** (`lunchbox.develop`, `afkd.discuss.1`).
    pub service: String,
    /// The run dir's name (`260905-101831-card-DW0mkCWQ-1`).
    pub run: String,
    /// When the run last wrote output, epoch ms in the **producing daemon's** clock domain; `0`
    /// when neither of its files could be stat'd, which renders as [`UNKNOWN`].
    pub at_ms: u64,
    /// The run's wall time, or `None` for a run whose spine never closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_ms: Option<u64>,
    /// Whether the run succeeded, or `None` for a run whose spine never closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
}

/// Why a run corpus could not be listed. Five distinct reasons rather than one empty table:
/// "this host has no afkd directory", "that daemon has never run anything", "you named a
/// service with no runs" and "you named a service that has only ever armed" are four different
/// things to do next, and a header with no rows under it says none of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunsError {
    /// No anchor is set (`$AFKD_HOME` / `$XDG_STATE_HOME` / `$HOME`), so there is no
    /// `<state dir>/runs` to walk.
    AnchorUnset,
    /// The anchor resolves but its `runs/` directory does not exist — a daemon that has never
    /// ran, or one whose `runs_dir` directive relocated the corpus (which this reader, like
    /// `trace` and the backfill, deliberately does not follow: it loads no config).
    NoRunsBase(PathBuf),
    /// A service was named and has no directory under the corpus.
    NoSuchService {
        /// The service as the operator spelled it.
        service: String,
        /// The directory that was looked for.
        path: PathBuf,
    },
    /// A service was named and has run dirs, but none of them recorded a run — a bare arming
    /// dir, or the `init`/`cleanup` lifecycle dir a reload persists. The same
    /// `records_a_run` filter the dashboard's `Last Activity` column applies.
    NoRecordedRuns {
        /// The service as the operator spelled it.
        service: String,
    },
    /// The corpus exists, but no service under it has a run to list.
    Empty(PathBuf),
}

impl fmt::Display for RunsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunsError::AnchorUnset => {
                write!(f, "{} to list a run corpus", anchor_unset(Family::State))
            }
            RunsError::NoRunsBase(base) => write!(f, "no run corpus at {}", base.display()),
            RunsError::NoSuchService { service, path } => write!(
                f,
                "no runs recorded for {service}: nothing at {}",
                path.display()
            ),
            RunsError::NoRecordedRuns { service } => {
                write!(f, "{service} has run dirs, but none recorded a run")
            }
            RunsError::Empty(base) => write!(f, "no runs recorded under {}", base.display()),
        }
    }
}

impl std::error::Error for RunsError {}

/// Fold a run corpus into the rows a listing prints: the newest `n` run-bearing runs of one
/// service, or of every service that has any.
///
/// A pure seam — the base is a parameter and the env read (`paths::state_dir`) lives in the
/// caller, the convention [`crate::runs_base`] and `tracefile::resolve_target` already set — so
/// the whole reason table below is testable against a temp corpus with no daemon and no home.
///
/// `service` is named as the operator knows it and encoded through `afkd_lang::name_segment`
/// before the lookup, so `lunchbox::develop` and `lunchbox.develop` are one query (the
/// encoding is idempotent). Ordering is grouped: services by their newest listed run, newest
/// first, ties broken by segment name; rows within a service newest first.
pub(crate) fn collect(
    runs_base: Option<&Path>,
    service: Option<&str>,
    n: usize,
) -> Result<Vec<RunRow>, RunsError> {
    let base = runs_base.ok_or(RunsError::AnchorUnset)?;
    if !base.is_dir() {
        return Err(RunsError::NoRunsBase(base.to_path_buf()));
    }
    let Some(service) = service else {
        // Every service with a corpus. A service whose dirs recorded no run is **absent**,
        // not present with zero rows — the same filter the named query turns into a reason.
        let mut groups: Vec<Vec<RunRow>> = backfill::service_segments(base)
            .into_iter()
            .map(|segment| rows_for(base, &segment, n))
            .filter(|rows| !rows.is_empty())
            .collect();
        if groups.is_empty() {
            return Err(RunsError::Empty(base.to_path_buf()));
        }
        // Each group is already newest-first, so its head is the service's newest run.
        groups.sort_by(|a, b| {
            b[0].at_ms
                .cmp(&a[0].at_ms)
                .then_with(|| a[0].service.cmp(&b[0].service))
        });
        return Ok(groups.concat());
    };
    let segment = afkd_lang::name_segment(service);
    let dir = base.join(&segment);
    if !dir.is_dir() {
        return Err(RunsError::NoSuchService {
            service: service.to_string(),
            path: dir,
        });
    }
    let rows = rows_for(base, &segment, n);
    if rows.is_empty() {
        return Err(RunsError::NoRecordedRuns {
            service: service.to_string(),
        });
    }
    Ok(rows)
}

/// One service segment's rows, newest first — [`backfill::run_listing`] mapped onto the wire
/// shape, with the absolute stamp flattened to epoch ms (`0` when the dir had none, which
/// renders as [`UNKNOWN`] rather than as a 1970 age).
fn rows_for(base: &Path, segment: &str, n: usize) -> Vec<RunRow> {
    backfill::run_listing(&base.join(segment), n)
        .into_iter()
        .map(|entry| RunRow {
            service: segment.to_string(),
            run: entry.run,
            at_ms: entry
                .at
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis() as u64),
            took_ms: entry.verdict.map(|(_, elapsed_ms)| elapsed_ms),
            ok: entry.verdict.map(|(succeeded, _)| succeeded),
        })
        .collect()
}

/// A rendered run listing — the lines `afkd runs` prints. Rendering-agnostic so the CLI owns
/// the terminal and this stays unit-testable, the [`StatusReport`](crate::StatusReport) shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunsReport {
    /// The lines to print: the column header, then one per run — preceded, for a listing that
    /// came off the wire, by one line naming the daemon that answered.
    pub lines: Vec<String>,
}

/// Render rows into the table both transports print (ADR-0079 §2d's parity rule: one renderer,
/// two transports). `now_ms` is the clock the `WHEN` column is computed against — the local
/// arm's own, or the **answering daemon's** for a listing that crossed a wire.
///
/// Column widths are measured from the rows in terminal cells (`unicode-width`), so a CJK or
/// emoji-bearing service segment does not shear the columns to its right. Neither the
/// `SERVICE` nor the `RUN` cell is ever elided: a shortened run id is not an argument
/// `afkd trace` accepts, and the pair those two columns spell is the whole point of the table.
///
/// `endpoint` names the daemon that answered when the rows came off the wire, and buys exactly
/// one extra line at the top — `render_status`'s `who` posture: the table itself is one
/// document rendered one way on both transports.
pub fn render_runs(rows: &[RunRow], now_ms: u64, endpoint: Option<&str>) -> RunsReport {
    let body: Vec<[String; 5]> = rows.iter().map(|row| cells(row, now_ms)).collect();
    let mut lines = Vec::with_capacity(body.len() + 2);
    if let Some(endpoint) = endpoint {
        let services: BTreeSet<&str> = rows.iter().map(|row| row.service.as_str()).collect();
        lines.push(format!(
            "afkd@{endpoint}: {} run{} across {} service{}",
            rows.len(),
            plural(rows.len()),
            services.len(),
            plural(services.len()),
        ));
    }
    lines.extend(table(&HEADERS, &body));
    RunsReport { lines }
}

/// `headers` and `rows` as aligned lines, the header first — the table `afkd runs` and
/// `afkd plugins` both print. Widths are measured in terminal cells (`unicode-width`), so a
/// CJK or emoji-bearing cell does not shear the columns to its right.
pub(crate) fn table(headers: &[&str; 5], rows: &[[String; 5]]) -> Vec<String> {
    let mut widths = headers.map(UnicodeWidthStr::width);
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    std::iter::once(padded(&headers.map(String::from), &widths))
        .chain(rows.iter().map(|row| padded(row, &widths)))
        .collect()
}

/// One row's five cells, in [`HEADERS`] order.
fn cells(row: &RunRow, now_ms: u64) -> [String; 5] {
    [
        row.service.clone(),
        row.run.clone(),
        match row.at_ms {
            0 => UNKNOWN.to_string(),
            at_ms => format!("{} ago", human_duration(now_ms.saturating_sub(at_ms))),
        },
        row.took_ms
            .map_or_else(|| UNKNOWN.to_string(), human_duration),
        match row.ok {
            Some(true) => "ok",
            Some(false) => "failed",
            // A run whose root never closed: in flight, or a daemon that went away mid-run.
            // It lists — it is exactly the run an operator most wants to `trace`.
            None => "unfinished",
        }
        .to_string(),
    ]
}

/// Join `cells` into one line, each padded to its column's width plus the gutter. The last
/// column is written bare, so no line carries trailing blanks.
fn padded(cells: &[String; 5], widths: &[usize; 5]) -> String {
    let mut line = String::new();
    for (index, cell) in cells.iter().enumerate() {
        line.push_str(cell);
        if index + 1 < cells.len() {
            line.push_str(&" ".repeat(widths[index].saturating_sub(cell.width()) + GUTTER));
        }
    }
    line
}

/// The plural `s` for a count, so the wire header reads `1 run across 1 service`.
pub(crate) fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The rows as the compact JSON document [`Meta::Runs`](crate::proto::Meta::Runs) carries. An
/// object rather than a bare array so a later field has somewhere to land without a version
/// bump; the daemon's clock is **not** in it — that rides on the frame, as it does for
/// `Meta::Status`, so there is one place a reader looks for it.
pub(crate) fn to_document(rows: &[RunRow]) -> String {
    serde_json::to_string(&Document {
        rows: rows.to_vec(),
    })
    .unwrap_or_else(|_| String::from(r#"{"rows":[]}"#))
}

/// Read a served document back into rows, degrading a garbled one to an **empty** listing
/// rather than panicking — `report_from_document`'s posture. The client turns an empty listing
/// into the daemon's own "nothing to list" reason, so this never prints a bare header.
pub(crate) fn from_document(json: &str) -> Vec<RunRow> {
    serde_json::from_str::<Document>(json)
        .map(|document| document.rows)
        .unwrap_or_default()
}

/// The wire document's envelope.
#[derive(Serialize, Deserialize)]
struct Document {
    rows: Vec<RunRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent};

    use crate::parity::{
        closed, opened, run_corpus, write_corpus_run, CORPUS_NOW_MS, CORPUS_POOL_COPY,
        CORPUS_QUALIFIED, CORPUS_SEGMENT, CORPUS_SHOUTED,
    };

    /// The clock the corpus fixture is written against, so every `WHEN` below is a fixed,
    /// plausible age rather than whatever the wall clock says at test time.
    const NOW: u64 = CORPUS_NOW_MS;

    /// The corpus's `runs/` base.
    fn base(home: &tempfile::TempDir) -> PathBuf {
        home.path().join(crate::paths::RUNS_LEAF)
    }

    /// A runless **lifecycle** trace: a lone `sandbox` scope wrapper, which every reload of
    /// a sandboxed service persists.
    fn lifecycle() -> Vec<TraceEvent> {
        vec![
            opened(1, None, NodeKind::Sandbox, "lunchbox::sandbox", ""),
            closed(1, NodeStatus::Ok, 4, None, None, None, None),
        ]
    }

    /// An **unfinished** run: a root that opened and never closed.
    fn unfinished() -> Vec<TraceEvent> {
        vec![opened(1, None, NodeKind::Cmd, "claim card", "")]
    }

    #[test]
    fn collect_lists_every_service_newest_first() {
        // Every service with a corpus, grouped, services ordered by their newest run and
        // rows within a service newest first — asserted as the whole row order, not a
        // `contains`. The lifecycle and arming dirs never appear, and the pool copy — a
        // service no config lists — does.
        let home = run_corpus();
        let rows = collect(Some(&base(&home)), None, RUNS_LIMIT).expect("the corpus lists");
        let named: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.service.as_str(), row.run.as_str()))
            .collect();
        assert_eq!(
            named,
            vec![
                (CORPUS_SEGMENT, "260905-101831-card-DW0mkCWQ-1"),
                (CORPUS_SEGMENT, "260905-074410-card-0uVBm0aV-1"),
                (CORPUS_SEGMENT, "260905-071002-card-Ef1Xj2xH-1"),
                ("web", "260905-090000-i"),
                (CORPUS_POOL_COPY, "260904-235959-card-Zz9-1"),
            ],
            "the grouping, the group order or the run filter drifted",
        );
        // The verdicts ride along: an ok, a failed, an unfinished, and a `Skipped` root (a
        // false guard, which the daemon reported as a successful run).
        assert_eq!(rows[0].ok, None, "the unfinished run carries no verdict");
        assert_eq!(rows[0].took_ms, None);
        assert_eq!(rows[1].ok, Some(false));
        assert_eq!(rows[1].took_ms, Some(259_000));
        assert_eq!(rows[4].ok, Some(true), "a skipped root is a successful run");
    }

    #[test]
    fn collect_narrows_to_one_service() {
        // Every spelling of one service is one query — the name as the operator knows
        // it, the segment the table prints, and either in another case, since case is not
        // part of a name's identity — and none drags in another service's rows.
        let home = run_corpus();
        let base = base(&home);
        let typed =
            collect(Some(&base), Some(CORPUS_QUALIFIED), RUNS_LIMIT).expect("the service lists");
        let segment =
            collect(Some(&base), Some(CORPUS_SEGMENT), RUNS_LIMIT).expect("so does its dir");
        assert_eq!(typed, segment, "name_segment is not idempotent here");
        let shouted =
            collect(Some(&base), Some(CORPUS_SHOUTED), RUNS_LIMIT).expect("and so does its shout");
        assert_eq!(
            typed, shouted,
            "a cased spelling must reach the same corpus"
        );
        // …including the shouted *segment*, which is where idempotence earns its keep: the
        // reader folds a segment that has already been folded.
        let shouted_segment = collect(
            Some(&base),
            Some(&CORPUS_SEGMENT.to_uppercase()),
            RUNS_LIMIT,
        )
        .expect("and its shouted segment");
        assert_eq!(typed, shouted_segment);
        assert_eq!(typed.len(), 3, "{typed:?}");
        assert!(
            typed.iter().all(|row| row.service == CORPUS_SEGMENT),
            "a narrowed listing carries another service's rows: {typed:?}",
        );
        // The bound is applied per service, newest first.
        let bounded = collect(Some(&base), Some(CORPUS_QUALIFIED), 2).expect("the service lists");
        assert_eq!(
            bounded,
            typed[..2].to_vec(),
            "the bound must keep the newest, not the oldest",
        );
    }

    #[test]
    fn a_wire_row_names_the_segment_a_trace_argument_encodes_to() {
        // `afkd trace` encodes the part before the
        // last `/` through `name_segment` before looking it up, so the pair a row prints
        // resolves to the dir the row was read from **iff** the printed service is already a
        // segment. That idempotence is what makes the table's output a `trace` argument.
        let home = run_corpus();
        let rows = collect(Some(&base(&home)), None, RUNS_LIMIT).expect("the corpus lists");
        for row in &rows {
            assert_eq!(
                afkd_lang::name_segment(&row.service),
                row.service,
                "the printed service is not a segment: {row:?}",
            );
            assert!(
                base(&home).join(&row.service).join(&row.run).is_dir(),
                "the printed pair does not name a run dir: {row:?}",
            );
        }
    }

    #[test]
    fn an_unknown_service_is_a_reason_not_an_empty_listing() {
        // The reason names both the name the operator typed and the path that
        // was looked at, so a `::`/`.` mix-up or a wrong home is visible in one line.
        let home = run_corpus();
        let err = collect(Some(&base(&home)), Some("lunchbox::absent"), RUNS_LIMIT)
            .expect_err("an unknown service does not list");
        assert_eq!(
            err,
            RunsError::NoSuchService {
                service: "lunchbox::absent".to_string(),
                path: base(&home).join("lunchbox.absent"),
            }
        );
        let text = err.to_string();
        assert!(text.contains("lunchbox::absent"), "{text}");
        assert!(text.contains("lunchbox.absent"), "{text}");
    }

    #[test]
    fn a_service_with_only_lifecycle_dirs_is_a_reason() {
        // A corpus whose every dir is a reload's `init`/`cleanup` wrapper or a bare
        // arming dir has nothing to list: named, that is a reason; unnamed, the service is
        // **absent** from the all-services listing rather than present with zero rows.
        let home = tempfile::tempdir().expect("tempdir");
        write_corpus_run(
            home.path(),
            "parked",
            "260905-110000-reload",
            &lifecycle(),
            3600,
        );
        write_corpus_run(home.path(), "parked", "260905-110500-armed", &[], 55 * 60);
        let base = home.path().join(crate::paths::RUNS_LEAF);

        assert_eq!(
            collect(Some(&base), Some("parked"), RUNS_LIMIT),
            Err(RunsError::NoRecordedRuns {
                service: "parked".to_string()
            })
        );
        assert_eq!(
            collect(Some(&base), None, RUNS_LIMIT),
            Err(RunsError::Empty(base.clone())),
            "a runless service must not appear with zero rows",
        );
    }

    #[test]
    fn an_unfinished_run_still_lists() {
        // A run whose root never closed has no verdict, and is exactly the run an operator
        // wants to `trace` — so it lists, reading `-` / `unfinished`. Pinned so a later
        // "filter on run_verdict" refactor reddens here.
        let home = tempfile::tempdir().expect("tempdir");
        write_corpus_run(
            home.path(),
            "web",
            "260905-120000-i",
            &unfinished(),
            12 * 60,
        );
        let rows = collect(
            Some(&home.path().join(crate::paths::RUNS_LEAF)),
            Some("web"),
            RUNS_LIMIT,
        )
        .expect("an unfinished run still lists");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].took_ms, rows[0].ok), (None, None));
        let line = &render_runs(&rows, NOW, None).lines[1];
        assert!(line.ends_with("unfinished"), "{line}");
        assert!(line.contains(" -  "), "the TOOK cell reads `-`: {line}");
    }

    #[test]
    fn no_anchor_is_a_reason() {
        // A home that does not resolve answers the shared `anchor_unset`
        // sentence with this command's own tail, never an empty table.
        let err = collect(None, None, RUNS_LIMIT).expect_err("no anchor, no listing");
        assert_eq!(err, RunsError::AnchorUnset);
        assert_eq!(
            err.to_string(),
            format!("{} to list a run corpus", anchor_unset(Family::State)),
        );
    }

    #[test]
    fn a_missing_runs_base_is_a_reason() {
        // An anchor that resolves onto a home with no `runs/` — a daemon
        // that has never run, or one whose `runs_dir` relocated the corpus — names the path
        // it looked at.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(crate::paths::RUNS_LEAF);
        assert_eq!(
            collect(Some(&base), None, RUNS_LIMIT),
            Err(RunsError::NoRunsBase(base.clone()))
        );
        assert!(collect(Some(&base), None, RUNS_LIMIT)
            .expect_err("no base, no listing")
            .to_string()
            .contains(&base.display().to_string()));
    }

    #[test]
    fn the_table_aligns_every_column_against_a_hostile_corpus() {
        // The render, over the adversarial fixture: a wide (CJK) segment beside an ASCII one, a
        // long run id, an unfinished row and a failed one. Every column of every row must start
        // at the same terminal cell as the header's — measured in cells, not chars, since a
        // char-counted pad shears every column to the right of a CJK name.
        let rows = vec![
            RunRow {
                service: "lunchbox.eu-1.部署2".to_string(),
                run: "260905-101831-card-DW0mkCWQ-1".to_string(),
                at_ms: NOW - (2 * 3600 + 14 * 60) * 1000,
                took_ms: Some(1_082_000),
                ok: Some(true),
            },
            RunRow {
                service: "web".to_string(),
                run: "260905-074410-1".to_string(),
                at_ms: NOW - 5 * 3600 * 1000,
                took_ms: None,
                ok: None,
            },
        ];
        let report = render_runs(&rows, NOW, None);
        assert_eq!(report.lines.len(), 3, "{:?}", report.lines);

        // The header's own column starts, in terminal cells — the headers carry no spaces, so
        // this reads them off the rendered line rather than recomputing the widths.
        let starts: Vec<usize> = HEADERS
            .iter()
            .map(|head| {
                let byte = report.lines[0]
                    .find(head)
                    .expect("every header is rendered");
                report.lines[0][..byte].width()
            })
            .collect();
        for (line, row) in report.lines[1..].iter().zip(&rows) {
            for (start, cell) in starts.iter().zip(cells(row, NOW)) {
                assert!(
                    at_column(line, *start).starts_with(&cell),
                    "the {cell:?} cell does not start at column {start}: {line:?}",
                );
            }
        }
        assert!(
            report.lines[1].contains("2h14m ago") && report.lines[1].contains("18m02s"),
            "{:?}",
            report.lines[1]
        );
        assert!(
            report.lines[2].ends_with("unfinished"),
            "{:?}",
            report.lines[2]
        );
        assert!(
            !report.lines.iter().any(|line| line.ends_with(' ')),
            "no line carries trailing blanks: {:?}",
            report.lines
        );
    }

    /// The tail of `line` beginning at terminal cell `column` — how the alignment case reads a
    /// rendered row without re-deriving the widths it is checking.
    fn at_column(line: &str, column: usize) -> &str {
        let mut cell = 0;
        for (byte, ch) in line.char_indices() {
            if cell >= column {
                return &line[byte..];
            }
            cell += ch.to_string().width();
        }
        ""
    }

    #[test]
    fn an_endpoint_buys_exactly_one_header_line() {
        // The remote arm names the daemon that answered, the way `render_status`'s header does
        // — and nothing else about the table moves.
        let home = run_corpus();
        let rows = collect(Some(&base(&home)), None, RUNS_LIMIT).expect("the corpus lists");
        let local = render_runs(&rows, NOW, None);
        let remote = render_runs(&rows, NOW, Some("orion:8788"));
        assert_eq!(
            remote.lines[0], "afkd@orion:8788: 5 runs across 3 services",
            "{:?}",
            remote.lines[0]
        );
        assert_eq!(remote.lines[1..], local.lines[..]);
        // Singulars, so a one-run daemon does not read `1 runs across 1 services`.
        let one = render_runs(&rows[..1], NOW, Some("orion:8788"));
        assert_eq!(one.lines[0], "afkd@orion:8788: 1 run across 1 service");
    }

    #[test]
    fn the_when_column_is_computed_against_the_clock_it_is_given() {
        // The wire's whole clock posture: the rows are absolute epoch stamps, so a listing
        // rendered against a skewed clock reads visibly differently. Without this the daemon's
        // `now_ms` could be dropped on the floor and every remote assertion would still pass.
        let home = run_corpus();
        let rows = collect(Some(&base(&home)), None, RUNS_LIMIT).expect("the corpus lists");
        let at_daemon = render_runs(&rows, NOW, None);
        for skewed in [NOW + 6 * 3600 * 1000, NOW - 6 * 3600 * 1000] {
            assert_ne!(
                render_runs(&rows, skewed, None).lines,
                at_daemon.lines,
                "a six-hour skew must move every WHEN",
            );
        }
    }

    #[test]
    fn a_garbled_document_degrades_to_an_empty_listing() {
        // The wire's degenerate inputs: a document that is not JSON, one whose envelope is
        // wrong, and one whose rows are. None may panic — the client turns an empty listing
        // into the daemon's own reason rather than printing a bare header.
        for garbage in ["{not json", "[]", r#"{"rows":"soon"}"#, ""] {
            assert!(from_document(garbage).is_empty(), "{garbage}");
        }
    }
}
