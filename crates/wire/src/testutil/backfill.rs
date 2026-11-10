//! The run-dir fixtures the backfill reader's tests and the client's fold tests share: trace
//! events of each shape a run persists, and run dirs written through the real
//! [`JsonlTraceSink`].

use std::path::{Path, PathBuf};

use afkd_engine::log::{JsonlTraceSink, RUN_LOG_FILE, TRACE_FILE};
use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode, TraceSink};

use crate::paths::RUNS_LEAF;
use crate::proto::ServiceState;

/// A fixed civil stamp for the fixtures.
#[must_use]
pub fn stamp() -> StampTime {
    StampTime {
        year: 2026,
        month: 7,
        day: 14,
        hour: 9,
        minute: 30,
        second: 15,
        millis: 250,
    }
}

/// A not-busy [`ServiceState`] for `service`.
#[must_use]
pub fn service_state(service: &str, busy_ms: u64) -> ServiceState {
    ServiceState {
        name: service.to_owned(),
        state: "idle".into(),
        trigger_label: "Every 1h".into(),
        trigger_detail: String::new(),
        trigger_fields: Vec::new(),
        confined: false,
        busy_ms,
        group: String::new(),
        icon: String::new(),
        description: String::new(),
        queue: String::new(),
        queue_priority: String::new(),
        queue_capacity: None,
        waiting_on: None,
        orphan: false,
        stale: false,
        is_poller: false,
        tokens: 0,
        cost: 0.0,
        turns: 0,
        poisoned: false,
        faulted_since_arm: false,
        next_ms: None,
        last_activity_ms: None,
        state_ms: None,
        runs_total: 0,
        run_failures_total: 0,
        run_time_total_ms: 0,
        ok_run_time_total_ms: 0,
    }
}

