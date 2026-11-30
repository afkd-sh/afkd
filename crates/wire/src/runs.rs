//! `afkd runs`: which runs are on a daemon's disk, and how each went. The run directories
//! are the durable record, and [`collect`] reads them, kept and in flight (both
//! [`RunBases`]), through the same [`backfill::run_listing`] the dashboard uses, so `runs`,
//! `trace` and `afkd top` cannot disagree about what a run is. The `SERVICE` column is the
//! on-disk segment, not the authored spelling: the case fold is not reversible, and the
//! printed `<service>/<run>` pair is an `afkd trace` argument as-is. Nothing to list is
//! always a [`RunsError`] reason, never an empty table. Over the wire the daemon serializes
//! the rows through [`to_document`] and its own clock rides the frame, so every `WHEN` is
//! computed in the answering daemon's domain.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use afkd_engine::step::RunVerdict;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

use crate::backfill::{self, RunBases};
use crate::paths::{anchor_unset, Family};
use crate::status::human_duration;

/// How many runs a service lists, newest first, on both transports: a screenful, enough to
/// reach past a morning's failures, and the only bound between a year-old corpus and a
/// thousand-line table. The help screen and `docs/cli.md` interpolate it.
pub const RUNS_LIMIT: usize = 20;

/// The gutter between two rendered columns.
const GUTTER: usize = 2;

/// The cell for a figure the run dir does not record.
const UNKNOWN: &str = "-";

/// The column headers, `SERVICE` and `RUN` first: together they are the `afkd trace` argument.
const HEADERS: [&str; 5] = ["SERVICE", "RUN", "WHEN", "TOOK", "OUTCOME"];

/// One listed run, both in memory and on the wire, so a field the wire dropped would make the
/// transports disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRow {
    /// The service's **on-disk segment** (`lunchbox.develop`, `afkd.discuss.1`).
    pub service: String,
    /// The run dir's name (`260905-101831-card-DW0mkCWQ-1`).
    pub run: String,
    /// When the run last wrote output, epoch ms in the producing daemon's clock; `0` when
    /// neither file could be stat'd.
    pub at_ms: u64,
    /// The run's wall time, or `None` for a run whose spine never closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_ms: Option<u64>,
    /// How the run ended (`ok`, `failed`, `parked` or `stopped`), or `None` for a run whose
    /// spine never closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunVerdict>,
    /// The lane an unfinished run's `with queue(…)` block is waiting on, or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

/// Why a run corpus could not be listed: each reason points at a different next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunsError {
    /// No home anchor is set.
    AnchorUnset,
    /// Neither the corpus directory nor the live one exists: a daemon that never ran, or a
    /// relocated `runs_dir`, which this reader does not follow since it loads no config.
    /// Names the corpus directory.
    NoRunsBase(PathBuf),
    /// A service was named and has no directory under the corpus or the live base.
    NoSuchService {
        /// The service as the operator spelled it.
        service: String,
        /// The corpus directory that was looked for, a run's durable home.
        path: PathBuf,
    },
    /// A service was named whose run dirs recorded no run: only arming or lifecycle dirs.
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
            Self::AnchorUnset => {
                write!(f, "{} to list a run corpus", anchor_unset(Family::State))
            }
            Self::NoRunsBase(base) => write!(f, "no run corpus at {}", base.display()),
            Self::NoSuchService { service, path } => write!(
                f,
                "no runs recorded for {service}: nothing at {}",
                path.display()
            ),
            Self::NoRecordedRuns { service } => {
                write!(f, "{service} has run dirs, but none recorded a run")
            }
            Self::Empty(base) => write!(f, "no runs recorded under {}", base.display()),
        }
    }
}

impl std::error::Error for RunsError {}

