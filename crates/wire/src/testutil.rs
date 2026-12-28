//! The run and report fixtures the daemon's and the clients' tests share: one realistic,
//! adversarial trace stream ([`parity_events`]), the run corpora written through the real
//! [`JsonlTraceSink`] ([`run_corpus`], [`split_corpus`]), a group snapshot with an orphan
//! ([`orphan_group_snapshot`]) and one report of each kind a daemon serves
//! ([`readiness_fixture`], [`validation_fixture`]). Each parity assertion folds one of them
//! through both surfaces, so the fixture lives below every crate that folds it.

#![allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "a fixture that cannot be built panics, as the test it serves would"
)]

use afkd_engine::log::{JsonlTraceSink, RUN_LOG_FILE, TRACE_FILE};
use afkd_engine::logclock::StampTime;
use afkd_engine::step::RunVerdict;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode, TraceSink};
use afkd_system::{ProbeFinding, ProbeOutcome, ReadinessReport};

use crate::backfill::RunBases;
use crate::paths::RUNS_LEAF;
use crate::proto::ServiceState;

pub mod backfill;
pub mod fold;

/// A fixed civil stamp for the fixture. Year **2026** so the `trace.jsonl` round-trip
/// (`yy` on disk, reconstructed `2000 + yy`) restores the year exactly — the backfill
/// parity compares whole [`Node`](afkd_tui::tracetree::Node)s, and a node includes `at`.
#[must_use]
pub fn stamp() -> StampTime {
    StampTime {
        year: 2026,
        month: 7,
        day: 16,
        hour: 17,
        minute: 59,
        second: 36,
        millis: 250,
    }
}

/// Builds one [`TraceEvent::Opened`] for the fixture.
#[must_use]
pub fn opened(
    id: u64,
    parent: Option<u64>,
    kind: NodeKind,
    label: &str,
    detail: &str,
) -> TraceEvent {
    TraceEvent::Opened {
        node: TraceNode {
            id,
            parent,
            kind,
            label: label.into(),
            detail: detail.into(),
        },
        at: stamp(),
    }
}

/// Builds one [`TraceEvent::Relabeled`] for the fixture — a still-open node's headline text
/// changing mid-step (a `times` loop's pass counter).
fn relabeled(id: u64, label: &str) -> TraceEvent {
    TraceEvent::Relabeled {
        id,
        label: label.into(),
    }
}

/// Builds one [`TraceEvent::Closed`] for the fixture.
#[must_use]
pub fn closed(
    id: u64,
    status: NodeStatus,
    elapsed_ms: u64,
    out: Option<OutSize>,
    cost: Option<f64>,
    turns: Option<u32>,
    tokens: Option<u64>,
) -> TraceEvent {
    TraceEvent::Closed {
        id,
        status,
        elapsed_ms,
        out,
        cost,
        turns,
        tokens,
    }
}

