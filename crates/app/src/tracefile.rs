//! Offline read-back of a completed run's tree from its persisted `trace.jsonl`
//! (ADR-0068 decision 5, the on-disk counterpart of the live-only attach).
//!
//! Every supervised run writes its full node tree to `trace.jsonl` beside `run.log`
//! (`JsonlTraceSink`, `crate::engine::log`); the daemon keeps **no** ring, so a completed
//! run's tree is otherwise unrecoverable in the tool. This module is the **inverse of the
//! wire fold**, off the hot path: it parses each `trace.jsonl` line into an engine
//! [`TraceEvent`], folds the stream through the **same** [`TraceTree`] the live client
//! runs, and renders it through the **same** ratatui-free [`render_offline`] the run tree
//! uses — so the offline tree equals the live one, and the fold's four
//! loss-reconciliation rules give a truncated/killed file graceful degradation for free
//! once a malformed *line* is dropped at parse.
//!
//! **The deserializer lives here, not in the engine.** The engine is serializer-free by
//! invariant (ADR-0006 §3/§5, ADR-0059) — its hand-rolled `render_event` writer avoids one
//! deliberately — so the matching *reader* belongs in `app`, which already owns the
//! wire↔engine trace map ([`crate::trace_to_engine`]) and depends on `serde_json`. The
//! write schema (`log.rs::render_event`) is the read contract: these mirror structs decode
//! the *same* JSON shape, a new reader, not a second shape.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};
use afkd_tui::{render_offline, TraceTree};
use serde::Deserialize;

use crate::paths::{anchor_unset, state_dir, Family, RUNS_LEAF};

/// The fixed per-run trace filename (ADR-0068), mirroring `afkd_system::service`'s reserved
/// name — the sibling of `run.log` inside each run's scratch dir. `pub(crate)` so the
/// on-attach backfill ([`crate::backfill`]) names the same file.
pub(crate) const TRACE_FILE: &str = "trace.jsonl";

/// The render width the offline tree is laid out to. A fixed constant (not the terminal
/// size) so both the OUT and TOOK rail columns show and the dump is deterministic — an
/// offline inspector, not a reflowing live view.
pub const TRACE_RENDER_WIDTH: usize = 100;

/// Why an offline `trace.jsonl` read could not be turned into a tree.
#[derive(Debug)]
pub enum TraceReadError {
    /// A `<service>/<run>` argument was given but no anchor is set (`$AFKD_HOME` /
    /// `$XDG_STATE_HOME` / `$HOME`), so the default `~/.local/state/afkd/runs` base
    /// cannot be formed.
    HomeUnset,
    /// The resolved `trace.jsonl` does not exist (no such run, or the run opened no node
    /// so left no file).
    NotFound(PathBuf),
    /// The file exists but could not be read.
    Io(io::Error),
}

impl fmt::Display for TraceReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TraceReadError::HomeUnset => write!(
                f,
                "{} to resolve a run under its {RUNS_LEAF}/ (pass a path to the \
                 trace.jsonl instead)",
                anchor_unset(Family::State)
            ),
            TraceReadError::NotFound(path) => {
                write!(f, "no trace found at {}", path.display())
            }
            TraceReadError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for TraceReadError {}

/// Resolve, read, fold, and render a completed run's tree from its `trace.jsonl`, returning
/// the rendered lines. `arg` is resolved by [`resolve_target`] (a file, a run dir, or
/// a `<service>/<run>` under `~/.local/state/afkd/runs`); malformed lines are dropped, and
/// the fold's loss rules render whatever parsed without panicking.
pub fn render_run_tree(arg: &str, pane_w: usize) -> Result<Vec<String>, TraceReadError> {
    let path = resolve_target(arg, state_dir().as_deref())?;
    // Read here (not via `read_trace_events`) so a genuine read fault surfaces as `Io`
    // rather than degrading to an empty tree — the offline reader reports the miss, where
    // the best-effort backfill silently yields nothing.
    let body = std::fs::read_to_string(&path).map_err(TraceReadError::Io)?;
    let mut tree = TraceTree::default();
    // Track the latest civil `at` seen — the `now` a still-open (truncated/killed) node's
    // TOOK measures against, so a leftover node reads ~0.0s rather than a bogus span. A
    // fully-closed run never reads it (its nodes carry `elapsed_ms`).
    let mut max_at = ZERO_STAMP;
    for event in events_from_body(&body) {
        if let TraceEvent::Opened { at, .. } = &event {
            if epoch_key(at) > epoch_key(&max_at) {
                max_at = *at;
            }
        }
        tree.apply(event);
    }
    Ok(render_offline(&tree, pane_w, max_at))
}