/// Folds a run corpus into rows: the newest `n` run-bearing runs of one service, or of every
/// service, grouped by each service's newest run, kept and in flight alike. The bases are a
/// parameter, so the reason table is testable on a temp corpus. `service` is folded before
/// the lookup, so any spelling is one query.
///
/// # Errors
///
/// Returns a [`RunsError`] when no kept base can be named, no base exists, the named service
/// has no runs, or no service has a run to list.
pub fn collect(
    bases: &RunBases,
    service: Option<&str>,
    n: usize,
) -> Result<Vec<RunRow>, RunsError> {
    let base = bases.kept.as_deref().ok_or(RunsError::AnchorUnset)?;
    // A daemon whose every run ended clean keeps no corpus, yet its run in flight lists.
    if !base.is_dir() && !bases.live.as_deref().is_some_and(std::path::Path::is_dir) {
        return Err(RunsError::NoRunsBase(base.to_path_buf()));
    }
    let Some(service) = service else {
        // A service whose dirs recorded no run is absent, not listed with zero rows.
        let mut groups: Vec<Vec<RunRow>> = backfill::service_segments(bases)
            .into_iter()
            .map(|segment| rows_for(bases, &segment, n))
            .filter(|rows| !rows.is_empty())
            .collect();
        if groups.is_empty() {
            return Err(RunsError::Empty(base.to_path_buf()));
        }
        groups.sort_by(|a, b| {
            b[0].at_ms
                .cmp(&a[0].at_ms)
                .then_with(|| a[0].service.cmp(&b[0].service))
        });
        return Ok(groups.concat());
    };
    let segment = afkd_lang::name_segment(service);
    if !bases.segment(&segment).exists() {
        return Err(RunsError::NoSuchService {
            service: service.to_owned(),
            path: base.join(&segment),
        });
    }
    let rows = rows_for(bases, &segment, n);
    if rows.is_empty() {
        return Err(RunsError::NoRecordedRuns {
            service: service.to_owned(),
        });
    }
    Ok(rows)
}

/// One service segment's rows, newest first, a missing stamp flattened to `0`.
fn rows_for(bases: &RunBases, segment: &str, n: usize) -> Vec<RunRow> {
    backfill::run_listing(&bases.segment(segment), n)
        .into_iter()
        .map(|entry| RunRow {
            service: segment.to_owned(),
            run: entry.run,
            at_ms: entry
                .at
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis() as u64),
            took_ms: entry.verdict.map(|(_, elapsed_ms)| elapsed_ms),
            outcome: entry.verdict.map(|(verdict, _)| verdict),
            waiting: entry.waiting,
        })
        .collect()
}

/// A rendered run listing: the lines `afkd runs` prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunsReport {
    /// The lines: a remote listing's daemon line, the header, then one per run.
    pub lines: Vec<String>,
}

/// Renders rows into the table both transports print, `WHEN` against `now_ms`, the answering
/// daemon's clock for a remote listing. Neither `SERVICE` nor `RUN` is ever elided: a
/// shortened run id is no `afkd trace` argument.
#[must_use]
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

/// `headers` and `rows` as aligned lines, measured in terminal cells, for `afkd runs` and
/// `afkd plugins`.
pub fn table(headers: &[&str; 5], rows: &[[String; 5]]) -> Vec<String> {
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
            0 => UNKNOWN.to_owned(),
            at_ms => format!("{} ago", human_duration(now_ms.saturating_sub(at_ms))),
        },
        row.took_ms
            .map_or_else(|| UNKNOWN.to_owned(), human_duration),
        match (row.outcome, &row.waiting) {
            (Some(verdict), _) => verdict.as_str().to_owned(),
            (None, Some(lane)) => format!("waiting on {lane}"),
            // Not ended: the very run an operator most wants to `trace`.
            (None, None) => "unfinished".to_owned(),
        },
    ]
}

