//! Offline read-back of a run's tree from its `trace.jsonl`: each line parsed into an engine
//! [`TraceEvent`] and replayed through [`afkd_engine::narrate::replay`] under the root the
//! file's `began` record names, so the offline tree is the narration the run wrote and a
//! truncated file degrades by the narration's own rules. The reader lives here because the
//! engine is serializer-free; the engine's writer's JSON shape is the read contract.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use afkd_engine::log::TRACE_FILE;
use afkd_engine::logclock::StampTime;
use afkd_engine::step::RunVerdict;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};
use serde::Deserialize;

use crate::backfill::RunBases;
use crate::paths::{anchor_unset, Family, RUNS_LEAF};

/// Why an offline `trace.jsonl` read could not be turned into a tree.
#[derive(Debug)]
pub enum ReadTraceError {
    /// A `<service>/<run>` was given but no home anchor is set.
    HomeUnset,
    /// The resolved `trace.jsonl` does not exist.
    NotFound(PathBuf),
    /// The file exists but could not be read.
    Io(io::Error),
}

impl fmt::Display for ReadTraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HomeUnset => write!(
                f,
                "{} to resolve a run under its {RUNS_LEAF}/ (pass a path to the \
                 trace.jsonl instead)",
                anchor_unset(Family::State)
            ),
            Self::NotFound(path) => {
                write!(f, "no trace found at {}", path.display())
            }
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ReadTraceError {}

/// Resolves, reads and replays a run's `trace.jsonl`, finished or still in flight, into the
/// narration lines the run printed: the root line its `began` record names, its steps, what an
/// agent said and the failures, each cut at `width` display columns. Malformed lines are dropped
/// and the rest render.
///
/// # Errors
///
/// Returns [`ReadTraceError::HomeUnset`] when `arg` names a run but no state directory can be
/// named, [`ReadTraceError::NotFound`] when the resolved `trace.jsonl` does not exist, and
/// [`ReadTraceError::Io`] when it cannot be read.
pub fn render_run_tree(arg: &str, width: usize) -> Result<Vec<String>, ReadTraceError> {
    let path = resolve_target(arg, &RunBases::from_env())?;
    // Read here so a read fault surfaces as `Io`, where the backfill degrades silently.
    let body = std::fs::read_to_string(&path).map_err(ReadTraceError::Io)?;
    let (events, _, root) = trace_and_span_from_body(&body);
    Ok(afkd_engine::narrate::replay(&events, &root, width))
}

/// Reads a whole `trace.jsonl` into its events, dropping malformed lines. Best-effort: a
/// missing or unreadable file yields nothing.
#[must_use]
pub fn read_trace_events(path: &Path) -> Vec<TraceEvent> {
    events_from_body(&std::fs::read_to_string(path).unwrap_or_default())
}

/// Where a run stands by its own begin and end records, apart from its nodes: what tells a
/// run between two top-level steps from one that has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunSpan {
    /// No beginning record: a trace written before the records existed.
    Unrecorded,
    /// Begun and not ended: still in flight, or its daemon went away mid-run.
    Begun,
    /// Ended, with how the run ended and its wall time.
    Ended {
        verdict: RunVerdict,
        elapsed_ms: u64,
    },
}

/// Reads a `trace.jsonl` into its events, its [`RunSpan`] and the run's root line, the one its
/// beginning record names, in one pass; empty when the trace has no beginning record. The last
/// run record wins.
pub(crate) fn read_trace_and_span(path: &Path) -> (Vec<TraceEvent>, RunSpan, String) {
    trace_and_span_from_body(&std::fs::read_to_string(path).unwrap_or_default())
}

/// The events, the [`RunSpan`] and the root line of a `trace.jsonl` body: what
/// [`read_trace_and_span`] reads off a file.
fn trace_and_span_from_body(body: &str) -> (Vec<TraceEvent>, RunSpan, String) {
    let mut events = Vec::new();
    let mut span = RunSpan::Unrecorded;
    let mut root = String::new();
    for line in body.lines() {
        if let Some(event) = trace_line_to_engine(line) {
            events.push(event);
            continue;
        }
        match serde_json::from_str(line) {
            Ok(JsonlRunRecord::Began { root: named }) => {
                span = RunSpan::Begun;
                root = named;
            }
            Ok(JsonlRunRecord::Ended {
                outcome,
                elapsed_ms,
            }) => {
                span = RunSpan::Ended {
                    // An unknown outcome reads as failed.
                    verdict: match outcome.as_str() {
                        "ok" => RunVerdict::Ok,
                        "parked" => RunVerdict::Parked,
                        "stopped" => RunVerdict::Stopped,
                        _ => RunVerdict::Failed,
                    },
                    elapsed_ms,
                }
            }
            Err(_) => {}
        }
    }
    (events, span, root)
}

/// Parses every line of a `trace.jsonl` body into events, dropping the malformed ones.
fn events_from_body(body: &str) -> Vec<TraceEvent> {
    body.lines().filter_map(trace_line_to_engine).collect()
}

/// Resolves `arg` to a `trace.jsonl`: an existing file directly, a directory's
/// `trace.jsonl`, else a `<service>/<run>` under the default `runs/`, or under the live base
/// while the run is in flight, since `trace` loads no config. The service part is folded as
/// the writer named its directory, so any spelling of the identity reaches its corpus. A miss
/// names the kept path, a run's durable home.
fn resolve_target(arg: &str, bases: &RunBases) -> Result<PathBuf, ReadTraceError> {
    let raw = Path::new(arg);
    if raw.is_file() {
        return Ok(raw.to_path_buf());
    }
    if raw.is_dir() {
        return Ok(raw.join(TRACE_FILE));
    }
    let kept = bases.kept.as_deref().ok_or(ReadTraceError::HomeUnset)?;
    let qualified = match arg.rsplit_once('/') {
        Some((service, run)) => Path::new(&afkd_lang::name_segment(service)).join(run),
        None => PathBuf::from(afkd_lang::name_segment(arg)),
    };
    let path = kept.join(&qualified).join(TRACE_FILE);
    if path.is_file() {
        return Ok(path);
    }
    bases
        .live
        .as_deref()
        .map(|live| live.join(&qualified).join(TRACE_FILE))
        .filter(|live| live.is_file())
        .ok_or(ReadTraceError::NotFound(path))
}