/// Read and parse a whole `trace.jsonl` into its engine [`TraceEvent`] stream, dropping
/// malformed / truncated / unknown-`ev` lines. Best-effort: a missing or unreadable
/// file yields an empty vector, never an error — the on-attach backfill ([`crate::backfill`])
/// folds whatever parsed and degrades silently otherwise. The offline `render_run_tree`
/// reader shares the same per-line parse ([`events_from_body`]) but reads separately so it
/// can distinguish a read fault.
pub(crate) fn read_trace_events(path: &Path) -> Vec<TraceEvent> {
    events_from_body(&std::fs::read_to_string(path).unwrap_or_default())
}

/// Where a run stands by its own records (`log.rs`'s `run_began`/`run_ended`), apart from its
/// nodes: the one thing that tells a run between two top-level steps — every root closed —
/// from one that has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunSpan {
    /// No beginning record: a trace written before the records existed.
    Unrecorded,
    /// Begun and not ended: still in flight, or its daemon went away mid-run.
    Begun,
    /// Ended, with the run's outcome and wall time.
    Ended { ok: bool, elapsed_ms: u64 },
}

/// Read a whole `trace.jsonl` into its engine [`TraceEvent`] stream **and** the run's
/// [`RunSpan`], in one pass — the verdict's reader ([`crate::backfill`]). Best-effort like
/// [`read_trace_events`]: the events are exactly what it yields (the run records are not
/// events), and a malformed record is dropped like any malformed line. One file holds one
/// run, so the records fold in order and the last one wins.
pub(crate) fn read_trace_and_span(path: &Path) -> (Vec<TraceEvent>, RunSpan) {
    let body = std::fs::read_to_string(path).unwrap_or_default();
    let mut events = Vec::new();
    let mut span = RunSpan::Unrecorded;
    for line in body.lines() {
        if let Some(event) = trace_line_to_engine(line) {
            events.push(event);
            continue;
        }
        match serde_json::from_str(line) {
            Ok(JsonlRunRecord::Began) => span = RunSpan::Begun,
            Ok(JsonlRunRecord::Ended {
                outcome,
                elapsed_ms,
            }) => {
                span = RunSpan::Ended {
                    // An unknown outcome (a newer writer's) reads as failed, as an unknown
                    // `status` degrades to `Failed`.
                    ok: outcome == "ok",
                    elapsed_ms,
                }
            }
            Err(_) => {}
        }
    }
    (events, span)
}

/// Parse every physical line of a `trace.jsonl` body into engine events, dropping the
/// malformed ones — the single fold both the offline renderer and the on-attach
/// backfill run, so neither carries a parallel parse loop.
fn events_from_body(body: &str) -> Vec<TraceEvent> {
    body.lines().filter_map(trace_line_to_engine).collect()
}