/// Joins `cells` into one line, padded; the last column bare, so no trailing blanks.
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
#[must_use]
pub fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The rows as the JSON document [`Meta::Runs`](crate::proto::Meta::Runs) carries. The
/// daemon's clock rides the frame, not the document.
#[must_use]
pub fn to_document(rows: &[RunRow]) -> String {
    serde_json::to_string(&Document {
        rows: rows.to_vec(),
    })
    .unwrap_or_else(|_| String::from(r#"{"rows":[]}"#))
}

/// Reads a served document back into rows, a garbled one degrading to none.
#[must_use]
pub fn from_document(json: &str) -> Vec<RunRow> {
    serde_json::from_str::<Document>(json).map_or_default(|document| document.rows)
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

    use crate::testutil::{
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
            opened(1, None, NodeKind::Sandbox, "lunchbox.sandbox", ""),
            closed(1, NodeStatus::Ok, 4, None, None, None, None),
        ]
    }

    #[test]
    fn collect_lists_every_service_newest_first() {
        // Every service with a corpus, grouped, services ordered by their newest run and
        // rows within a service newest first — asserted as the whole row order, not a
        // `contains`. The lifecycle and arming dirs never appear, and the pool copy — a
        // service no config lists — does.
        let home = run_corpus();
        let rows =
            collect(&RunBases::kept(base(&home)), None, RUNS_LIMIT).expect("the corpus lists");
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
        assert_eq!(
            rows[0].outcome, None,
            "the unfinished run carries no verdict"
        );
        assert_eq!(rows[0].took_ms, None);
        assert_eq!(rows[1].outcome, Some(RunVerdict::Failed));
        assert_eq!(rows[1].took_ms, Some(259_000));
        assert_eq!(
            rows[4].outcome,
            Some(RunVerdict::Ok),
            "a skipped root is a successful run"
        );
    }

    /// A joined daemon's services list under their configuration's root, `develop/builder`,
    /// beside a daemon's bare one. Neither a run dir, a half-copied run, the configuration's
    /// `.work` nor a dot dir lists as a service of its own.
    #[test]
    fn a_configurations_services_list_under_its_root() {
        let home = tempfile::tempdir().expect("a temp home");
        let ran = [
            opened(1, None, NodeKind::Cmd, "./build.sh — ビルド", ""),
            closed(1, NodeStatus::Ok, 40, None, None, None, None),
        ];
        let bare = "260905-101831-card-DW0mkCWQ-1";
        let half = "260905-101900-card-Up7Cr4Pl-1";
        let under = "261112-020603-unit-4AK7KNpS-1";
        write_corpus_run(home.path(), "builder", bare, &ran, 60);
        write_corpus_run(home.path(), "builder", half, &[], 50);
        write_corpus_run(home.path(), "develop/builder", under, &ran, 40);
        std::fs::create_dir_all(base(&home).join("develop/.work/.afkd")).expect("a work dir");
        std::fs::create_dir_all(base(&home).join(".hidden/x")).expect("a dot dir");
        let bases = RunBases::kept(base(&home));

        assert_eq!(
            backfill::service_segments(&bases),
            ["builder", "develop", "develop/builder"]
        );
        let rows = collect(&bases, None, RUNS_LIMIT).expect("the corpus lists");
        let named: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.service.as_str(), row.run.as_str()))
            .collect();
        assert_eq!(named, [("develop/builder", under), ("builder", bare)]);
        let rows = collect(&bases, Some("develop/builder"), RUNS_LIMIT).expect("it lists");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].run, under);
    }

    /// A package named by a path puts its services below the path's segments, `harbor/webapp`,
    /// and a joined daemon's below the configuration's root too: both lay out as nested dirs, and
    /// each service lists by its path from the base, beside a root package's.
    #[test]
    fn a_package_paths_services_list_below_its_segments_bare_and_under_a_configuration() {
        let home = tempfile::tempdir().expect("a temp home");
        let ran = [
            opened(1, None, NodeKind::Cmd, "./build.sh — ビルド", ""),
            closed(1, NodeStatus::Ok, 40, None, None, None, None),
        ];
        let bare = "261128-080039-unit-4AK7KNpS-1";
        let under = "261128-080040-unit-Pbb7Krh9-1";
        let root = "261128-080041-unit-WbT7KXG4-1";
        write_corpus_run(home.path(), "harbor/webapp.build_service", bare, &ran, 40);
        write_corpus_run(
            home.path(),
            "develop/harbor/webapp.build_service",
            under,
            &ran,
            40,
        );
        write_corpus_run(home.path(), "shared.cleanup", root, &ran, 40);
        let bases = RunBases::kept(base(&home));

        assert_eq!(
            backfill::service_segments(&bases),
            [
                "develop",
                "develop/harbor",
                "develop/harbor/webapp.build_service",
                "harbor",
                "harbor/webapp.build_service",
                "shared.cleanup",
            ]
        );
        let rows = collect(&bases, None, RUNS_LIMIT).expect("the corpus lists");
        let mut named: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.service.as_str(), row.run.as_str()))
            .collect();
        named.sort_unstable();
        assert_eq!(
            named,
            [
                ("develop/harbor/webapp.build_service", under),
                ("harbor/webapp.build_service", bare),
                ("shared.cleanup", root),
            ]
        );
    }

    #[test]
    fn collect_narrows_to_one_service() {
        // Every spelling of one service is one query — the name as the operator knows
        // it, the segment the table prints, and either in another case, since case is not
        // part of a name's identity — and none drags in another service's rows.
        let home = run_corpus();
        let base = base(&home);
        let typed = collect(&RunBases::kept(&base), Some(CORPUS_QUALIFIED), RUNS_LIMIT)
            .expect("the service lists");
        let segment = collect(&RunBases::kept(&base), Some(CORPUS_SEGMENT), RUNS_LIMIT)
            .expect("so does its dir");
        assert_eq!(typed, segment, "name_segment is not idempotent here");
        let shouted = collect(&RunBases::kept(&base), Some(CORPUS_SHOUTED), RUNS_LIMIT)
            .expect("and so does its shout");
        assert_eq!(
            typed, shouted,
            "a cased spelling must reach the same corpus"
        );
        // …including the shouted *segment*, which is where idempotence earns its keep: the
        // reader folds a segment that has already been folded.
        let shouted_segment = collect(
            &RunBases::kept(&base),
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
        let bounded =
            collect(&RunBases::kept(&base), Some(CORPUS_QUALIFIED), 2).expect("the service lists");
        assert_eq!(
            bounded,
            typed[..2].to_vec(),
            "the bound must keep the newest, not the oldest",
        );
    }

    #[test]
    fn every_empty_corpus_is_a_reason() {
        // An empty listing is never an empty table, and each reason names what was looked
        // at. An unknown service names the name the operator typed and the path, so a
        // case or package mix-up or a wrong home is visible in one line. A corpus whose
        // every dir is a reload's `init`/`cleanup` wrapper or a bare arming dir has nothing
        // to list — named, a reason; unnamed, the service is **absent** from the listing
        // rather than present with zero rows. A home that does not resolve answers the
        // shared `anchor_unset` sentence with this command's own tail, and one with no
        // `runs/` (a daemon that never ran, or a relocated `runs_dir`) names the path.
        let corpus = run_corpus();
        let parked = tempfile::tempdir().expect("tempdir");
        write_corpus_run(
            parked.path(),
            "parked",
            "260905-110000-reload",
            &lifecycle(),
            3600,
        );
        write_corpus_run(parked.path(), "parked", "260905-110500-armed", &[], 55 * 60);
        let parked = base(&parked);
        let bare = tempfile::tempdir().expect("tempdir");
        let bare = base(&bare);
        for (runs_base, service, want, says) in [
            (
                Some(base(&corpus)),
                Some("lunchbox.absent"),
                RunsError::NoSuchService {
                    service: "lunchbox.absent".to_owned(),
                    path: base(&corpus).join("lunchbox.absent"),
                },
                base(&corpus).join("lunchbox.absent").display().to_string(),
            ),
            (
                Some(parked.clone()),
                Some("parked"),
                RunsError::NoRecordedRuns {
                    service: "parked".to_owned(),
                },
                "parked".to_owned(),
            ),
            (
                Some(parked.clone()),
                None,
                RunsError::Empty(parked.clone()),
                parked.display().to_string(),
            ),
            (
                None,
                None,
                RunsError::AnchorUnset,
                format!("{} to list a run corpus", anchor_unset(Family::State)),
            ),
            (
                Some(bare.clone()),
                None,
                RunsError::NoRunsBase(bare.clone()),
                bare.display().to_string(),
            ),
        ] {
            let bases = RunBases {
                kept: runs_base,
                live: None,
            };
            let err =
                collect(&bases, service, RUNS_LIMIT).expect_err("an empty corpus does not list");
            assert_eq!(err, want);
            assert!(err.to_string().contains(&says), "{err}");
        }
    }

    #[test]
    fn a_run_in_flight_lists_with_no_corpus_kept() {
        // A daemon whose every run ended clean keeps no corpus at all, yet a run in flight
        // under its live base lists, named or not. A service in neither base is still the
        // operator's typo, named at the kept path, and with neither base there is no corpus.
        let state = tempfile::tempdir().expect("tempdir");
        let temp = tempfile::tempdir().expect("tempdir");
        let live = crate::paths::ephemeral_runs_base(temp.path());
        write_corpus_run(
            live.parent().expect("the live home"),
            "lun.blocker",
            "261028-101500-1",
            &[opened(1, None, NodeKind::QueueWait, "ops.heavy", "")],
            90,
        );
        let bases = RunBases {
            kept: Some(base(&state)),
            live: Some(live),
        };
        for service in [None, Some("lun.blocker"), Some("Lun.Blocker")] {
            let rows = collect(&bases, service, RUNS_LIMIT).expect("the run in flight lists");
            assert_eq!(rows.len(), 1, "{service:?}: {rows:?}");
            assert_eq!(rows[0].waiting.as_deref(), Some("ops.heavy"));
        }
        assert_eq!(
            collect(&bases, Some("lun.absent"), RUNS_LIMIT),
            Err(RunsError::NoSuchService {
                service: "lun.absent".to_owned(),
                path: base(&state).join("lun.absent"),
            }),
        );
        let gone = RunBases {
            kept: Some(base(&state)),
            live: Some(temp.path().join("nowhere")),
        };
        assert_eq!(
            collect(&gone, None, RUNS_LIMIT),
            Err(RunsError::NoRunsBase(base(&state))),
        );
    }

    #[test]
    fn the_table_aligns_every_column_against_a_hostile_corpus() {
        // The render, over the adversarial fixture: a wide (CJK) segment beside an ASCII one, a
        // long run id, an unfinished row and a failed one. Every column of every row must start
        // at the same terminal cell as the header's — measured in cells, not chars, since a
        // char-counted pad shears every column to the right of a CJK name.
        let rows = vec![
            RunRow {
                service: "lunchbox.eu-1.部署2".to_owned(),
                run: "260905-101831-card-DW0mkCWQ-1".to_owned(),
                at_ms: NOW - (2 * 3600 + 14 * 60) * 1000,
                took_ms: Some(1_082_000),
                outcome: Some(RunVerdict::Ok),
                waiting: None,
            },
            RunRow {
                service: "web".to_owned(),
                run: "260905-074410-1".to_owned(),
                at_ms: NOW - 5 * 3600 * 1000,
                took_ms: None,
                outcome: None,
                waiting: None,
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

        // The remote arm names the daemon that answered, the way `render_status`'s header
        // does — and nothing else about the table moves. Singulars, so a one-run daemon does
        // not read `1 runs across 1 services`.
        let remote = render_runs(&rows, NOW, Some("orion:8788"));
        assert_eq!(remote.lines[0], "afkd@orion:8788: 2 runs across 2 services");
        assert_eq!(remote.lines[1..], report.lines[..]);
        let one = render_runs(&rows[..1], NOW, Some("orion:8788"));
        assert_eq!(one.lines[0], "afkd@orion:8788: 1 run across 1 service");
    }

    #[test]
    fn a_run_waiting_on_a_lane_names_the_lane_as_its_outcome() {
        // An unfinished run whose `with queue(…)` block waits reads `waiting on <lane>`, its
        // OUTCOME column measured in cells over a wide lane; a verdict outranks a stale lane,
        // and the field crosses the wire both ways.
        let row = |run: &str, outcome: Option<RunVerdict>, waiting: Option<&str>| RunRow {
            service: "lun.blocker".to_owned(),
            run: run.to_owned(),
            at_ms: NOW - 90_000,
            took_ms: outcome.map(|_| 4_000),
            outcome,
            waiting: waiting.map(str::to_owned),
        };
        let rows = vec![
            row("261028-101500-1", None, Some("ops.重い-heavy")),
            row("261028-101400-1", Some(RunVerdict::Ok), Some("ops.heavy")),
            row("261028-101300-1", None, None),
        ];
        let report = render_runs(&rows, NOW, None);
        assert!(
            report.lines[1].ends_with("waiting on ops.重い-heavy"),
            "{:?}",
            report.lines
        );
        assert!(report.lines[2].ends_with("ok"), "{:?}", report.lines);
        assert!(
            report.lines[3].ends_with("unfinished"),
            "{:?}",
            report.lines
        );
        let outcome = report.lines[0].find("OUTCOME").expect("the header");
        let column = report.lines[0][..outcome].width();
        for line in &report.lines[1..] {
            let tail = at_column(line, column);
            assert!(
                ["waiting on", "ok", "unfinished"]
                    .iter()
                    .any(|o| tail.starts_with(o)),
                "the OUTCOME cell does not start at column {column}: {line:?}"
            );
        }
        let wire = serde_json::to_string(&rows[0]).expect("serialize");
        assert!(wire.contains(r#""waiting":"ops.重い-heavy""#), "{wire}");
        assert_eq!(
            serde_json::from_str::<RunRow>(&wire).expect("decode"),
            rows[0]
        );
        let bare = serde_json::to_string(&rows[2]).expect("serialize");
        assert!(!bare.contains("waiting"), "{bare}");
    }

    #[test]
    fn a_parked_or_stopped_run_reads_so_in_the_outcome_column_and_across_the_wire() {
        let row = |run: &str, outcome| RunRow {
            service: "planner".to_owned(),
            run: run.to_owned(),
            at_ms: NOW - 90_000,
            took_ms: Some(4_000),
            outcome: Some(outcome),
            waiting: None,
        };
        let rows = [
            row("261028-101500-1", RunVerdict::Parked),
            row("261028-101400-1", RunVerdict::Failed),
            row("261028-101300-1", RunVerdict::Stopped),
        ];
        let report = render_runs(&rows, NOW, None);
        assert!(report.lines[1].ends_with("parked"), "{:?}", report.lines);
        assert!(report.lines[2].ends_with("failed"), "{:?}", report.lines);
        assert!(report.lines[3].ends_with("stopped"), "{:?}", report.lines);

        // The same field on both transports, spelled as the trace records it.
        for (row, word) in [(&rows[0], "parked"), (&rows[2], "stopped")] {
            let wire = serde_json::to_string(row).expect("serialize");
            assert!(wire.contains(&format!(r#""outcome":"{word}""#)), "{wire}");
            assert_eq!(serde_json::from_str::<RunRow>(&wire).expect("decode"), *row);
        }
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
    fn the_when_column_is_computed_against_the_clock_it_is_given() {
        // The wire's whole clock posture: the rows are absolute epoch stamps, so a listing
        // rendered against a skewed clock reads visibly differently. Without this the daemon's
        // `now_ms` could be dropped on the floor and every remote assertion would still pass.
        let home = run_corpus();
        let rows =
            collect(&RunBases::kept(base(&home)), None, RUNS_LIMIT).expect("the corpus lists");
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