/// The **shared** realistic/adversarial event stream both parity assertions fold — one run
/// (a single Workflow root, so the still-open nodes stay `Running` on both sides), all
/// `Opened`s first then the selected `Closed`s. It covers every class `foo`/`bar` fixtures
/// hide:
///
/// - **id1** `Workflow` "deploy web", **empty detail**, root — left open (`Running`).
/// - **id2** `Cmd`, a **multi-line** label (`\`-continuation + an indented second line): the
///   newline/indentation class the peek↔tree label drifted on.
/// - **id3** `Cmd`, **unicode/wide** chars and a very **long** path — the truncation/width class.
/// - **id4** `Agent` "builder" with a **rich detail** — the `label detail` compose.
/// - **id5** `Guard`, empty detail, closed `Skipped`, **`out: None`** — the guard/zero-output
///   class the backfill dropped after a restart.
/// - **id6** `Agent` "reviewer", closed Ok carrying **cost/turns/tokens**.
/// - **id7** `Cmd` "tail -f log" — a **still-open** (ticking) leaf, never closed.
/// - **id8** `Repeat` "times 3", **relabelled** `times 1/3` then `times 2/3` and closed `Ok`
///   — a `break`-shortened loop: the mid-step-relabel class, whose settled headline differs
///   from the label it opened with.
///
/// id1 (root) and id7 are deliberately never closed, so no rule-3/4 cascade flips them; the
/// closed nodes exercise `Ok`/`Skipped`, `Lines`/`Bytes`/`None` output, and the usage fields.
#[must_use]
pub fn parity_events() -> Vec<TraceEvent> {
    vec![
        opened(1, None, NodeKind::Workflow, "deploy web", ""),
        opened(
            2,
            Some(1),
            NodeKind::Cmd,
            "set -e; \\\n    git pull --ff-only",
            "",
        ),
        opened(
            3,
            Some(1),
            NodeKind::Cmd,
            "🚀 部署 /home/marisa/Projects/afkd/target/release/deploy-a-very-long-binary-name",
            "",
        ),
        opened(4, Some(1), NodeKind::Agent, "builder", "20-plan-build.md"),
        opened(5, Some(1), NodeKind::Guard, "test -f blocked", ""),
        opened(6, Some(1), NodeKind::Agent, "reviewer", ""),
        opened(7, Some(1), NodeKind::Cmd, "tail -f log", ""),
        opened(8, Some(1), NodeKind::Repeat, "times 3", ""),
        relabeled(8, "times 1/3"),
        relabeled(8, "times 2/3"),
        closed(8, NodeStatus::Ok, 52_000, None, None, None, None),
        closed(
            2,
            NodeStatus::Ok,
            120,
            Some(OutSize::Lines(0)),
            None,
            None,
            None,
        ),
        closed(
            3,
            NodeStatus::Ok,
            3400,
            Some(OutSize::Bytes(4096)),
            None,
            None,
            None,
        ),
        closed(4, NodeStatus::Ok, 90_000, None, None, None, None),
        closed(5, NodeStatus::Skipped, 0, None, None, None, None),
        closed(
            6,
            NodeStatus::Ok,
            120_000,
            None,
            Some(0.42),
            Some(3),
            Some(1500),
        ),
    ]
}

/// Writes `events` to a `trace.jsonl` under `dir` through the **real** [`JsonlTraceSink`]
/// writer (one JSON line per event), then returns the file path. Mirrors [`backfill::write_run`]
/// so the round-trip exercises the same writer the daemon uses.
#[expect(
    clippy::must_use_candidate,
    reason = "it writes a run dir, and the path it returns is a convenience a caller may drop"
)]
pub fn write_trace_jsonl(dir: &std::path::Path, events: &[TraceEvent]) -> std::path::PathBuf {
    write_through_sink(dir, |sink| {
        for ev in events {
            sink.emit(ev.clone());
        }
    })
}

/// [`write_trace_jsonl`] with the run's own records, as the runner writes them: begun before
/// `events`, and ended after them when `end` is `Some((verdict, elapsed_ms))`. `None` leaves a
/// run that has not ended.
#[expect(
    clippy::must_use_candidate,
    reason = "it writes a run dir, and the path it returns is a convenience a caller may drop"
)]
pub fn write_recorded_trace(
    dir: &std::path::Path,
    events: &[TraceEvent],
    end: Option<(RunVerdict, u64)>,
) -> std::path::PathBuf {
    write_through_sink(dir, |sink| {
        sink.run_began("main");
        for ev in events {
            sink.emit(ev.clone());
        }
        if let Some((verdict, elapsed_ms)) = end {
            sink.run_ended(verdict, elapsed_ms);
        }
    })
}

/// Arms a [`JsonlTraceSink`] on `dir`'s `trace.jsonl`, lets `write` fill it, and returns the
/// file path.
fn write_through_sink(
    dir: &std::path::Path,
    write: impl FnOnce(&JsonlTraceSink),
) -> std::path::PathBuf {
    let path = dir.join(TRACE_FILE);
    let sink = JsonlTraceSink::new();
    let target = path.clone();
    sink.install(Box::new(move || {
        std::fs::File::create(&target)
            .ok()
            .map(|f| Box::new(f) as Box<dyn std::io::Write + Send>)
    }));
    write(&sink);
    sink.clear();
    path
}