/// A pure seam — the env read (`state_dir()`) lives in the caller, mirroring
/// [`crate::runs_base`], so the resolution is deterministically testable.
///
/// The service is named as the user knows it, so its segment is encoded by
/// [`afkd_lang::name_segment`] (`afkd::prune_runs` → `afkd.prune_runs`) to reach the dir the
/// writer minted. Only the part before the **last** `/` is encoded — a blanket replace would
/// mangle an absolute path that legitimately contains `::`, which the file/dir branches above
/// must keep resolving verbatim.
fn resolve_target(arg: &str, state: Option<&Path>) -> Result<PathBuf, TraceReadError> {
    let raw = Path::new(arg);
    if raw.is_file() {
        return Ok(raw.to_path_buf());
    }
    if raw.is_dir() {
        return Ok(raw.join(TRACE_FILE));
    }
    let state = state.ok_or(TraceReadError::HomeUnset)?;
    let qualified = match arg.rsplit_once('/') {
        Some((service, run)) => Path::new(&afkd_lang::name_segment(service)).join(run),
        None => PathBuf::from(afkd_lang::name_segment(arg)),
    };
    let path = state.join(RUNS_LEAF).join(qualified).join(TRACE_FILE);
    if path.is_file() {
        Ok(path)
    } else {
        Err(TraceReadError::NotFound(path))
    }
}

/// A zeroed civil stamp — the fallback for an unparseable `at` (so the node still renders)
/// and the seed for the max-`at` scan. `pub(crate)` so the log reader ([`crate::logfile`])
/// shares the exact degradation sentinel for an unparseable `run.log` stamp prefix.
pub(crate) const ZERO_STAMP: StampTime = StampTime {
    year: 0,
    month: 0,
    day: 0,
    hour: 0,
    minute: 0,
    second: 0,
    millis: 0,
};

/// One `trace.jsonl` line, tagged on `ev` — the serde mirror of `log.rs::render_event`'s
/// two shapes. `#[serde(tag = "ev")]` makes an unrecognized `ev` (a newer writer's event) a
/// decode error, which [`trace_line_to_engine`] drops. The run's own records are not
/// events: this drops them too, and [`read_trace_and_span`] reads them apart.
#[derive(Deserialize)]
#[serde(tag = "ev", rename_all = "lowercase")]
enum JsonlEvent {
    /// A node opening: identity + pre-run facts + the ASCII civil stamp.
    Opened {
        id: u64,
        parent: Option<u64>,
        kind: String,
        label: String,
        detail: String,
        at: String,
    },
    /// A node closing: its terminal outcome and usage.
    Closed {
        id: u64,
        status: String,
        elapsed_ms: u64,
        out: Option<JsonlOut>,
        cost: Option<f64>,
        turns: Option<u32>,
        tokens: Option<u64>,
    },
    /// An open node's headline label changing mid-step (a `times` loop's pass counter).
    Relabeled { id: u64, label: String },
}

/// A run's own record in `trace.jsonl` — the serde mirror of `log.rs`'s `RUN_BEGAN` and
/// `render_run_ended` lines, read by [`read_trace_and_span`].
#[derive(Deserialize)]
#[serde(tag = "ev", rename_all = "lowercase")]
enum JsonlRunRecord {
    /// The run's body has begun.
    Began,
    /// The run's body has returned: `outcome` is `ok` or `failed`, `elapsed_ms` its wall time.
    Ended { outcome: String, elapsed_ms: u64 },
}

/// A `Closed` line's `out` object — externally tagged, mirroring `push_out_size`'s
/// `{"lines":N}` / `{"bytes":N}` / `{"diff":{…}}` byte for byte (serde's default
/// representation with lowercase variant names).
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum JsonlOut {
    Lines(u64),
    Bytes(u64),
    Diff { added: u64, removed: u64 },
}

/// Parse one `trace.jsonl` line into an engine [`TraceEvent`], or `None` when the line is
/// malformed / truncated / carries an unknown `ev` (the line is dropped, not faulted).
/// The skew-degradation rules mirror `top.rs`: an unknown `kind` folds to `Cmd`, an unknown
/// `status` to `Failed`.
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
    })
}