/// A zeroed civil stamp: the fallback for an unparseable `at`, shared with
/// [`crate::logfile`].
pub(crate) const ZERO_STAMP: StampTime = StampTime {
    year: 0,
    month: 0,
    day: 0,
    hour: 0,
    minute: 0,
    second: 0,
    millis: 0,
};

/// One `trace.jsonl` line, tagged on `ev`. An unrecognized `ev` is a decode error and the
/// line is dropped; run records are read apart by [`read_trace_and_span`].
#[derive(Deserialize)]
#[serde(tag = "ev", rename_all = "lowercase")]
enum JsonlEvent {
    /// A node opening.
    Opened {
        id: u64,
        parent: Option<u64>,
        kind: String,
        label: String,
        detail: String,
        at: String,
    },
    /// A node closing, with its outcome and usage.
    Closed {
        id: u64,
        status: String,
        elapsed_ms: u64,
        out: Option<JsonlOut>,
        cost: Option<f64>,
        turns: Option<u32>,
        tokens: Option<u64>,
    },
    /// An open node's label changing mid-step.
    Relabeled { id: u64, label: String },
    /// What an agent said, under the node `parent`, or under none.
    Said { parent: Option<u64>, text: String },
    /// Why the node `id` failed, or the run did when `id` is `null`.
    Failed { id: Option<u64>, error: String },
}

/// A run's own record in `trace.jsonl`.
#[derive(Deserialize)]
#[serde(tag = "ev", rename_all = "lowercase")]
enum JsonlRunRecord {
    /// The run's body has begun, as the line its tree's root reads as.
    Began { root: String },
    /// The run's body has returned: `outcome` is `ok`, `failed`, `parked` or `stopped`,
    /// `elapsed_ms` its wall time.
    Ended { outcome: String, elapsed_ms: u64 },
}

/// A `Closed` line's `out` object, externally tagged: `{"lines":N}`, `{"bytes":N}` or
/// `{"diff":{…}}`.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum JsonlOut {
    Lines(u64),
    Bytes(u64),
    Diff { added: u64, removed: u64 },
}

/// Parses one `trace.jsonl` line into an event, or `None` for a malformed one. An unknown
/// `kind` folds to `Cmd` and an unknown `status` to `Failed`, as on the wire.
fn trace_line_to_engine(line: &str) -> Option<TraceEvent> {
    let event: JsonlEvent = serde_json::from_str(line).ok()?;
    Some(match event {
        JsonlEvent::Opened {
            id,
            parent,
            kind,
            label,
            detail,
            at,
        } => TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind: kind_from_str(&kind),
                label,
                detail,
            },
            at: parse_at(&at),
        },
        JsonlEvent::Closed {
            id,
            status,
            elapsed_ms,
            out,
            cost,
            turns,
            tokens,
        } => TraceEvent::Closed {
            id,
            status: status_from_str(&status),
            elapsed_ms,
            out: out.map(out_from_jsonl),
            cost,
            turns,
            tokens,
        },
        JsonlEvent::Relabeled { id, label } => TraceEvent::Relabeled { id, label },
        JsonlEvent::Said { parent, text } => TraceEvent::Said { parent, text },
        JsonlEvent::Failed { id, error } => TraceEvent::Failed { id, error },
    })
}

/// The lowercase wire name of a node kind; an unknown one degrades to `Cmd`.
fn kind_from_str(kind: &str) -> NodeKind {
    match kind {
        "workflow" => NodeKind::Workflow,
        "agent" => NodeKind::Agent,
        "tool" => NodeKind::Tool,
        "sandbox" => NodeKind::Sandbox,
        "worktree" => NodeKind::Worktree,
        "queue" => NodeKind::Queue,
        "queue_wait" => NodeKind::QueueWait,
        "unqueue" => NodeKind::Unqueue,
        "guard" => NodeKind::Guard,
        "parallel" => NodeKind::Parallel,
        "repeat" => NodeKind::Repeat,
        "sleep" => NodeKind::Sleep,
        "fs" => NodeKind::Fs,
        "lifecycle" => NodeKind::Lifecycle,
        "http" => NodeKind::Http,
        "call" => NodeKind::Call,
        // `cmd`, and an unknown kind.
        _ => NodeKind::Cmd,
    }
}

/// The lowercase wire name of a node status; an unknown one degrades to `Failed`.
fn status_from_str(status: &str) -> NodeStatus {
    match status {
        "ok" => NodeStatus::Ok,
        "skipped" => NodeStatus::Skipped,
        "killed" => NodeStatus::Killed,
        "running" => NodeStatus::Running,
        // `failed`, and an unknown status.
        _ => NodeStatus::Failed,
    }
}

/// Maps a decoded [`JsonlOut`] to the engine's [`OutSize`].
fn out_from_jsonl(out: JsonlOut) -> OutSize {
    match out {
        JsonlOut::Lines(n) => OutSize::Lines(n),
        JsonlOut::Bytes(n) => OutSize::Bytes(n),
        JsonlOut::Diff { added, removed } => OutSize::Diff { added, removed },
    }
}

/// Parses the 19-byte `yymmdd hh:mm:ss.sss` stamp back into a [`StampTime`], the year as
/// `2000 + yy`; a malformed one degrades to [`ZERO_STAMP`]. Shared with [`crate::logfile`].
pub(crate) fn parse_at(s: &str) -> StampTime {
    parse_at_opt(s).unwrap_or(ZERO_STAMP)
}