/// One **completed run**'s events as a sandboxed service persists them: an `in_sandbox` scope
/// root (id 1) wrapping one `cmd` work node (id 2), the root closing with `status` after
/// `elapsed_ms`. The work node makes the dir read as a run at all; the run's verdict and wall
/// time are its end record's, which [`write_recorded_trace`] writes after these. Shared by
/// [`crate::backfill`]'s and the daemon host's run-history tests and by the parity module's
/// criterion 14, so no two of them can disagree about what a run on disk looks like.
#[must_use]
pub fn run_history_events(status: NodeStatus, elapsed_ms: u64) -> Vec<TraceEvent> {
    vec![
        opened(1, None, NodeKind::Sandbox, "lunchbox.sandbox", ""),
        opened(
            2,
            Some(1),
            NodeKind::Cmd,
            "cd /srv/lunchbox; \\\n    ./bin/digest --since 昨日 🚀",
            "",
        ),
        closed(
            2,
            NodeStatus::Ok,
            7,
            Some(OutSize::Lines(12)),
            None,
            None,
            None,
        ),
        closed(1, status, elapsed_ms, None, None, None, None),
    ]
}

/// The run dir `home/runs/service/run`, created.
#[must_use]
pub fn run_dir(home: &std::path::Path, service: &str, run: &str) -> std::path::PathBuf {
    let dir = home.join(RUNS_LEAF).join(service).join(run);
    std::fs::create_dir_all(&dir).expect("mkdir run");
    dir
}

/// Stamps `dir`'s modification time so the run readers' mtime-ordered selection is
/// deterministic without sleeping: the run grammar's optional `-<ms>` makes name order
/// non-chronological, so the readers key on mtime instead.
pub fn set_mtime(dir: &std::path::Path, secs_since_epoch: u64) {
    let f = std::fs::File::open(dir).expect("open dir");
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_since_epoch))
        .expect("set mtime");
}

/// The service the two drop surfaces below pull, and the fixture's orphan: namespaced,
/// wide-unicode-named, and — the adversarial part — sharing its leaf name with
/// `gamlaste.rutin` and its *prefix* with `older.chore_backup`, so a drop that matched on
/// a segment or a prefix instead of the whole name would take a neighbour with it.
pub const STOPPED_ORPHAN: &str = "older.chore";

/// The dashboard the stop-edge drop is folded against, as the daemon would replay it:
/// a three-member `gamla` group (one of them a wide-unicode leaf), a *second*
/// group whose name has `gamla` as a prefix and whose member has the orphan's leaf name,
/// and one bare un-namespaced service that belongs to no group at all.
///
/// Shared with the daemon host's stop-edge tests, which seed the daemon registry from this same
/// list — so the daemon-side prune and the client-side fold are asserted over one fixture.
#[must_use]
pub fn orphan_group_snapshot() -> Vec<ServiceState> {
    let entry = |name: &str, group: &str, label: &str, state: &str, orphan: bool| ServiceState {
        name: name.to_owned(),
        state: state.to_owned(),
        trigger_label: label.to_owned(),
        trigger_detail: format!("{label} · seeded by the parity fixture"),
        trigger_fields: Vec::new(),
        confined: false,
        busy_ms: 0,
        group: group.to_owned(),
        description: String::new(),
        queue: String::new(),
        queue_priority: String::new(),
        queue_capacity: None,
        waiting_on: None,
        orphan,
        stale: false,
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
    };
    vec![
        // The orphan: removed from the config, still running until the stop edge, so it
        // carries the 🪦 bit the daemon folded in at the reload that orphaned it.
        entry(STOPPED_ORPHAN, "gamla", "Every 1h~2h", "stopped", true),
        // Its prefix-sharing sibling, still configured — it must survive the drop.
        entry("older.chore_backup", "gamla", "Daily", "idle", false),
        // A third member, wide unicode leaf: `gamla`'s count has to roll it up.
        entry("gamla.清理", "gamla", "Filesystem", "idle", false),
        // A different group that has `gamla` as a *name prefix*, holding the orphan's leaf.
        entry("gamlaste.rutin", "gamlaste", "Manual", "idle", false),
        // A bare, un-namespaced service: a root peer row under no header.
        entry("solo", "", "Every 5m", "idle", false),
    ]
}