/// The inverse of `log.rs::node_kind_str`: the lowercase wire name → [`NodeKind`]. An
/// unrecognized kind (a newer writer's) degrades to `Cmd` — a neutral leaf the fold places
/// by id, not by kind (mirroring `top.rs`'s `kind_to_engine`).
fn kind_from_str(kind: &str) -> NodeKind {
    match kind {
        "workflow" => NodeKind::Workflow,
        "agent" => NodeKind::Agent,
        "cmd" => NodeKind::Cmd,
        "tool" => NodeKind::Tool,
        "sandbox" => NodeKind::Sandbox,
        "worktree" => NodeKind::Worktree,
        "guard" => NodeKind::Guard,
        "parallel" => NodeKind::Parallel,
        "repeat" => NodeKind::Repeat,
        "sleep" => NodeKind::Sleep,
        "fs" => NodeKind::Fs,
        "lifecycle" => NodeKind::Lifecycle,
        _ => NodeKind::Cmd,
    }
}

/// The inverse of `log.rs::node_status_str`: the lowercase wire name → [`NodeStatus`]. An
/// unrecognized status degrades to `Failed` (a terminal close), mirroring `top.rs`'s
/// `status_to_engine`.
fn status_from_str(status: &str) -> NodeStatus {
    match status {
        "ok" => NodeStatus::Ok,
        "failed" => NodeStatus::Failed,
        "skipped" => NodeStatus::Skipped,
        "killed" => NodeStatus::Killed,
        "running" => NodeStatus::Running,
        _ => NodeStatus::Failed,
    }
}

/// Map a decoded [`JsonlOut`] to the engine's [`OutSize`] — the inverse of `push_out_size`.
fn out_from_jsonl(out: JsonlOut) -> OutSize {
    match out {
        JsonlOut::Lines(n) => OutSize::Lines(n),
        JsonlOut::Bytes(n) => OutSize::Bytes(n),
        JsonlOut::Diff { added, removed } => OutSize::Diff { added, removed },
    }
}

/// Parse the 19-byte `yymmdd hh:mm:ss.sss` stamp `StampTime::format` writes back into a
/// [`StampTime`]. The year is lossy on disk (only `yy`), so it is reconstructed as
/// `2000 + yy` — immaterial to the render (a closed node reads `elapsed_ms`, not `at`). A
/// malformed stamp degrades to [`ZERO_STAMP`] so the node still renders. `pub(crate)`
/// so the log reader ([`crate::logfile`]) parses a `run.log` line's identical 19-byte stamp
/// prefix through the same code.
pub(crate) fn parse_at(s: &str) -> StampTime {
    parse_at_opt(s).unwrap_or(ZERO_STAMP)
}

/// The fallible core of [`parse_at`]: slice the fixed-width fields by their byte offsets
/// (the exact layout `StampTime::format` writes) and parse each, or `None` on any fault.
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