/// The fallible core of [`parse_at`], by fixed byte offsets.
fn parse_at_opt(s: &str) -> Option<StampTime> {
    if s.len() != 19 {
        return None;
    }
    let yy: i32 = s.get(0..2)?.parse().ok()?;
    Some(StampTime {
        year: 2000 + yy,
        month: s.get(2..4)?.parse().ok()?,
        day: s.get(4..6)?.parse().ok()?,
        hour: s.get(7..9)?.parse().ok()?,
        minute: s.get(10..12)?.parse().ok()?,
        second: s.get(13..15)?.parse().ok()?,
        millis: s.get(16..19)?.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pinned `Opened` line copied verbatim from the engine writer's shape.
    fn opened_line(id: u64, parent: &str, kind: &str, label: &str) -> String {
        format!(
            "{{\"ev\":\"opened\",\"id\":{id},\"parent\":{parent},\"kind\":\"{kind}\",\
             \"label\":\"{label}\",\"detail\":\"\",\"at\":\"260714 09:30:15.250\"}}"
        )
    }

    /// A pinned `Closed` line with a `lines` OUT.
    fn closed_line(id: u64, status: &str, lines: u64) -> String {
        format!(
            "{{\"ev\":\"closed\",\"id\":{id},\"status\":\"{status}\",\"elapsed_ms\":12,\
             \"out\":{{\"lines\":{lines}}},\"cost\":null,\"turns\":null,\"tokens\":null}}"
        )
    }

    /// A pinned `Relabeled` line copied verbatim from the engine writer's shape.
    fn relabeled_line(id: u64, label: &str) -> String {
        format!("{{\"ev\":\"relabeled\",\"id\":{id},\"label\":\"{label}\"}}")
    }

    /// A pinned `began` record naming the run's root line.
    fn began_line(root: &str) -> String {
        format!("{{\"ev\":\"began\",\"root\":\"{root}\"}}")
    }

    /// The width the render tests cut at, the one `afkd trace` uses off a terminal.
    const WIDTH: usize = 120;

    #[test]
    fn a_loops_passes_render_as_their_steps_with_no_line_of_its_own() {
        // An offline `afkd trace` of a past run draws the steps of every pass, and the loop
        // itself, a `times 3` that `break`s after two passes, draws no line.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
            began_line("main"),
            opened_line(1, "null", "workflow", "retry-until-green"),
            opened_line(2, "1", "repeat", "times 3"),
            relabeled_line(2, "times 1/3"),
            opened_line(3, "2", "cmd", "cargo test --workspace"),
            closed_line(3, "failed", 40),
            relabeled_line(2, "times 2/3"),
            opened_line(4, "2", "cmd", "cargo test --workspace"),
            closed_line(4, "ok", 40),
            closed_line(2, "ok", 0),
            closed_line(1, "ok", 0),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write trace");

        let lines = render_run_tree(&path.display().to_string(), WIDTH)
            .expect("a well-formed trace renders");
        assert_eq!(
            lines,
            [
                "main",
                "  retry-until-green",
                "    $ cargo test --workspace",
                "    $ cargo test --workspace"
            ]
        );
        assert!(!lines.iter().any(|l| l.contains("times")), "{lines:?}");
    }

    #[test]
    fn a_blocks_lane_wait_and_place_render_as_their_own_kinds() {
        // `afkd trace` of a run whose `with queue` block waited: the wait and the place read
        // back as their own kinds, not as commands, and draw no line, the place parenting the
        // block's step.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
            began_line("main"),
            opened_line(1, "null", "cmd", "./fetch.sh"),
            closed_line(1, "ok", 3),
            opened_line(2, "null", "queue_wait", "ops.重い-heavy"),
            closed_line(2, "ok", 0),
            opened_line(3, "null", "queue", "ops.重い-heavy"),
            opened_line(4, "3", "cmd", "./build.sh"),
            closed_line(4, "ok", 120),
            closed_line(3, "ok", 0),
            // A block that gave its place back, holding its step and its wait to take it again.
            opened_line(5, "null", "unqueue", "ops.重い-heavy"),
            opened_line(6, "5", "cmd", "./wait.sh"),
            closed_line(6, "ok", 80),
            opened_line(7, "5", "queue_wait", "ops.重い-heavy"),
            closed_line(7, "ok", 5),
            closed_line(5, "ok", 90),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write trace");
        let (events, ..) = read_trace_and_span(&path);
        let kinds: Vec<NodeKind> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some(node.kind),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            [
                NodeKind::Cmd,
                NodeKind::QueueWait,
                NodeKind::Queue,
                NodeKind::Cmd,
                NodeKind::Unqueue,
                NodeKind::Cmd,
                NodeKind::QueueWait,
            ]
        );
        let lines = render_run_tree(&path.display().to_string(), WIDTH)
            .expect("a well-formed trace renders");
        assert_eq!(
            lines,
            ["main", "  $ ./fetch.sh", "  $ ./build.sh", "  $ ./wait.sh"]
        );
    }

    #[test]
    fn an_http_call_renders_as_its_label_with_its_failure_beneath() {
        // `afkd trace` of a run whose `net.http_get` was answered and whose `net.http_post`
        // was refused: the nodes read back as `http` ones, not commands, each line the label
        // the node opened with, and the refusal a `✗` line beneath its call.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
            began_line("main"),
            opened_line(1, "null", "http", "GET api.例え.jp:8443"),
            relabeled_line(1, "GET api.例え.jp:8443 404"),
            "{\"ev\":\"closed\",\"id\":1,\"status\":\"ok\",\"elapsed_ms\":41,\
             \"out\":{\"bytes\":18},\"cost\":null,\"turns\":null,\"tokens\":null}"
                .to_owned(),
            opened_line(2, "null", "http", "POST 127.0.0.1:9"),
            "{\"ev\":\"failed\",\"id\":2,\"error\":\"connection refused\"}".to_owned(),
            closed_line(2, "failed", 0),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write trace");
        let (events, ..) = read_trace_and_span(&path);
        let kinds: Vec<NodeKind> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some(node.kind),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, [NodeKind::Http, NodeKind::Http]);
        let lines = render_run_tree(&path.display().to_string(), WIDTH)
            .expect("a well-formed trace renders");
        assert_eq!(
            lines,
            [
                "main",
                "  GET api.例え.jp:8443",
                "  POST 127.0.0.1:9",
                "    ✗ POST 127.0.0.1:9 failed: connection refused"
            ]
        );
    }

    #[test]
    fn a_truncated_run_renders_what_parsed_without_panicking() {
        // A killed run — a valid pair, a garbage line, an unknown-kind open, an
        // unknown status, a garbled stamp, a truncated final line, and an `Opened` with no
        // `Closed` — renders the parsed nodes (the never-closed one as Running/Unknown) and
        // does not panic. The skew-degradation posture mirrors `top.rs`: a newer writer's
        // kind folds to `cmd` and its status to `failed`, and a garbled `at` zeroes the
        // stamp rather than dropping the node.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
            opened_line(1, "null", "workflow", "wf"),
            "!!! garbage !!!".to_owned(),
            opened_line(2, "1", "quantum", "mystery"),
            closed_line(2, "exploded", 0),
            opened_line(4, "1", "cmd", "garbled").replace("260714 09:30:15.250", "nope"),
            opened_line(3, "1", "cmd", "never-closes"),
            "{\"ev\":\"clos".to_owned(),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write trace");
        let (events, ..) = read_trace_and_span(&path);
        assert_eq!(
            events.len(),
            5,
            "the garbage and the cut line are dropped: {events:?}"
        );
        assert!(matches!(
            &events[1],
            TraceEvent::Opened { node, .. } if node.kind == NodeKind::Cmd && node.label == "mystery"
        ));
        assert!(matches!(
            events[2],
            TraceEvent::Closed {
                status: NodeStatus::Failed,
                ..
            }
        ));
        assert!(matches!(
            &events[3],
            TraceEvent::Opened { node, at } if node.label == "garbled" && *at == ZERO_STAMP
        ));

        // No `began` record: no root line, and the steps at depth one. The unknown-kind node
        // folds as a command, and the never-closed one still draws its line.
        let lines = render_run_tree(&path.display().to_string(), WIDTH)
            .expect("a truncated trace still renders");
        assert_eq!(
            lines,
            [
                "  wf",
                "    $ mystery",
                "    $ garbled",
                "    $ never-closes"
            ]
        );
    }

    #[test]
    fn a_round_trip_through_the_real_writer_renders_the_wire_tree() {
        // Round-trip: build engine events, write them through the **real**
        // `JsonlTraceSink` (the production writer), then read them back — every field of
        // every event, the stamp (its year rebuilt as 2000 + yy), each `OUT` variant and a
        // relabel whose label carries escapes and wide chars — and render them with
        // `render_run_tree`. Any future drift between `render_event` and this reader fails
        // here — the offline tree must be the narration of the events written.
        use afkd_engine::log::JsonlTraceSink;
        use afkd_engine::trace::TraceSink;

        let at = StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 250,
        };
        let opened =
            |id: u64, parent: Option<u64>, kind: NodeKind, label: &str| TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: String::new(),
                },
                at,
            };
        let closed = |id: u64, out: OutSize| TraceEvent::Closed {
            id,
            status: NodeStatus::Ok,
            elapsed_ms: 0,
            out: Some(out),
            cost: None,
            turns: None,
            tokens: None,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let sink = JsonlTraceSink::new();
        let target = path.clone();
        sink.install(Box::new(move || {
            std::fs::File::create(&target)
                .ok()
                .map(|f| Box::new(f) as Box<dyn io::Write + Send>)
        }));
        // A workflow root with two run_cmd children, all closed Ok — the shape
        // `parity::remote_served_tree_equals_local_backfilled_tree` folds off the wire.
        sink.run_began("main");
        let events = [
            opened(1, None, NodeKind::Workflow, "wf"),
            opened(2, Some(1), NodeKind::Cmd, "true"),
            closed(2, OutSize::Lines(0)),
            opened(3, Some(1), NodeKind::Cmd, "false"),
            TraceEvent::Relabeled {
                id: 3,
                label: "🚀 \"部署\"\tstep\n2".into(),
            },
            closed(3, OutSize::Bytes(42)),
            closed(
                1,
                OutSize::Diff {
                    added: 3,
                    removed: 1,
                },
            ),
        ];
        for ev in events.clone() {
            sink.emit(ev);
        }
        sink.clear();
        assert_eq!(read_trace_and_span(&path).0, events);

        // The relabel settles after the line is drawn, so the line keeps the label it opened
        // with.
        let lines = render_run_tree(&path.display().to_string(), WIDTH)
            .expect("the real writer's output reads back");
        assert_eq!(lines, ["main", "  wf", "    $ true", "    $ false"]);
    }

    /// Writes `events` through the real `JsonlTraceSink` to `path`, bracketed by the run's
    /// own records when `ended` is `Some` — the shape `ServiceRunner::interpret` writes.
    fn write_through_the_sink(
        path: &Path,
        events: &[TraceEvent],
        ended: Option<(RunVerdict, u64)>,
    ) {
        use afkd_engine::log::JsonlTraceSink;
        use afkd_engine::trace::TraceSink;

        let sink = JsonlTraceSink::new();
        let target = path.to_path_buf();
        sink.install(Box::new(move || {
            std::fs::File::create(&target)
                .ok()
                .map(|f| Box::new(f) as Box<dyn io::Write + Send>)
        }));
        if ended.is_some() {
            sink.run_began("main");
        }
        for ev in events {
            sink.emit(ev.clone());
        }
        if let Some((verdict, elapsed_ms)) = ended {
            sink.run_ended(verdict, elapsed_ms);
        }
        sink.clear();
    }

    #[test]
    fn run_records_add_only_the_root_line() {
        // The run's own records settle its verdict and add the root line, nothing else. One
        // adversarial run — nested nodes, multi-line/unicode/quoted labels, a relabel, an
        // agent close with usage, a failed leaf — written bare and bracketed reads back as the
        // same events (what the dashboard backfill folds) and renders the same `afkd trace`
        // tree, the bracketed one under its root.
        let at = StampTime {
            year: 2026,
            month: 10,
            day: 20,
            hour: 12,
            minute: 35,
            second: 47,
            millis: 9,
        };
        let opened = |id: u64, parent: Option<u64>, kind: NodeKind, label: &str, detail: &str| {
            TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: detail.into(),
                },
                at,
            }
        };
        let closed = |id: u64, status: NodeStatus, elapsed_ms: u64| TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: Some(OutSize::Lines(3)),
            cost: None,
            turns: None,
            tokens: None,
        };
        let events = [
            opened(1, None, NodeKind::Sandbox, "sandbox", "net off"),
            opened(2, Some(1), NodeKind::Repeat, "times 1/3", ""),
            opened(
                3,
                Some(2),
                NodeKind::Cmd,
                "printf '部署 🚀\n\"step\" 2'",
                "ünïcödé\tdetail",
            ),
            closed(3, NodeStatus::Ok, 42),
            TraceEvent::Relabeled {
                id: 2,
                label: "times 3/3".into(),
            },
            opened(4, Some(2), NodeKind::Agent, "reviewer — 審查", "claude"),
            TraceEvent::Closed {
                id: 4,
                status: NodeStatus::Ok,
                elapsed_ms: 61_000,
                out: Some(OutSize::Diff {
                    added: 12,
                    removed: 3,
                }),
                cost: Some(0.4213),
                turns: Some(9),
                tokens: Some(48_211),
            },
            opened(5, Some(2), NodeKind::Cmd, "false", ""),
            closed(5, NodeStatus::Failed, 1),
            closed(2, NodeStatus::Failed, 61_050),
            closed(1, NodeStatus::Failed, 61_060),
        ];

        let dir = tempfile::tempdir().expect("tempdir");
        let bare = dir.path().join("bare.jsonl");
        let bracketed = dir.path().join("bracketed.jsonl");
        write_through_the_sink(&bare, &events, None);
        write_through_the_sink(&bracketed, &events, Some((RunVerdict::Failed, 61_075)));

        assert_eq!(read_trace_events(&bare), read_trace_events(&bracketed));
        let tree = |path: &Path| {
            render_run_tree(&path.display().to_string(), WIDTH)
                .expect("the real writer's output reads back")
        };
        let want = [
            "  $ printf '部署 🚀 \"step\" 2'",
            "  reviewer — 審查  claude",
            "  reviewer — 審查  done in 1m1s, 9 turns, 48.2k tokens, $0.42",
            "  $ false",
        ];
        assert_eq!(tree(&bare), want);
        let mut rooted = vec!["main"];
        rooted.extend(want);
        assert_eq!(tree(&bracketed), rooted);

        let (bare_events, bare_span, bare_root) = read_trace_and_span(&bare);
        assert_eq!(bare_events, read_trace_events(&bare));
        assert_eq!((bare_span, bare_root), (RunSpan::Unrecorded, String::new()));
        let (bracketed_events, bracketed_span, bracketed_root) = read_trace_and_span(&bracketed);
        assert_eq!(bracketed_root, "main");
        assert_eq!(bracketed_events, read_trace_events(&bracketed));
        assert_eq!(
            bracketed_span,
            RunSpan::Ended {
                verdict: RunVerdict::Failed,
                elapsed_ms: 61_075
            }
        );
    }

    #[test]
    fn parses_run_records() {
        // The run records fold into the span in order, and the node lines between them
        // still come back as events. An unknown outcome (a newer writer's) reads as
        // failed; a truncated end record is dropped like any malformed line.
        let dir = tempfile::tempdir().expect("tempdir");
        let span_of = |body: &str| {
            let path = dir.path().join(TRACE_FILE);
            std::fs::write(&path, body).expect("write trace");
            let (events, span, _) = read_trace_and_span(&path);
            (events, span)
        };
        let began = "{\"ev\":\"began\",\"root\":\"main\"}";
        let node = format!(
            "{}\n{}",
            opened_line(1, "null", "cmd", "echo one"),
            closed_line(1, "ok", 1)
        );

        let (events, span) = span_of(&format!("{began}\n{node}\n"));
        assert_eq!(span, RunSpan::Begun);
        assert_eq!(events.len(), 2, "the nodes are still events");

        let (events, span) = span_of(&format!(
            "{began}\n{node}\n{{\"ev\":\"ended\",\"outcome\":\"failed\",\"elapsed_ms\":7}}\n"
        ));
        assert_eq!(
            span,
            RunSpan::Ended {
                verdict: RunVerdict::Failed,
                elapsed_ms: 7
            }
        );
        assert_eq!(events.len(), 2);

        let (_, span) = span_of(&format!(
            "{began}\n{node}\n{{\"ev\":\"ended\",\"outcome\":\"ok\",\"elapsed_ms\":3012}}\n"
        ));
        assert_eq!(
            span,
            RunSpan::Ended {
                verdict: RunVerdict::Ok,
                elapsed_ms: 3012
            }
        );

        let (_, span) = span_of(&format!(
            "{began}\n{node}\n{{\"ev\":\"ended\",\"outcome\":\"parked\",\"elapsed_ms\":41}}\n"
        ));
        assert_eq!(
            span,
            RunSpan::Ended {
                verdict: RunVerdict::Parked,
                elapsed_ms: 41
            }
        );

        let (_, span) = span_of(&format!(
            "{began}\n{node}\n{{\"ev\":\"ended\",\"outcome\":\"stopped\",\"elapsed_ms\":18}}\n"
        ));
        assert_eq!(
            span,
            RunSpan::Ended {
                verdict: RunVerdict::Stopped,
                elapsed_ms: 18
            }
        );

        let (_, span) = span_of(&format!(
            "{began}\n{{\"ev\":\"ended\",\"outcome\":\"cancelled\",\"elapsed_ms\":9}}\n"
        ));
        assert_eq!(
            span,
            RunSpan::Ended {
                verdict: RunVerdict::Failed,
                elapsed_ms: 9
            }
        );

        let (events, span) = span_of(&format!("{began}\n{node}\n{{\"ev\":\"ended\",\"outc"));
        assert_eq!(span, RunSpan::Begun, "a truncated end is dropped");
        assert_eq!(events.len(), 2);

        let (_, span) = span_of(&format!("{node}\n"));
        assert_eq!(span, RunSpan::Unrecorded);
        let (events, span) = span_of("");
        assert_eq!((events.len(), span), (0, RunSpan::Unrecorded));
    }

    #[test]
    fn the_roots_said_failed_and_call_records_round_trip_through_the_real_writer() {
        // Written through the real sink and read back by the real reader: the run's root line,
        // an agent's text under its node and under none, a failure on a node and on the run's
        // own, and a `call` node, each field escaped and wide-char text intact.
        let at = StampTime {
            year: 2026,
            month: 11,
            day: 21,
            hour: 15,
            minute: 50,
            second: 5,
            millis: 7,
        };
        let opened =
            |id: u64, parent: Option<u64>, kind: NodeKind, label: &str| TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: String::new(),
                },
                at,
            };
        let events = [
            opened(1, None, NodeKind::Call, "git.fetch(\"origin\", \"master\")"),
            opened(2, Some(1), NodeKind::Cmd, "git fetch 'origin' 'master'"),
            TraceEvent::Failed {
                id: Some(2),
                error: "exit status 128: fatal — 失敗\n\"quoted\"".into(),
            },
            TraceEvent::Closed {
                id: 2,
                status: NodeStatus::Failed,
                elapsed_ms: 31,
                out: Some(OutSize::Lines(1)),
                cost: None,
                turns: None,
                tokens: None,
            },
            TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Failed,
                elapsed_ms: 32,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
            opened(3, None, NodeKind::Agent, "reviewer"),
            TraceEvent::Said {
                parent: Some(3),
                text: "Looks fine — 問題なし ✓\nsecond \"line\"".into(),
            },
            TraceEvent::Said {
                parent: None,
                text: "said with no node open".into(),
            },
            TraceEvent::Failed {
                id: None,
                error: "daemon.afk:9: no key \"api\"".into(),
            },
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        {
            use afkd_engine::log::JsonlTraceSink;
            use afkd_engine::trace::TraceSink;
            let sink = JsonlTraceSink::new();
            let target = path.clone();
            sink.install(Box::new(move || {
                std::fs::File::create(&target)
                    .ok()
                    .map(|f| Box::new(f) as Box<dyn io::Write + Send>)
            }));
            sink.run_began("on_run(ENG-2011 — \"日本\")");
            for ev in events.clone() {
                sink.emit(ev);
            }
            sink.run_ended(RunVerdict::Failed, 90);
            sink.clear();
        }
        let (read, span, root) = read_trace_and_span(&path);
        assert_eq!(read, events);
        assert_eq!(
            span,
            RunSpan::Ended {
                verdict: RunVerdict::Failed,
                elapsed_ms: 90
            }
        );
        assert_eq!(root, "on_run(ENG-2011 — \"日本\")");
        // The tree draws the root, the call over its command and the command's failure beneath
        // it, the agent's two said texts and the run's own failure, each on one line.
        let lines = render_run_tree(&path.display().to_string(), WIDTH)
            .expect("the real writer's output reads back");
        assert_eq!(
            lines,
            [
                "on_run(ENG-2011 — \"日本\")",
                "  git.fetch(\"origin\", \"master\")",
                "    $ git fetch 'origin' 'master'",
                "      ✗ git fetch 'origin' 'master' failed: exit status 128: fatal — 失敗 \"quoted\"",
                "  reviewer",
                "    Looks fine — 問題なし ✓",
                "    second \"line\"",
                "  said with no node open",
                "  ✗ on_run failed: daemon.afk:9: no key \"api\"",
            ]
        );
    }

    #[test]
    fn a_live_narrator_and_the_file_it_wrote_print_one_tree() {
        // One adversarial run goes through a live `Narrator` whose inner sink is the real
        // `JsonlTraceSink`; the lines the narrator printed must be the lines
        // `render_run_tree` replays from the file, at a width that cuts little and at one that
        // cuts much.
        use afkd_engine::log::JsonlTraceSink;
        use afkd_engine::narrate::{Level, Narration, Narrator};
        use afkd_engine::testutil::RecordingSink;
        use afkd_engine::trace::TraceSink;
        use std::sync::Arc;

        const ROOT: &str = "on_run(ENG-2013 — \"木\")";
        let at = StampTime {
            year: 2026,
            month: 11,
            day: 22,
            hour: 8,
            minute: 43,
            second: 59,
            millis: 1,
        };
        let opened = |id: u64, parent: Option<u64>, kind: NodeKind, label: &str, detail: &str| {
            TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent,
                    kind,
                    label: label.into(),
                    detail: detail.into(),
                },
                at,
            }
        };
        let closed = |id: u64, status: NodeStatus| TraceEvent::Closed {
            id,
            status,
            elapsed_ms: 1_500,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        };
        let failed = |id: Option<u64>, error: &str| TraceEvent::Failed {
            id,
            error: error.into(),
        };
        let wide = format!("printf '{}'", "広い ".repeat(60));
        let events = [
            // Nested procs, their arguments wide, quoted and holding a newline.
            opened(1, None, NodeKind::Workflow, "build(\"a\nb\", 'q', 1)", ""),
            opened(
                2,
                Some(1),
                NodeKind::Workflow,
                "inner(\"日本\" , \"x\ty\")",
                "",
            ),
            // A silent sandbox and sleep, a `$` line and an exec.
            opened(3, Some(2), NodeKind::Sandbox, "sandbox", "net off"),
            opened(4, Some(3), NodeKind::Sleep, "sleep 2s", ""),
            closed(4, NodeStatus::Ok),
            opened(5, Some(3), NodeKind::Cmd, "make 'all'", ""),
            closed(5, NodeStatus::Ok),
            opened(6, Some(3), NodeKind::Cmd, "git status", "exec"),
            closed(6, NodeStatus::Ok),
            closed(3, NodeStatus::Ok),
            // A call over a failing command, the error on several lines.
            opened(
                7,
                Some(2),
                NodeKind::Call,
                "git.fetch(\"origin\", \"master\")",
                "",
            ),
            opened(8, Some(7), NodeKind::Cmd, "git fetch 'origin' 'master'", ""),
            failed(
                Some(8),
                "exit status 128: fatal — 失敗\n\"quoted\"\nthird line",
            ),
            closed(8, NodeStatus::Failed),
            closed(7, NodeStatus::Failed),
            // An agent whose text spans lines, with blank ones and CJK, its tools nested, its
            // close carrying usage.
            opened(
                9,
                Some(2),
                NodeKind::Agent,
                "ag",
                "Respond with 日本語\nplease",
            ),
            TraceEvent::Said {
                parent: Some(9),
                text: "Looks good — 日本語\n\n   \nsecond  \n".into(),
            },
            opened(10, Some(9), NodeKind::Tool, "Read", "src/main.rs"),
            opened(11, Some(10), NodeKind::Tool, "Bash", "ls -la"),
            closed(11, NodeStatus::Ok),
            closed(10, NodeStatus::Ok),
            TraceEvent::Closed {
                id: 9,
                status: NodeStatus::Ok,
                elapsed_ms: 3_900,
                out: None,
                cost: Some(0.126),
                turns: Some(2),
                tokens: Some(16_499),
            },
            // An agent that failed, its error held for its end line.
            opened(12, Some(2), NodeKind::Agent, "rv", "claude"),
            failed(Some(12), "timed out\nafter 3s"),
            closed(12, NodeStatus::Failed),
            // Interleaved parallel branches, each a call over commands.
            opened(13, Some(2), NodeKind::Parallel, "parallel", ""),
            opened(14, Some(13), NodeKind::Call, "left(1)", ""),
            opened(15, Some(13), NodeKind::Call, "right(2)", ""),
            opened(16, Some(14), NodeKind::Cmd, "echo l1", ""),
            opened(17, Some(15), NodeKind::Cmd, "echo r1", ""),
            closed(16, NodeStatus::Ok),
            opened(18, Some(14), NodeKind::Cmd, "echo l2", ""),
            closed(17, NodeStatus::Ok),
            closed(18, NodeStatus::Ok),
            closed(14, NodeStatus::Ok),
            closed(15, NodeStatus::Ok),
            closed(13, NodeStatus::Ok),
            // A relabel the failure beneath it names.
            opened(19, Some(2), NodeKind::Http, "POST 127.0.0.1:9", ""),
            TraceEvent::Relabeled {
                id: 19,
                label: "POST 127.0.0.1:9 refused".into(),
            },
            failed(Some(19), "connection refused"),
            closed(19, NodeStatus::Failed),
            closed(2, NodeStatus::Failed),
            // A line wider than the cut, and the run's own fault.
            opened(20, Some(1), NodeKind::Cmd, &wide, ""),
            closed(20, NodeStatus::Ok),
            closed(1, NodeStatus::Failed),
            failed(None, "daemon.afk:9: no key \"api\""),
        ];

        let dir = tempfile::tempdir().expect("tempdir");
        for width in [120, 40] {
            let path = dir.path().join(format!("trace-{width}.jsonl"));
            let file = Arc::new(JsonlTraceSink::new());
            let target = path.clone();
            file.install(Box::new(move || {
                std::fs::File::create(&target)
                    .ok()
                    .map(|f| Box::new(f) as Box<dyn io::Write + Send>)
            }));
            file.run_began(ROOT);
            let recorded = RecordingSink::shared();
            let narrator = Narrator::new(
                Arc::clone(&file) as Arc<dyn TraceSink>,
                Narration {
                    sink: Arc::clone(&recorded) as Arc<dyn afkd_engine::log::LogSink>,
                    prefix: Arc::from(&b""[..]),
                    level: Level::Every,
                    width,
                },
                ROOT,
            );
            for event in events.clone() {
                narrator.emit(event);
            }
            file.run_ended(RunVerdict::Failed, 4_000);
            file.clear();

            let live: Vec<String> = recorded
                .texts()
                .iter()
                .map(|text| text.strip_suffix('\n').unwrap_or(text).to_owned())
                .collect();
            let offline = render_run_tree(&path.display().to_string(), width)
                .expect("the real writer's output reads back");
            assert_eq!(live, offline, "width {width}");
            // Not vacuous: the run printed a cut line, a failure and what an agent said.
            assert!(live.iter().any(|l| l.ends_with('…')), "{live:#?}");
            assert!(
                live.iter().any(|l| l.trim_start().starts_with('✗')),
                "{live:#?}"
            );
            assert!(live.iter().any(|l| l.contains("Looks good")), "{live:#?}");
        }
    }

    #[test]
    fn trace_jsonl_stays_one_compact_record_per_line() {
        // Boundary guard: `*.jsonl` is one compact JSON object per line — the
        // newline-delimited contract every line reader (afkd trace / backfill)
        // depends on. A "helpful" prettifier would collapse the line count and put
        // newlines *inside* a record; this pins against that. Adversarial input:
        // labels/details carrying embedded newlines and unicode, which a compact
        // serializer escapes in-string but a pretty one would splay across lines.
        use afkd_engine::log::JsonlTraceSink;
        use afkd_engine::trace::TraceSink;

        let at = StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 9,
            minute: 30,
            second: 15,
            millis: 250,
        };
        let opened = |id: u64, parent: Option<u64>, label: &str, detail: &str| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind: NodeKind::Cmd,
                label: label.into(),
                detail: detail.into(),
            },
            at,
        };
        let closed = |id: u64| TraceEvent::Closed {
            id,
            status: NodeStatus::Ok,
            elapsed_ms: 0,
            out: Some(OutSize::Lines(0)),
            cost: None,
            turns: None,
            tokens: None,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let sink = JsonlTraceSink::new();
        let target = path.clone();
        sink.install(Box::new(move || {
            std::fs::File::create(&target)
                .ok()
                .map(|f| Box::new(f) as Box<dyn io::Write + Send>)
        }));
        let events = [
            opened(1, None, "wf", "a détail\nspanning\nlines"),
            opened(2, Some(1), "echo\nmulti", "café ☕"),
            closed(2),
            closed(1),
        ];
        let n = events.len();
        for ev in events {
            sink.emit(ev);
        }
        sink.clear();

        let body = std::fs::read_to_string(&path).expect("the real writer's jsonl reads back");
        // One physical line per record — embedded newlines stayed escaped inside
        // their string values, not splayed across the file.
        assert_eq!(
            body.trim_end().lines().count(),
            n,
            "one compact record per line; body=\n{body}"
        );
        for line in body.trim_end().lines() {
            let v: serde_json::Value =
                serde_json::from_str(line).expect("each jsonl line parses independently");
            assert!(v.is_object(), "each jsonl record is a JSON object: {line}");
        }
    }

    #[test]
    fn resolve_target_reads_a_run_in_flight_off_the_live_base() {
        // A `<service>/<run>` still in flight resolves under the live base, in any spelling;
        // one in both bases, mid-copy, resolves to the kept copy; a miss names the kept path,
        // a run's durable home.
        let state = tempfile::tempdir().expect("tempdir");
        let temp = tempfile::tempdir().expect("tempdir");
        let bases = RunBases {
            kept: Some(state.path().join(RUNS_LEAF)),
            live: Some(temp.path().join("afkd").join(RUNS_LEAF)),
        };
        let plant = |base: &Option<PathBuf>, run: &str| {
            let dir = base.as_ref().expect("a base").join("lun.blocker").join(run);
            std::fs::create_dir_all(&dir).expect("mkdir run");
            std::fs::write(dir.join(TRACE_FILE), "").expect("touch trace");
            dir.join(TRACE_FILE)
        };
        let live = plant(&bases.live, "261028-101500-1");
        let copied = plant(&bases.kept, "261028-091500-1");
        plant(&bases.live, "261028-091500-1");
        for spelling in ["lun.blocker", "Lun.Blocker"] {
            assert_eq!(
                resolve_target(&format!("{spelling}/261028-101500-1"), &bases).unwrap(),
                live,
            );
        }
        assert_eq!(
            resolve_target("lun.blocker/261028-091500-1", &bases).unwrap(),
            copied
        );
        let got = resolve_target("lun.blocker/261028-000000-1", &bases);
        let want = state
            .path()
            .join(RUNS_LEAF)
            .join("lun.blocker")
            .join("261028-000000-1")
            .join(TRACE_FILE);
        assert!(
            matches!(&got, Err(ReadTraceError::NotFound(path)) if *path == want),
            "{got:?}"
        );
    }

    #[test]
    fn resolve_target_reaches_every_spelling_or_names_why_not() {
        // An existing file resolves to itself and an existing dir to
        // `<dir>/trace.jsonl`, neither consulting the home anchor. `afkd trace
        // <service>/<run>` takes the service as the user knows it and reaches the folded dir
        // the writer minted — a packaged instance copy in mixed case (the last-`/` split
        // keeps the dotted name whole), every case spelling of one corpus (a PascalCase
        // rename does not orphan the runs before it), and a non-ASCII name an ASCII-only
        // fold would miss. Expected paths are spelled literally, not re-derived through the
        // seam. A run that does not exist is `NotFound`; with no home anchor, `HomeUnset`.
        // A pure seam, so the home is passed in (no process-env mutation).
        let home = tempfile::tempdir().expect("tempdir");
        let plant = |service: &str, run: &str| {
            let dir = home.path().join(RUNS_LEAF).join(service).join(run);
            std::fs::create_dir_all(&dir).expect("mkdir run");
            std::fs::write(dir.join(TRACE_FILE), "").expect("touch trace");
            dir.join(TRACE_FILE)
        };
        let copy = plant("selfdev.develop.1", "260721-171415-card-4uXsZDD0-1");
        let flat = plant("prune_runs", "260721-171415-m");
        let run = "260910-072958-card-40NPzFzr-1";
        let corpus = plant("afkd.develop", run);
        let wide = plant("münchen.bereitstellung", run);
        let dir = copy.parent().expect("the run dir").to_path_buf();
        let mut rows = vec![
            (copy.display().to_string(), copy.clone()),
            (dir.display().to_string(), copy.clone()),
            (
                "Selfdev.Develop.1/260721-171415-card-4uXsZDD0-1".to_owned(),
                copy.clone(),
            ),
            ("prune_runs/260721-171415-m".to_owned(), flat),
            (format!("MÜNCHEN.Bereitstellung/{run}"), wide),
        ];
        for spelling in [
            "afkd.develop",
            "Afkd.Develop",
            "AFKD.DEVELOP",
            "aFKD.dEVELOP",
        ] {
            rows.push((format!("{spelling}/{run}"), corpus.clone()));
        }
        let kept = RunBases::kept(home.path().join(RUNS_LEAF));
        for (target, want) in rows {
            assert_eq!(resolve_target(&target, &kept).unwrap(), want, "{target}");
        }
        assert_eq!(
            resolve_target(&copy.display().to_string(), &RunBases::default()).unwrap(),
            copy
        );
        let got = resolve_target("no_such_service/260101-000000", &kept);
        assert!(matches!(got, Err(ReadTraceError::NotFound(_))), "{got:?}");
        let got = resolve_target("svc/run", &RunBases::default());
        assert!(matches!(got, Err(ReadTraceError::HomeUnset)), "{got:?}");
    }
}