/// The shared fixture ([`parity_events`]) with every id shifted by `offset` — one run of the
/// adversarial shapes, minted from a different point in a service's id sequence. The per-service
/// allocator is monotonic within a generation and re-minted across one, so a fixture spanning a
/// re-mint needs the *same* nodes at two different id bases; rebasing keeps every label, detail
/// and stamp identical so a difference between two folds of it can only be structural.
#[must_use]
pub fn rebased_parity_events(offset: u64) -> Vec<TraceEvent> {
    parity_events()
        .into_iter()
        .map(|ev| match ev {
            TraceEvent::Opened { node, at } => TraceEvent::Opened {
                node: TraceNode {
                    id: node.id + offset,
                    parent: node.parent.map(|p| p + offset),
                    ..node
                },
                at,
            },
            TraceEvent::Relabeled { id, label } => TraceEvent::Relabeled {
                id: id + offset,
                label,
            },
            TraceEvent::Said { parent, text } => TraceEvent::Said {
                parent: parent.map(|p| p + offset),
                text,
            },
            TraceEvent::Failed { id, error } => TraceEvent::Failed {
                id: id.map(|id| id + offset),
                error,
            },
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            } => TraceEvent::Closed {
                id: id + offset,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            },
        })
        .collect()
}

/// The clock the run-corpus fixture is written against: every run's stamp is an offset before
/// this, so a listing rendered at this `now` reads fixed, plausible ages (`2h14m ago`) with no
/// dependence on the wall clock at test time.
pub const CORPUS_NOW_MS: u64 = 1_757_000_000_000;

/// One `run.log` line for a corpus fixture's run dir — enough to give the dir a second
/// stattable file, which is what [`backfill::recorded_activity_at`](crate::backfill) reads.
const RUN_LOG_LINE: &str = "260905 10:18:31.250 [lunchbox.develop] claim card\n";

/// The corpus fixture's packaged service, as the daemon really knows one.
pub const CORPUS_QUALIFIED: &str = "lunchbox.develop";

/// Its on-disk segment — the spelling the listing prints, and the one `afk trace` resolves.
pub const CORPUS_SEGMENT: &str = "lunchbox.develop";

/// The same service shouted. A name's identity ignores case, so this is a **third**
/// spelling of one corpus, not a fourth service — the reader that folds it wrong starts a
/// second run dir beside the first.
pub const CORPUS_SHOUTED: &str = "LUNCHBOX.DEVELOP";

/// The corpus fixture's `instances` pool copy: a real service no config lists,
/// so its segment is the *only* name anything can give it.
pub const CORPUS_POOL_COPY: &str = "afkd.discuss.1";

/// A closed run root — one work node, so `records_a_run` says *run*. The label is
/// multi-line and non-ASCII, the class of content a real run's command carries.
fn corpus_run(status: NodeStatus, elapsed_ms: u64) -> Vec<TraceEvent> {
    vec![
        opened(
            1,
            None,
            NodeKind::Cmd,
            "cd /srv/lunchbox; \\\n    ./bin/digest --since 昨日 🚀",
            "",
        ),
        closed(1, status, elapsed_ms, None, None, None, None),
    ]
}

/// An **unfinished** run: a root that opened and never closed — a run in flight, or a daemon
/// that went away mid-run.
fn corpus_unfinished() -> Vec<TraceEvent> {
    vec![opened(1, None, NodeKind::Cmd, "claim card", "")]
}

/// A runless **lifecycle** dir: a lone `sandbox` scope wrapper, which every reload of a
/// sandboxed service persists.
fn corpus_lifecycle() -> Vec<TraceEvent> {
    vec![
        opened(1, None, NodeKind::Sandbox, "lunchbox.sandbox", ""),
        closed(1, NodeStatus::Ok, 4, None, None, None, None),
    ]
}

/// Writes one run dir under `home/runs/<segment>/<run>` — a `trace.jsonl` as
/// [`write_recorded_trace`] writes it, ended as `end` says, a `run.log` beside it, and a stamped
/// mtime so the ordering is deterministic without sleeps. `events` empty writes no trace at all:
/// the **abandoned arming dir** a service that armed and never ran leaves behind.
///
/// `age_secs` is how long **before** [`CORPUS_NOW_MS`] the run last wrote, and it is stamped on
/// the dir *and* on both of its files: the dir's mtime is what `recent_run_dirs` orders on,
/// while the files' is what `recorded_activity_at` — and so the listing's `WHEN` column —
/// reads. Stamping only the dir would leave every row's age pinned to the wall clock at test
/// time, which is exactly how a `now`-blind renderer passes vacuously.
#[expect(
    clippy::must_use_candidate,
    reason = "it writes a run dir, and the path it returns is a convenience a caller may drop"
)]
pub fn write_corpus_run(
    home: &std::path::Path,
    segment: &str,
    run: &str,
    events: &[TraceEvent],
    end: Option<(RunVerdict, u64)>,
    age_secs: u64,
) -> std::path::PathBuf {
    let dir = run_dir(home, segment, run);
    if !events.is_empty() {
        write_recorded_trace(&dir, events, end);
    }
    std::fs::write(dir.join(RUN_LOG_FILE), RUN_LOG_LINE).expect("write run.log");
    let at = CORPUS_NOW_MS / 1000 - age_secs;
    for name in [RUN_LOG_FILE, TRACE_FILE] {
        let path = dir.join(name);
        if path.is_file() {
            set_mtime(&path, at);
        }
    }
    set_mtime(&dir, at);
    dir
}