/// Writes a `trace.jsonl` for a `wf` root with one `cmd` child (both closed Ok) through the
/// **real** `JsonlTraceSink` writer — so the round-trip proves the backfill reader equals
/// the wire fold, and returns the run dir it wrote under.
#[expect(
    clippy::must_use_candidate,
    reason = "it writes a run dir, and the path it returns is a convenience a caller may drop"
)]
pub fn write_run(home: &Path, service: &str, run: &str) -> PathBuf {
    let run_dir = home.join(RUNS_LEAF).join(service).join(run);
    std::fs::create_dir_all(&run_dir).expect("mkdir run");

    let sink = JsonlTraceSink::new();
    let target = run_dir.join(TRACE_FILE);
    sink.install(Box::new(move || {
        std::fs::File::create(&target)
            .ok()
            .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
    }));
    let opened = |id: u64, parent: Option<u64>, label: &str| TraceEvent::Opened {
        node: TraceNode {
            id,
            parent,
            kind: NodeKind::Cmd,
            label: label.into(),
            detail: String::new(),
        },
        at: stamp(),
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
    for ev in [
        opened(1, None, "wf"),
        opened(2, Some(1), "true"),
        closed(2),
        closed(1),
    ] {
        sink.emit(ev);
    }
    sink.clear();

    // A run.log beside it: two stamped physical lines.
    let log =
        format!("260714 09:30:15.250 [{service}] hello\n260714 09:30:15.251 [{service}] bye\n");
    std::fs::write(run_dir.join(RUN_LOG_FILE), log).expect("write log");
    run_dir
}

/// The `Opened`+`Closed` pair for one closed **root** node — the single-node shape an
/// `init` (a guard) or a `run` (a cmd) persists in its own run dir.
#[must_use]
pub fn root_events(id: u64, kind: NodeKind, label: &str, status: NodeStatus) -> Vec<TraceEvent> {
    vec![
        TraceEvent::Opened {
            node: TraceNode {
                id,
                parent: None,
                kind,
                label: label.into(),
                detail: String::new(),
            },
            at: stamp(),
        },
        TraceEvent::Closed {
            id,
            status,
            elapsed_ms: 0,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        },
    ]
}

/// An `Opened` for a `Cmd` node `id` under `parent`, labelled `label`.
#[must_use]
pub fn open_ev(id: u64, parent: Option<u64>, label: &str) -> TraceEvent {
    TraceEvent::Opened {
        node: TraceNode {
            id,
            parent,
            kind: NodeKind::Cmd,
            label: label.into(),
            detail: String::new(),
        },
        at: stamp(),
    }
}

/// An `Opened` for a node `id` under `parent` of an explicit `kind`, labelled `label`.
#[must_use]
pub fn open_kind_ev(id: u64, parent: Option<u64>, kind: NodeKind, label: &str) -> TraceEvent {
    TraceEvent::Opened {
        node: TraceNode {
            id,
            parent,
            kind,
            label: label.into(),
            detail: String::new(),
        },
        at: stamp(),
    }
}

/// A `Closed` for node `id`, status `Ok`, no usage.
#[must_use]
pub fn close_ev(id: u64) -> TraceEvent {
    TraceEvent::Closed {
        id,
        status: NodeStatus::Ok,
        elapsed_ms: 0,
        out: None,
        cost: None,
        turns: None,
        tokens: None,
    }
}

/// A lone scope-wrapper run: a closed `Opened`/`Closed` pair for a single node of `kind`
/// (`Sandbox`/`Worktree`) with **no** child — the shape an **empty** `init`/`cleanup` under
/// `in_sandbox` persists when a daemon reload re-arms the service (the reproduced runless
/// lifecycle dir: the `in_sandbox` scope narrates enter/leave over an empty body).
#[must_use]
pub fn scope_wrapper_events(kind: NodeKind) -> Vec<TraceEvent> {
    root_events(1, kind, "lunchbox.sandbox", NodeStatus::Ok)
}

/// A scope wrapper of `kind` (id 1) enclosing one closed `Cmd` work node (id 2) — a
/// **non-empty** sandboxed lifecycle, or a true `on_trigger` run under `in_sandbox`: it
/// carries a work node, so it reads as a run.
#[must_use]
pub fn cmd_under_scope_events(kind: NodeKind) -> Vec<TraceEvent> {
    vec![
        TraceEvent::Opened {
            node: TraceNode {
                id: 1,
                parent: None,
                kind,
                label: "lunchbox.sandbox".into(),
                detail: String::new(),
            },
            at: stamp(),
        },
        open_ev(2, Some(1), "./bin/digest --since 昨日"),
        close_ev(2),
        close_ev(1),
    ]
}

/// An **in-progress** run's events: a root, one closed child, and one still-open child —
/// the shape a busy (mid-run) service's `trace.jsonl` holds on disk at attach.
#[must_use]
pub fn in_progress_events() -> Vec<TraceEvent> {
    vec![
        open_ev(1, None, "wf"),
        open_ev(2, Some(1), "done-cmd"),
        close_ev(2),
        open_ev(3, Some(1), "cat wedge.fifo"),
    ]
}

/// Writes `events` to a `trace.jsonl` under `home/runs/service/run` through the real
/// `JsonlTraceSink` writer, returning the run dir. Unlike [`write_run`] the caller supplies
/// the node shape, so a test can plant distinct per-generation init/run executes.
#[expect(
    clippy::must_use_candidate,
    reason = "it writes a run dir, and the path it returns is a convenience a caller may drop"
)]
pub fn write_trace_run(home: &Path, service: &str, run: &str, events: &[TraceEvent]) -> PathBuf {
    let (run_dir, sink) = trace_sink_at(home, service, run);
    for ev in events {
        sink.emit(ev.clone());
    }
    sink.clear();
    run_dir
}

/// Mints `home/runs/service/run` and a real `JsonlTraceSink` armed on its `trace.jsonl`.
#[must_use]
pub fn trace_sink_at(home: &Path, service: &str, run: &str) -> (PathBuf, JsonlTraceSink) {
    let run_dir = home.join(RUNS_LEAF).join(service).join(run);
    std::fs::create_dir_all(&run_dir).expect("mkdir run");
    let sink = JsonlTraceSink::new();
    let target = run_dir.join(TRACE_FILE);
    sink.install(Box::new(move || {
        std::fs::File::create(&target)
            .ok()
            .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
    }));
    (run_dir, sink)
}

/// Plants an **abandoned** forced-run dir: minted, a 0-byte `run.log`, no `trace.jsonl`.
/// Returns the dir so the caller can stamp its mtime.
#[expect(
    clippy::must_use_candidate,
    reason = "it writes a run dir, and the path it returns is a convenience a caller may drop"
)]
pub fn write_abandoned_dir(home: &Path, service: &str, run: &str) -> PathBuf {
    let run_dir = home.join(RUNS_LEAF).join(service).join(run);
    std::fs::create_dir_all(&run_dir).expect("mkdir abandoned");
    std::fs::write(run_dir.join(RUN_LOG_FILE), b"").expect("empty run.log");
    run_dir
}