/// A monotone integer key ordering two civil stamps — enough to pick the latest `at` seen
/// (for the still-open-node `now`); zone-naive, like the run's own single-clock stamps.
fn epoch_key(t: &StampTime) -> i64 {
    ((((((t.year as i64 * 13 + t.month as i64) * 32 + t.day as i64) * 24 + t.hour as i64) * 60
        + t.minute as i64)
        * 60
        + t.second as i64)
        * 1000)
        + t.millis as i64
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

    #[test]
    fn parses_an_opened_line_to_an_engine_event() {
        // The exact `render_event` `Opened` shape decodes: fields carry across, the stamp
        // parses (year reconstructed 2000 + yy), and the kind maps.
        let ev = trace_line_to_engine(&opened_line(1, "null", "workflow", "wf"))
            .expect("a well-formed opened line parses");
        match ev {
            TraceEvent::Opened { node, at } => {
                assert_eq!(node.id, 1);
                assert_eq!(node.parent, None);
                assert_eq!(node.kind, NodeKind::Workflow);
                assert_eq!(node.label, "wf");
                assert_eq!(at.year, 2026);
                assert_eq!(at.month, 7);
                assert_eq!(at.millis, 250);
            }
            other => panic!("expected Opened, got {other:?}"),
        }
    }

    #[test]
    fn parses_a_closed_line_with_a_tagged_out() {
        let ev = trace_line_to_engine(&closed_line(1, "ok", 3)).expect("closed parses");
        match ev {
            TraceEvent::Closed {
                id, status, out, ..
            } => {
                assert_eq!(id, 1);
                assert_eq!(status, NodeStatus::Ok);
                assert_eq!(out, Some(OutSize::Lines(3)));
            }
            other => panic!("expected Closed, got {other:?}"),
        }
    }

    #[test]
    fn out_variants_decode_byte_for_byte() {
        // `{"bytes":N}` and `{"diff":{…}}` mirror `push_out_size` — a plain externally
        // tagged enum, no custom visitor.
        let bytes = "{\"ev\":\"closed\",\"id\":1,\"status\":\"ok\",\"elapsed_ms\":0,\
                     \"out\":{\"bytes\":42},\"cost\":null,\"turns\":null,\"tokens\":null}";
        let diff = "{\"ev\":\"closed\",\"id\":1,\"status\":\"ok\",\"elapsed_ms\":0,\
                    \"out\":{\"diff\":{\"added\":3,\"removed\":1}},\"cost\":null,\
                    \"turns\":null,\"tokens\":null}";
        assert!(matches!(
            trace_line_to_engine(bytes),
            Some(TraceEvent::Closed {
                out: Some(OutSize::Bytes(42)),
                ..
            })
        ));
        assert!(matches!(
            trace_line_to_engine(diff),
            Some(TraceEvent::Closed {
                out: Some(OutSize::Diff {
                    added: 3,
                    removed: 1
                }),
                ..
            })
        ));
    }

    #[test]
    fn parses_a_relabeled_line_to_an_engine_event() {
        // The reader mirror of `render_event`'s `Relabeled` shape — including a label that
        // carries escapes and wide/unicode chars, which must survive the JSON decode.
        assert_eq!(
            trace_line_to_engine("{\"ev\":\"relabeled\",\"id\":7,\"label\":\"times 2/3\"}"),
            Some(TraceEvent::Relabeled {
                id: 7,
                label: "times 2/3".into(),
            })
        );
        assert_eq!(
            trace_line_to_engine(
                "{\"ev\":\"relabeled\",\"id\":7,\"label\":\"🚀 \\\"部署\\\"\\tstep\\n2\"}"
            ),
            Some(TraceEvent::Relabeled {
                id: 7,
                label: "🚀 \"部署\"\tstep\n2".into(),
            })
        );
    }

    #[test]
    fn a_malformed_line_is_dropped() {
        // Garbage, a truncated (partial) object, and an unknown `ev` all yield `None`.
        assert!(trace_line_to_engine("not json at all").is_none());
        assert!(trace_line_to_engine("{\"ev\":\"opened\",\"id\":1,").is_none());
        assert!(trace_line_to_engine("{\"ev\":\"reticulated\",\"id\":1}").is_none());
    }

    #[test]
    fn an_unknown_kind_folds_to_cmd_and_unknown_status_to_failed() {
        // The skew-degradation posture mirrors `top.rs`: a newer writer's kind/status never
        // faults the reader.
        let ev = trace_line_to_engine(&opened_line(1, "null", "quantum", "x"))
            .expect("unknown kind still parses");
        assert!(matches!(
            ev,
            TraceEvent::Opened { node, .. } if node.kind == NodeKind::Cmd
        ));
        let ev = trace_line_to_engine(&closed_line(1, "exploded", 0)).expect("closed parses");
        assert!(matches!(
            ev,
            TraceEvent::Closed {
                status: NodeStatus::Failed,
                ..
            }
        ));
    }

    #[test]
    fn a_malformed_stamp_degrades_to_zero() {
        // A short/garbled `at` still renders the node (zeroed stamp), never a panic.
        assert_eq!(parse_at("nope"), ZERO_STAMP);
        assert_eq!(parse_at(""), ZERO_STAMP);
    }

    #[test]
    fn render_run_tree_reads_a_file_and_renders_the_nested_tree() {
        // A root `wf` with two `cmd` children, closed `Ok`, renders as
        // three nested rows carrying the `⚙`/`wf` icons, the `0 ln` OUT, and the `✓` ST.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
            opened_line(1, "null", "workflow", "wf"),
            opened_line(2, "1", "cmd", "true"),
            closed_line(2, "ok", 0),
            opened_line(3, "1", "cmd", "false"),
            closed_line(3, "ok", 0),
            closed_line(1, "ok", 0),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write trace");

        let lines = render_run_tree(&path.display().to_string(), TRACE_RENDER_WIDTH)
            .expect("a well-formed trace renders");
        assert_eq!(lines.len(), 3, "root + two children: {lines:?}");
        assert!(lines[0].contains("wf"), "root wf row: {}", lines[0]);
        assert!(lines[1].contains("true"), "first child: {}", lines[1]);
        assert!(lines[2].contains("false"), "second child: {}", lines[2]);
        for line in &lines {
            assert!(line.contains("✓"), "every closed-ok row shows ✓: {line}");
        }
        assert!(
            lines[1].contains("0 ln"),
            "a silent cmd shows 0 ln OUT: {}",
            lines[1]
        );
    }

    /// A pinned `Relabeled` line copied verbatim from the engine writer's shape.
    fn relabeled_line(id: u64, label: &str) -> String {
        format!("{{\"ev\":\"relabeled\",\"id\":{id},\"label\":\"{label}\"}}")
    }

    #[test]
    fn render_run_tree_shows_a_loops_final_pass_count() {
        // An offline `afkd trace` of a past run shows the loop's settled pass count.
        // The run is a `times 3` loop that `break`s after two passes, so the last relabel
        // on disk is `times 2/3` — the row must read that, never the `times 3` it opened
        // with (which would claim a pass that never ran).
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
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

        let lines = render_run_tree(&path.display().to_string(), TRACE_RENDER_WIDTH)
            .expect("a well-formed trace renders");
        let loop_row = lines
            .iter()
            .find(|l| l.contains("times"))
            .unwrap_or_else(|| panic!("no loop row: {lines:?}"));
        assert!(
            loop_row.contains("times 2/3"),
            "the loop row reads its settled pass count: {loop_row}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("times 3 ")),
            "the as-opened `times 3` is not shown once relabelled: {lines:?}"
        );
    }

    #[test]
    fn a_truncated_run_renders_what_parsed_without_panicking() {
        // A killed run — a valid pair, a garbage line, an unknown-kind open, a
        // truncated final line, and an `Opened` with no `Closed` — renders the parsed
        // nodes (the never-closed one as Running/Unknown) and does not panic.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TRACE_FILE);
        let body = [
            opened_line(1, "null", "workflow", "wf"),
            "!!! garbage !!!".to_string(),
            opened_line(2, "1", "quantum", "mystery"),
            closed_line(2, "ok", 0),
            opened_line(3, "1", "cmd", "never-closes"),
            "{\"ev\":\"clos".to_string(),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write trace");

        let lines = render_run_tree(&path.display().to_string(), TRACE_RENDER_WIDTH)
            .expect("a truncated trace still renders");
        assert!(
            lines.iter().any(|l| l.contains("mystery")),
            "the unknown-kind node folds as a cmd leaf: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("never-closes")),
            "the never-closed node still renders: {lines:?}"
        );
    }

    #[test]
    fn a_round_trip_through_the_real_writer_renders_the_wire_tree() {
        // Build engine events, write them through the **real**
        // `JsonlTraceSink` (the production writer), then read them back with
        // `render_run_tree`. Any future drift between `render_event` and this reader fails
        // here — the offline tree must equal what the wire fold would have shown.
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
                .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
        }));
        // A workflow root with two run_cmd children, all closed Ok — the shape
        // `top_folds_a_run_tree_from_the_wire` asserts via the wire.
        for ev in [
            opened(1, None, NodeKind::Workflow, "wf"),
            opened(2, Some(1), NodeKind::Cmd, "true"),
            closed(2),
            opened(3, Some(1), NodeKind::Cmd, "false"),
            closed(3),
            closed(1),
        ] {
            sink.emit(ev);
        }
        sink.clear();

        let lines = render_run_tree(&path.display().to_string(), TRACE_RENDER_WIDTH)
            .expect("the real writer's output reads back");
        assert_eq!(lines.len(), 3, "the nested wf/cmd/cmd tree: {lines:?}");
        assert!(lines[0].contains("wf"), "{}", lines[0]);
        assert!(
            lines[1].contains("true") && lines[1].contains("0 ln"),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("false"), "{}", lines[2]);
        assert!(lines.iter().all(|l| l.contains("✓")), "all ok: {lines:?}");
    }

    /// Write `events` through the real `JsonlTraceSink` to `path`, bracketed by the run's
    /// own records when `ended` is `Some` — the shape `ServiceRunner::interpret` writes.
    fn write_through_the_sink(path: &Path, events: &[TraceEvent], ended: Option<(bool, u64)>) {
        use afkd_engine::log::JsonlTraceSink;
        use afkd_engine::trace::TraceSink;

        let sink = JsonlTraceSink::new();
        let target = path.to_path_buf();
        sink.install(Box::new(move || {
            std::fs::File::create(&target)
                .ok()
                .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
        }));
        if ended.is_some() {
            sink.run_began();
        }
        for ev in events {
            sink.emit(ev.clone());
        }
        if let Some((ok, elapsed_ms)) = ended {
            sink.run_ended(ok, elapsed_ms);
        }
        sink.clear();
    }

    #[test]
    fn run_records_change_neither_the_events_nor_the_tree() {
        // The run's own records settle its verdict and nothing else. One adversarial
        // run — nested nodes, multi-line/unicode/quoted labels, a relabel, an agent close
        // with usage, a failed leaf — written bare and bracketed reads back as the same
        // events (what the dashboard backfill folds) and renders the same `afkd trace` tree.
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
        write_through_the_sink(&bracketed, &events, Some((false, 61_075)));

        assert_eq!(read_trace_events(&bare), read_trace_events(&bracketed));
        let tree = |path: &Path| {
            render_run_tree(&path.display().to_string(), TRACE_RENDER_WIDTH)
                .expect("the real writer's output reads back")
        };
        let bare_tree = tree(&bare);
        assert_eq!(bare_tree.len(), 5, "{bare_tree:?}");
        assert_eq!(bare_tree, tree(&bracketed));

        let (bare_events, bare_span) = read_trace_and_span(&bare);
        assert_eq!(bare_events, read_trace_events(&bare));
        assert_eq!(bare_span, RunSpan::Unrecorded);
        let (bracketed_events, bracketed_span) = read_trace_and_span(&bracketed);
        assert_eq!(bracketed_events, read_trace_events(&bracketed));
        assert_eq!(
            bracketed_span,
            RunSpan::Ended {
                ok: false,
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
            read_trace_and_span(&path)
        };
        let began = "{\"ev\":\"began\"}";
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
                ok: false,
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
                ok: true,
                elapsed_ms: 3012
            }
        );

        let (_, span) = span_of(&format!(
            "{began}\n{{\"ev\":\"ended\",\"outcome\":\"cancelled\",\"elapsed_ms\":9}}\n"
        ));
        assert_eq!(
            span,
            RunSpan::Ended {
                ok: false,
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
                .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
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
    fn resolve_target_reads_a_file_directly_and_a_dir_via_its_trace_jsonl() {
        // Branches i/ii of decision 2: an existing file resolves to itself; an existing dir
        // resolves to `<dir>/trace.jsonl`. Neither consults the home anchor.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join(TRACE_FILE);
        std::fs::write(&file, "").expect("touch");
        assert_eq!(
            resolve_target(&file.display().to_string(), None).unwrap(),
            file
        );
        assert_eq!(
            resolve_target(&dir.path().display().to_string(), None).unwrap(),
            file
        );
        // Adversarial: a real directory whose own name contains `::` (a legacy run dir, or any
        // path that happens to carry the separator) passed directly resolves **verbatim** — the
        // regression guard against the service-segment encoding blanket-replacing `::`.
        let legacy = dir.path().join("afkd::prune_runs");
        std::fs::create_dir(&legacy).expect("mkdir legacy");
        assert_eq!(
            resolve_target(&legacy.display().to_string(), None).unwrap(),
            legacy.join(TRACE_FILE)
        );
    }

    #[test]
    fn resolve_target_encodes_the_service_segment() {
        // `afkd trace <service>/<run>` takes the service name as the user knows it —
        // qualified with `::` — and must reach the `.`-encoded dir the writer minted. The
        // expected path is spelled literally (not re-derived through the seam), over an
        // n-segment name and a realistic stamped run leaf.
        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = home
            .path()
            .join(RUNS_LEAF)
            .join("a.b.c")
            .join("260721-171415-card-4uXsZDD0-1");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        let trace = run_dir.join(TRACE_FILE);
        std::fs::write(&trace, "").expect("touch trace");

        assert_eq!(
            resolve_target("a::b::c/260721-171415-card-4uXsZDD0-1", Some(home.path())).unwrap(),
            trace
        );
        // A flat name is unaffected, and only the segment before the **last** `/` is encoded.
        let flat = home
            .path()
            .join(RUNS_LEAF)
            .join("prune_runs")
            .join("260721-171415-m");
        std::fs::create_dir_all(&flat).expect("mkdir flat run");
        std::fs::write(flat.join(TRACE_FILE), "").expect("touch trace");
        assert_eq!(
            resolve_target("prune_runs/260721-171415-m", Some(home.path())).unwrap(),
            flat.join(TRACE_FILE)
        );
    }

    /// The encoding **folds case** too, so every spelling of one service reaches the one
    /// corpus it wrote: a PascalCase rename does not orphan the runs that came before it.
    #[test]
    fn resolve_target_reaches_one_corpus_from_every_spelling() {
        let home = tempfile::tempdir().expect("tempdir");
        let run = "260910-072958-card-40NPzFzr-1";
        let run_dir = home.path().join(RUNS_LEAF).join("afkd.develop").join(run);
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        let trace = run_dir.join(TRACE_FILE);
        std::fs::write(&trace, "").expect("touch trace");

        for spelling in [
            "afkd::develop",
            "Afkd::Develop",
            "AFKD::DEVELOP",
            "afkd.develop",
            "AFKD.DEVELOP",
        ] {
            assert_eq!(
                resolve_target(&format!("{spelling}/{run}"), Some(home.path())).unwrap(),
                trace,
                "`{spelling}` must reach the one corpus"
            );
        }

        // A non-ASCII name folds through the same seam — an ASCII-only fold would look for
        // `MÜNCHEN.Bereitstellung` and find nothing.
        let wide = home
            .path()
            .join(RUNS_LEAF)
            .join("münchen.bereitstellung")
            .join(run);
        std::fs::create_dir_all(&wide).expect("mkdir wide run");
        std::fs::write(wide.join(TRACE_FILE), "").expect("touch trace");
        assert_eq!(
            resolve_target(&format!("MÜNCHEN::Bereitstellung/{run}"), Some(home.path())).unwrap(),
            wide.join(TRACE_FILE)
        );
    }

    #[test]
    fn resolve_target_is_not_found_or_home_unset_for_a_service_run() {
        // Branch iii: a `<service>/<run>` under a home with no such run is `NotFound`; with
        // no home anchor at all it is `HomeUnset` — neither panics. A pure seam, so the home
        // is passed in (no process-env mutation, no race with the `ENV_LOCK` tests).
        let home = tempfile::tempdir().expect("tempdir");
        let got = resolve_target("no_such_service/260101-000000", Some(home.path()));
        assert!(matches!(got, Err(TraceReadError::NotFound(_))), "{got:?}");
        let got = resolve_target("svc/run", None);
        assert!(matches!(got, Err(TraceReadError::HomeUnset)), "{got:?}");
    }
}