/// The **shared** realistic/adversarial run corpus: the fixture the parity module's criterion 18
/// folds through both transports, and the one [`crate::runs`]'s own reason table and ordering
/// assertions read. It
/// carries every class a real corpus does and a synthetic one usually does not:
///
/// - a **packaged** service with **three** runs — one ok, one **failed**, one
///   **unfinished** (an open root) — so the verdict column has all three values;
/// - under that same service, a runless **lifecycle** dir and a trace-less **arming** dir,
///   both stamped **newer** than every run it holds, so a reader that capped before filtering
///   would list the service as empty;
/// - a flat single-run service, so the grouping has a second group to order against;
/// - an `instances` **pool copy** (`afkd.discuss.1`), a service no config
///   lists and only its segment can name;
/// - a `Skipped` root (a false guard, which the daemon reported as a successful run).
///
/// Returns the home; the corpus is at `home/runs`.
#[must_use]
pub fn run_corpus() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("tempdir");
    let root = home.path();
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-071002-card-Ef1Xj2xH-1",
        &corpus_run(NodeStatus::Ok, 1_082_000),
        Some((RunVerdict::Ok, 1_082_000)),
        6 * 3600 + 22 * 60,
    );
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-074410-card-0uVBm0aV-1",
        &corpus_run(NodeStatus::Failed, 259_000),
        Some((RunVerdict::Failed, 259_000)),
        5 * 3600 + 51 * 60,
    );
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-101831-card-DW0mkCWQ-1",
        &corpus_unfinished(),
        None,
        2 * 3600 + 14 * 60,
    );
    // Newer than every run above, and neither of them is one.
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-110000-reload",
        &corpus_lifecycle(),
        Some((RunVerdict::Ok, 4)),
        3600,
    );
    write_corpus_run(
        root,
        CORPUS_SEGMENT,
        "260905-110500-armed",
        &[],
        None,
        55 * 60,
    );

    write_corpus_run(
        root,
        CORPUS_POOL_COPY,
        "260904-235959-card-Zz9-1",
        &corpus_run(NodeStatus::Skipped, 12_000),
        Some((RunVerdict::Ok, 12_000)),
        9 * 3600 + 60,
    );
    write_corpus_run(
        root,
        "web",
        "260905-090000-i",
        &corpus_run(NodeStatus::Ok, 900),
        Some((RunVerdict::Ok, 900)),
        4 * 3600 + 30 * 60,
    );
    home
}

/// The split corpus's run in flight under the live base, its `with queue` block waiting.
pub const SPLIT_LIVE_RUN: &str = "260905-101831-card-DW0mkCWQ-1";

/// The lane [`SPLIT_LIVE_RUN`] waits on: wide, so a column measured in chars shears.
pub const SPLIT_LANE: &str = "ops.重い-heavy";

/// The split corpus's failed run caught mid-copy, so its dir is in both bases.
pub const SPLIT_COPIED_RUN: &str = "260905-091500-card-Vo4Gf4Hx-1";

/// The split corpus's service with no kept corpus at all, only a run in flight.
pub const SPLIT_LIVE_ONLY: &str = "web";

/// The split corpus's in-flight `run.log`: several stamped lines, wide and emoji text among
/// them, the way a run's scrollback reads before it ends.
const SPLIT_LIVE_LOG: &str = "260905 10:18:31.250 [lunchbox.develop] claim card\n\
    260905 10:18:32.004 [lunchbox.develop] 🚀 部署 /srv/lunchbox → staging\n\
    260905 10:18:32.010 [lunchbox.develop] \n\
    260905 10:18:33.500 [lunchbox.develop] waiting on ops.重い-heavy\n";

/// One closed run root at `id`: a work node, so the run records a run.
fn split_root(id: u64, status: NodeStatus, elapsed_ms: u64) -> Vec<TraceEvent> {
    vec![
        opened(
            id,
            None,
            NodeKind::Cmd,
            "cd /srv/lunchbox; \\\n    ./bin/digest --since 昨日 🚀",
            "",
        ),
        closed(id, status, elapsed_ms, None, None, None, None),
    ]
}

/// The **shared** run corpus split across a daemon's two bases, as a `keep_runs On_Fail`
/// service leaves it: under the kept base a failed run and a failed run copied there whole,
/// and under the live base that copy's source, not yet deleted, a run in flight waiting in a
/// `with queue` block (the adversarial [`rebased_parity_events`] with still-open nodes and a
/// wide lane, beside a multi-line `run.log`), and a second service with only a run in
/// flight. One daemon generation, so ids rise across the runs and the tree window spans
/// them all. Returns the state dir, the temp dir and the bases off them, laid out as
/// [`crate::paths::ephemeral_runs_base`] lays the live one.
#[must_use]
pub fn split_corpus() -> (tempfile::TempDir, tempfile::TempDir, RunBases) {
    let state = tempfile::tempdir().expect("tempdir");
    let temp = tempfile::tempdir().expect("tempdir");
    let live_home = crate::paths::ephemeral_runs_base(temp.path())
        .parent()
        .expect("the live base has a parent")
        .to_path_buf();
    write_corpus_run(
        state.path(),
        CORPUS_SEGMENT,
        "260905-074410-card-0uVBm0aV-1",
        &split_root(1, NodeStatus::Failed, 259_000),
        Some((RunVerdict::Failed, 259_000)),
        5 * 3600 + 51 * 60,
    );
    for home in [state.path(), live_home.as_path()] {
        write_corpus_run(
            home,
            CORPUS_SEGMENT,
            SPLIT_COPIED_RUN,
            &split_root(2, NodeStatus::Failed, 61_000),
            Some((RunVerdict::Failed, 61_000)),
            3 * 3600,
        );
    }
    let mut waiting = rebased_parity_events(10);
    waiting.push(opened(30, Some(11), NodeKind::QueueWait, SPLIT_LANE, ""));
    let live = write_corpus_run(
        &live_home,
        CORPUS_SEGMENT,
        SPLIT_LIVE_RUN,
        &waiting,
        None,
        2 * 3600 + 14 * 60,
    );
    std::fs::write(live.join(RUN_LOG_FILE), SPLIT_LIVE_LOG).expect("write run.log");
    set_mtime(
        &live.join(RUN_LOG_FILE),
        CORPUS_NOW_MS / 1000 - (2 * 3600 + 14 * 60),
    );
    write_corpus_run(
        &live_home,
        SPLIT_LIVE_ONLY,
        "260905-120000-i",
        &corpus_unfinished(),
        None,
        10 * 60,
    );
    let bases = RunBases {
        kept: Some(state.path().join(RUNS_LEAF)),
        live: Some(crate::paths::ephemeral_runs_base(temp.path())),
    };
    (state, temp, bases)
}

/// One host-readiness report as a real pass produces one — the fixture the parity module's
/// criterion 20 sends across the wire. Deliberately adversarial where the document and the renderer
/// actually work: all three [`ProbeOutcome`]s (only `Ready` passes the gate, so a report that
/// folded them together would read as ready), a targeted sandbox row beside an untargeted
/// executable row (the `target` column is `skip_serializing_if`-omitted on the wire), a
/// **multi-line** reason and a **unicode/wide** one, a very long label, and a row whose reason is
/// empty.
///
/// Shared with [`crate::doctor`]'s round-trip tests, so the document's own field-level
/// assertions and this cross-surface one cannot drift onto two different reports.
#[must_use]
pub fn readiness_fixture() -> ReadinessReport {
    ReadinessReport {
        findings: vec![
            ProbeFinding {
                label: "claude".to_owned(),
                target: None,
                outcome: ProbeOutcome::Ready,
                reason: "found at /usr/local/bin/claude (1.0.128 (Claude Code))".to_owned(),
            },
            ProbeFinding {
                label: "sandbox".to_owned(),
                target: Some("repo_only".to_owned()),
                outcome: ProbeOutcome::NotReady,
                reason: "no confinement backend on this host:\n  bubblewrap is not on PATH"
                    .to_owned(),
            },
            ProbeFinding {
                label: "skill".to_owned(),
                target: Some("kanban/commenting".to_owned()),
                outcome: ProbeOutcome::Indeterminate,
                reason: "the readiness probe panicked · München · 部署 · 🚀".to_owned(),
            },
            ProbeFinding {
                label: "a-very-long-worker-executable-name-that-outruns-every-column-width"
                    .to_owned(),
                target: None,
                outcome: ProbeOutcome::NotReady,
                reason: String::new(),
            },
        ],
    }
}

/// One `validate` findings card — the fixture the parity module's criterion 21 sends across the
/// wire. Its rows are worded by the config core's own accessors through the real
/// [`crate::card::validate_card`],
/// over a report holding the faults each layer raises: a config language error, carried
/// as its §18.1 block, and the wiring layer's own rows, worded as columns.
///
/// Deliberately adversarial where the document and the renderer actually work:
///
/// - a fault in a package file below the root, so `subject`/`k_files` describe **two** files
///   rather than one,
/// - that file's directory named in **wide CJK** and at length, so a row's `loc` has a
///   terminal width its `char` count does not predict — the class the column-alignment bug
///   lives in,
/// - a row whose fault has no one-line fix (an empty `fix`, which the renderer's `→` column is
///   omitted for) beside rows that do,
/// - a fault whose **body** quotes a wide/unicode plugin name, so the second aligned column is
///   measured over more than ASCII too,
/// - a language row whose multi-line §18.1 block and JSON object both cross.
///
/// Shared with [`crate::card`]'s and the validate client's tests, so the document's own
/// field-level assertions and this cross-surface one cannot drift onto two different cards.
#[must_use]
pub fn validation_fixture() -> crate::card::ValidateCard {
    use afkd_lang::{ConfigError, Finding};

    // A long, wide package directory: the row it produces is the one whose `loc` measures
    // differently in cells than in chars.
    const PACKAGE_DIR: &str = "フラグメント-deployed-by-configuration-management";
    let root = std::path::PathBuf::from("/home/ops/.config/afkd/daemon.afk");
    let package = root.with_file_name(PACKAGE_DIR).join("inner.afk");
    let finding = |file: &std::path::Path, error| Finding {
        file: file.to_path_buf(),
        error,
    };
    let report = crate::card::ValidationReport {
        errors: vec![
            // A wiring fault with a fix, quoting a wide/unicode name in its body.
            finding(
                &root,
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: "@acme/部署-webui".into(),
                    line: 3,
                    suggestion: Some("@acme/部署-webgui".into()),
                },
            ),
            // A provider's refusal: its hint is folded into `problem`, so no `→ fix`.
            finding(
                &root,
                ConfigError::InvalidSetting {
                    kind: "interval".into(),
                    key: "every".into(),
                    line: 14,
                    problem: "`1 hour` is not a duration; did you mean `1h`?".into(),
                },
            ),
            // A fault below the root, under the wide directory.
            finding(
                &package,
                ConfigError::UnknownKind {
                    role: "worker".into(),
                    kind: "claud".into(),
                    line: 7,
                    suggestion: Some("claude".into()),
                },
            ),
            // A language fault, carried as its §18.1 block.
            finding(
                &package,
                ConfigError::Lang {
                    line: 9,
                    message: "unknown name \"sya\"".into(),
                    rendered: format!(
                        "{PACKAGE_DIR}/inner.afk:9:5: error: unknown name \"sya\"\n    \
                         sya(\"München · 東京\")\n    ^^^\n  hint: did you mean \"say\"?\n"
                    ),
                    json: format!(
                        r#"{{"file":"{PACKAGE_DIR}/inner.afk","line":9,"col":5,"severity":"error","message":"unknown name \"sya\""}}"#
                    ),
                },
            ),
        ],
        lints: Vec::new(),
        stopped_early: false,
        files: vec![root.clone(), package],
    };
    crate::card::validate_card(&root.display().to_string(), &report)
}
